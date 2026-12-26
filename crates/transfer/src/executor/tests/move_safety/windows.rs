//! Windows-only move-safety tests for pinned LocalFS moves and retained proposals.

use super::*;

// Windows-only synthetic end-to-end of the production LocalFS pin
// lifecycle through `move_via_copy_with_verify_and_control`. The wrapper
// opts into `can_pin_move_source` and injects test faults; pin/stat/read/delete/release
// all run the production `LocalFsAdapter` against tempdirs.
struct LocalFsPinMoveAdapter {
    inner: LocalFsAdapter,
    cancel_before_handoff: Option<TransferControl>,
    release_calls: AtomicU32,
    delete_calls: AtomicU32,
    mid_copy_fault: Option<MidCopyFault>,
    corrupt_after_write: Option<std::path::PathBuf>,
    corrupted_destination_ids: Arc<Mutex<Option<(StableId, StableId)>>>,
}

impl LocalFsPinMoveAdapter {
    fn new(inner: LocalFsAdapter) -> Self {
        Self {
            inner,
            cancel_before_handoff: None,
            release_calls: AtomicU32::new(0),
            delete_calls: AtomicU32::new(0),
            mid_copy_fault: None,
            corrupt_after_write: None,
            corrupted_destination_ids: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl BackendAdapter for LocalFsPinMoveAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        self.inner.connect().await
    }
    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        self.inner.list_names(dir, cursor).await
    }
    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.inner.stat(object).await
    }
    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let handle = self.inner.read(object, range).await?;
        let Some(fault) = self.mid_copy_fault.clone() else {
            return Ok(handle);
        };
        Ok(ReadHandle {
            stream: Box::pin(MidCopyFaultReader {
                inner: handle.stream,
                fault,
                forwarded_first_byte: false,
            }),
            content_length: handle.content_length,
            content_range: handle.content_range,
        })
    }
    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        self.inner.pin_move_source(source).await
    }
    async fn verify_pinned_move_destination_current(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<(), BackendError> {
        self.inner
            .verify_pinned_move_destination_current(src, dst)
            .await?;
        if let Some(control) = &self.cancel_before_handoff {
            control.cancel();
        }
        Ok(())
    }
    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        self.delete_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.delete_pinned_move_source(source).await
    }
    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        self.release_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.release_move_source_pin(source).await
    }
    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        self.inner.write_object(dst, data, on_conflict).await
    }
    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let outcome = self
            .inner
            .write_from_reader(dst, reader, content_length, on_conflict)
            .await?;
        if let Some(path) = &self.corrupt_after_write {
            // The real write has committed, but the relay cannot start verification yet.
            let before = self.inner.get_stable_id(dst).await?;
            let mut bytes = fs::read(path).await.unwrap();
            bytes[0] ^= 1;
            fs::write(path, bytes).await.unwrap();
            let after = self.inner.get_stable_id(dst).await?;
            *self.corrupted_destination_ids.lock().unwrap() = Some((before, after));
        }
        Ok(outcome)
    }
    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        self.inner.mkdir(parent, name).await
    }
    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.inner.copy(src, dst, options).await
    }
    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.inner.move_object(src, dst, options).await
    }
    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        self.inner.delete(object, mode).await
    }
    async fn set_mtime(
        &self,
        object: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        self.inner.set_mtime(object, mtime).await
    }
    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        self.inner.get_metadata(object, level).await
    }
    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        self.inner.get_stable_id(object).await
    }
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_pin_move_source: true,
            ..self.inner.capabilities()
        }
    }
}

async fn localfs_pinned_entry(
    adapter: &LocalFsAdapter,
    backend_id: &BackendId,
    name: &str,
) -> ObjectRef {
    // Listings carry the exact directory-entry key the pin binds to.
    let root = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("root".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    };
    let page = adapter
        .list_names(&root, None)
        .await
        .expect("list pinned source entry");
    page.entries
        .iter()
        .find_map(|entry| {
            let named = entry.name();
            (named.name == name).then(|| named.object_ref.clone())
        })
        .unwrap_or_else(|| panic!("missing listed entry {name}"))
}

// Copy + verify + delete the pinned revision through the production path.
#[tokio::test]
async fn localfs_pinned_move_success_deletes_only_the_pinned_source() {
    let source_root = tempdir().expect("create source tempdir");
    let destination_root = tempdir().expect("create destination tempdir");
    let payload = b"pinned windows move bytes";
    let source = source_root.path().join("source.bin");
    fs::write(&source, payload)
        .await
        .expect("write synthetic source");
    let src_id = BackendId("local-pin-src".to_string());
    let dst_id = BackendId("local-pin-dst".to_string());
    let src_backend = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    // Eligible trusted Windows LocalFS roots support identity-bound source pinning.
    assert!(src_backend.inner.capabilities().can_pin_move_source);
    assert!(!src_backend.inner.capabilities().can_conditional_trash);
    assert!(src_backend.capabilities().can_pin_move_source);
    assert!(!src_backend.capabilities().can_conditional_trash);
    let dst_backend = LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id.clone());
    let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
    let dst = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: dst_id.clone(),
            stable_id: StableId("moved.bin".to_string()),
        },
        parent_stable_id: None,
        display_path: "moved.bin".to_string(),
    };
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let try_move = || {
        move_via_copy_with_verify_and_control(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
    };

    let alias = source_root.path().join("alias.bin");
    fs::hard_link(&source, &alias).await.unwrap();
    let error = try_move().await.expect_err("must refuse a second link");
    let BackendError::Internal(inner) = error else {
        panic!("unexpected pin error: {error:?}");
    };
    let io = inner.downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(io.to_string(), "refusing a file with 2 links");
    for path in [&source, &alias] {
        assert_eq!(fs::read(path).await.unwrap(), payload);
    }
    let mut entries = fs::read_dir(destination_root.path()).await.unwrap();
    assert!(entries.next_entry().await.unwrap().is_none());
    assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
    assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 0);

    fs::remove_file(&alias).await.unwrap();
    let result = try_move().await.expect("pinned LocalFS move must succeed");
    assert!(result.removed_pinned_source);
    assert_eq!(result.bytes_transferred, payload.len() as u64);
    assert_eq!(
        fs::read(destination_root.path().join("moved.bin"))
            .await
            .unwrap(),
        payload
    );
    assert!(!source.exists());
    assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 1);
    assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn localfs_pinned_move_to_remote_rechecks_committed_etag_before_source_delete() {
    for (current_etag, should_delete) in [("\"committed\"", true), ("\"replacement\"", false)] {
        let source_root = tempdir().expect("create source tempdir");
        let payload = b"pinned local source to remote object";
        let source_path = source_root.path().join("source.bin");
        fs::write(&source_path, payload)
            .await
            .expect("write synthetic source");
        let src_id = BackendId("local-remote-src".to_string());
        let src_backend = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
            source_root.path().to_path_buf(),
            src_id.clone(),
        ));
        assert!(src_backend.capabilities().can_pin_move_source);
        let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;

        let committed_etag = "\"committed\"";
        let mut dst_backend = MockBackend::new("s3-default-aws", false);
        dst_backend.can_verify_move_destination_current = true;
        dst_backend.write_outcome_etag = Some(committed_etag.into());
        dst_backend.metadata_etag_override = Some(current_etag.into());
        let dst = make_ref("s3-default-aws", "moved.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = move_via_copy_with_verify_and_control(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;

        if should_delete {
            let result = result.expect("unchanged remote write identity permits source removal");
            assert!(result.removed_pinned_source);
            assert!(!source_path.exists());
            assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 1);
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert!(source_path.exists(), "superseded remote write keeps source");
            assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
        }
        assert_eq!(
            dst_backend.get("moved.bin").as_deref(),
            Some(payload.as_slice())
        );
        assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn localfs_pinned_move_invalid_retention_prevents_overwrite() {
    check_localfs_retention(RetentionCase::InvalidDirectory).await;
    check_localfs_retention(RetentionCase::MovedDirectory).await;
}

// A conflicting destination fails the move, keeps the source intact, and
// still releases the production pin.
#[tokio::test]
async fn localfs_pinned_move_conflict_keeps_source_and_releases_pin() {
    check_localfs_retention(RetentionCase::Conflict).await;
}

#[tokio::test]
async fn conditional_remote_move_to_localfs_destination_verifies_content_after_same_id_in_place_mutation(
) {
    check_localfs_retention(RetentionCase::Mismatch).await;
}

#[tokio::test]
async fn localfs_pinned_move_verified_retention_restores_after_restart() {
    check_localfs_retention(RetentionCase::Restore).await;
}

#[tokio::test]
async fn localfs_pinned_move_cancel_after_verify_skips_retention() {
    check_localfs_retention(RetentionCase::Cancel).await;
}

async fn proposal_parts(
    competing: Option<&[u8]>,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::sync::Arc<LocalFsAdapter>,
    ObjectRef,
    iris_backends::localfs::move_pin::windows::MoveDestinationReservation,
    std::sync::Arc<JobStore>,
    &'static [u8],
) {
    let payload: &'static [u8] = b"proposal retained bytes";
    let source_root = tempdir().expect("create source tempdir");
    let destination_root = tempdir().expect("create destination tempdir");
    fs::write(source_root.path().join("source.bin"), payload)
        .await
        .expect("write synthetic source");
    let parent = destination_root.path().join("parent");
    fs::create_dir(&parent).await.unwrap();
    let held = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-pin-dst".to_string()),
    )
    .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
    .unwrap();
    if let Some(bytes) = competing {
        fs::write(parent.join("moved.bin"), bytes).await.unwrap();
    }
    let src_id = BackendId("local-pin-src".to_string());
    let source = std::sync::Arc::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    let unpinned = localfs_pinned_entry(&source, &src_id, "source.bin").await;
    let db = source_root.path().join("jobs.sqlite");
    let store = std::sync::Arc::new(JobStore::open(&db).unwrap());
    (
        source_root,
        destination_root,
        source,
        unpinned,
        held,
        store,
        payload,
    )
}

#[tokio::test]
async fn retained_proposal_cancel_before_sibling_creates_nothing() {
    let (source_root, _dest_root, source, unpinned, held, store, payload) =
        proposal_parts(None).await;
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .unwrap();
    let (physical, destination, sibling) = proposal.review();
    assert!(!physical.as_os_str().is_empty());
    assert!(!destination.as_os_str().is_empty());
    let sibling = sibling.to_owned();
    let destination_exists = destination.try_exists().unwrap();
    assert!(!sibling.try_exists().unwrap());
    assert!(!destination_exists);
    let control = TransferControl::new();
    control.cancel();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let error = proposal.confirm(&control, &tx).await.unwrap_err();
    assert_eq!(error.to_string(), "internal error: transfer canceled");
    assert!(!sibling.try_exists().unwrap());
    assert_eq!(
        fs::read(source_root.path().join("source.bin"))
            .await
            .unwrap(),
        payload
    );
    assert!(store.move_recoveries(None, 1).unwrap().is_empty());
}

#[tokio::test]
async fn retained_proposal_drop_releases_source_and_destination() {
    let (source_root, dest_root, source, unpinned, held, store, _) = proposal_parts(None).await;
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store, held)
        .await
        .unwrap();
    let (_, _, sibling) = proposal.review();
    assert!(!sibling.try_exists().unwrap());
    drop(proposal);
    std::fs::rename(
        source_root.path().join("source.bin"),
        source_root.path().join("renamed.bin"),
    )
    .expect("dropping the proposal releases the source pin");
    let parent = dest_root.path().join("parent");
    std::fs::rename(&parent, dest_root.path().join("moved-parent"))
        .expect("dropping the proposal releases the destination parent");
}

#[tokio::test]
async fn retained_proposal_competing_destination_keeps_source() {
    let (source_root, dest_root, source, unpinned, held, store, payload) =
        proposal_parts(Some(b"existing destination wins")).await;
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .unwrap();
    let (_, _, sibling) = proposal.review();
    let sibling = sibling.to_owned();
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let error = proposal.confirm(&control, &tx).await.unwrap_err();
    assert!(matches!(error, BackendError::Conflict { .. }));
    assert_eq!(
        fs::read(source_root.path().join("source.bin"))
            .await
            .unwrap(),
        payload
    );
    assert_eq!(
        fs::read(dest_root.path().join("parent/moved.bin"))
            .await
            .unwrap(),
        b"existing destination wins"
    );
    assert!(store.move_recoveries(None, 1).unwrap().is_empty());
    // A definite late conflict owns cleanup: the app-created private
    // sibling is gone, not merely empty.
    assert!(!sibling.try_exists().unwrap());
}

#[tokio::test]
async fn retained_proposal_success_restores_after_restart() {
    let (source_root, dest_root, source, unpinned, held, store, payload) =
        proposal_parts(None).await;
    // Exercise Connect against the disposable SMB share before the transfer.
    let share = std::env::var("IRIS_TEST_SHARE_NAME")
        .ok()
        .map(|share_path| {
            use iris_platform_integration::mount::{
                mount_network_share, NetworkMountProtocol, NetworkMountRequest, VolumeKind,
            };
            let drive = mount_network_share(&NetworkMountRequest {
                protocol: NetworkMountProtocol::Smb,
                server: "localhost".into(),
                share_path,
                username: None,
            })
            .unwrap();
            assert_eq!(drive.kind, VolumeKind::OtherNetwork);
            assert!(drive.ejectable);
            assert!(drive.mount_path.join("fixture").is_file());
            drive.mount_path
        });
    let (dest_root, held) = if let Some(root) = share.clone() {
        drop(held);
        let dir = tempfile::tempdir_in(&root).unwrap();
        fs::create_dir(dir.path().join("parent")).await.unwrap();
        let relative = dir
            .path()
            .strip_prefix(&root)
            .unwrap()
            .join("parent/moved.bin");
        let reservation = LocalFsAdapter::new(root, BackendId("local-pin-dst".into()))
            .reserve_share_destination(&relative)
            .unwrap();
        (dir, reservation)
    } else {
        (dest_root, held)
    };
    let mut proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .unwrap();
    let (_, destination, sibling) = proposal.review();
    assert_eq!(
        destination.file_name().unwrap(),
        std::ffi::OsStr::new("moved.bin")
    );
    let sibling = sibling.to_owned();
    assert!(!sibling.try_exists().unwrap());
    struct Upload(Arc<AtomicU32>);
    #[async_trait]
    impl iris_backends::localfs::adapter::StageTransport for Upload {
        async fn open_installed_link(
            &self,
            path: &std::path::Path,
            meta: &std::fs::Metadata,
        ) -> Option<ReadHandle> {
            assert_ne!(path.file_name().unwrap(), std::ffi::OsStr::new("moved.bin"));
            assert!(fs::write(path.with_file_name("moved.bin"), b"changed")
                .await
                .is_err());
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(ReadHandle {
                stream: Box::pin(fs::File::open(path).await.unwrap()),
                content_length: Some(meta.len()),
                content_range: None,
            })
        }

        async fn try_write(
            &self,
            _path: &std::path::Path,
            stage: &mut tokio::fs::File,
            mut reader: std::pin::Pin<&mut (dyn tokio::io::AsyncRead + Send)>,
            length: u64,
            _readback: Option<&mut dyn iris_core_domain::types::read_handle::StageReadback>,
        ) -> std::io::Result<bool> {
            assert_eq!(tokio::io::copy(&mut reader, stage).await?, length);
            stage.sync_all().await?;
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        }
    }
    let uploads = Arc::new(AtomicU32::new(0));
    proposal.set_stage_transport(Upload(uploads.clone()));
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = proposal.confirm(&control, &tx).await.unwrap();
    assert!(result.removed_pinned_source);
    assert_eq!(
        uploads.load(std::sync::atomic::Ordering::SeqCst),
        if share.is_some() { 2 } else { 1 }
    );
    assert!(!source_root.path().join("source.bin").try_exists().unwrap());
    assert_eq!(
        fs::read(dest_root.path().join("parent/moved.bin"))
            .await
            .unwrap(),
        payload
    );
    if let Some(root) = share {
        use iris_backends::localfs::move_pin::windows::ShareSource;
        let parent = dest_root.path().join("parent");
        let id = BackendId("local-pin-dst".into());
        let mut selected = localfs_pinned_entry(
            &LocalFsAdapter::new(parent.clone(), id.clone()),
            &id,
            "moved.bin",
        )
        .await;
        let original = parent.join("moved.bin");
        selected.display_path = original
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .unwrap()
            .into();
        let local = LocalFsAdapter::new(
            source_root.path().to_owned(),
            BackendId("local-pin-src".into()),
        );
        let returned = source_root.path().join("returned.bin");
        let recovery = parent.join("moved.bin.iris-recovery");
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Outcome {
            ShortRead,
            Cancel,
            Conflict,
            Success,
        }
        use Outcome::*;
        // Same held share and consent, with the SSH stream supplied or
        // declined. Only the simulated stream can inject a short read.
        for (mapped, outcome) in [
            (true, ShortRead),
            (true, Cancel),
            (false, Cancel),
            (true, Conflict),
            (false, Conflict),
            (true, Success),
            (false, Success),
        ] {
            let control = TransferControl::new();
            let held = local
                .reserve_move_destination(std::path::Path::new("returned.bin"))
                .unwrap();
            let proposal =
                crate::executor::ShareMove::new(ShareSource::open(&root, &selected).unwrap(), held);
            let opened = std::sync::atomic::AtomicBool::new(false);
            let result = proposal
                .confirm(
                    |name| async {
                        // Never consult the ordinary (possibly mis-mapped) name:
                        // only the fresh, identity-checked link may supply the stream.
                        assert_ne!(name, "moved.bin");
                        opened.store(true, std::sync::atomic::Ordering::SeqCst);
                        if outcome == Conflict {
                            fs::write(&returned, b"winner").await.unwrap();
                        }
                        let bytes = if mapped {
                            let path = parent.join(name);
                            let bytes = fs::read(&path).await.unwrap();
                            assert_eq!(bytes.as_slice(), payload);
                            assert!(fs::write(&path, b"changed").await.is_err());
                            Some(bytes)
                        } else {
                            None
                        };
                        if outcome == Cancel {
                            control.cancel();
                        }
                        let mut bytes = bytes?;
                        let length = bytes.len() as u64;
                        if outcome == ShortRead {
                            bytes.pop();
                        }
                        Some(ReadHandle {
                            content_length: Some(length),
                            content_range: None,
                            stream: Box::pin(std::io::Cursor::new(bytes)),
                        })
                    },
                    &control,
                    &tx,
                )
                .await;
            assert!(opened.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 1);
            if outcome == Success {
                assert!(result.unwrap().removed_pinned_source);
                assert_eq!(fs::read(&returned).await.unwrap(), payload);
                assert!(!original.exists());
                assert_eq!(fs::read(&recovery).await.unwrap(), payload);
                // Share originals are restored manually, never by reopening
                // a persisted network path in the local recovery journal.
                fs::rename(&recovery, &original).await.unwrap();
                fs::remove_file(&returned).await.unwrap();
            } else {
                assert!(result.is_err());
                if outcome == Conflict {
                    assert_eq!(fs::read(&returned).await.unwrap(), b"winner");
                    fs::remove_file(&returned).await.unwrap();
                }
            }
            assert!(!returned.exists());
            assert_eq!(fs::read(&original).await.unwrap(), payload);
        }
    }
    drop(store);
    let store = JobStore::open(&source_root.path().join("jobs.sqlite")).unwrap();
    let rows = store.move_recoveries(None, 2).unwrap();
    let [intent] = rows.as_slice() else {
        panic!("expected one durable intent");
    };
    assert!(crate::move_recovery::restore_selected(&store, intent));
    assert!(crate::move_recovery::clear_selected(&store, intent));
    assert_eq!(
        fs::read(source_root.path().join("source.bin"))
            .await
            .unwrap(),
        payload
    );
    assert!(JobStore::open(&source_root.path().join("jobs.sqlite"))
        .unwrap()
        .move_recovery(&intent.recovery_id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn retained_proposal_discard_lifecycle_removes_empty_sibling_after_restart() {
    let (source_root, dest_root, source, unpinned, held, store, payload) =
        proposal_parts(None).await;
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .unwrap();
    let (_, _, sibling) = proposal.review();
    let sibling = sibling.to_owned();
    assert!(!sibling.try_exists().unwrap());
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    // The real lifecycle: confirm performs the Move, installing the
    // destination and journaling one row for it.
    let result = proposal.confirm(&control, &tx).await.unwrap();
    assert!(result.removed_pinned_source);
    let rows = store.move_recoveries(None, 2).unwrap();
    let [intent] = rows.as_slice() else {
        panic!("expected one durable intent");
    };
    let intent = intent.clone();
    drop(store);
    // Simulated restart: the Jobs check route verifies the retained copy.
    let db = source_root.path().join("jobs.sqlite");
    let store = JobStore::open(&db).unwrap();
    let selected = store.move_recovery(&intent.recovery_id).unwrap().unwrap();
    assert_eq!(
        crate::move_recovery::check_selected(&store, &selected),
        Some(crate::move_recovery::VerifiedLocation::Retained)
    );
    // The same confirmed-discard call the Jobs bridge makes.
    assert!(crate::move_recovery::discard_selected(&store, &selected));
    drop(store);
    let store = JobStore::open(&db).unwrap();
    assert!(store.move_recovery(&intent.recovery_id).unwrap().is_none());
    let (_, retained) = intent.paths().unwrap();
    assert!(!retained.try_exists().unwrap());
    // Finished ownership: the resolved row takes its now-empty sibling.
    assert!(!sibling.try_exists().unwrap());
    assert_eq!(
        fs::read(dest_root.path().join("parent/moved.bin"))
            .await
            .unwrap(),
        payload
    );
}

#[derive(Clone, Copy, PartialEq)]
enum RetentionCase {
    InvalidDirectory,
    MovedDirectory,
    Conflict,
    Mismatch,
    Cancel,
    Restore,
}

async fn check_localfs_retention(case: RetentionCase) {
    use iris_backends::localfs::move_pin::{require_move_source_pin, windows::RecoverySibling};
    use RetentionCase::*;

    let source_root = tempdir().expect("create source tempdir");
    let destination_root = tempdir().expect("create destination tempdir");
    let payload = b"pinned windows source stays";
    let source = source_root.path().join("source.bin");
    fs::write(&source, payload)
        .await
        .expect("write synthetic source");
    let parent = destination_root.path().join("parent");
    fs::create_dir(&parent).await.unwrap();
    let destination = parent.join("moved.bin");
    let dst_id = BackendId("local-pin-dst".to_string());
    let held = LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id)
        .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
        .unwrap();
    assert!(!destination.try_exists().unwrap());
    // A competing creator can still win the leaf after the parent is held.
    let expected: &[u8] = if case == Mismatch {
        b"qinned windows source stays"
    } else if matches!(case, Conflict | InvalidDirectory | MovedDirectory) {
        let existing = b"existing destination wins";
        fs::write(&destination, existing)
            .await
            .expect("write conflicting destination");
        existing
    } else {
        payload
    };
    let src_id = BackendId("local-pin-src".to_string());
    let mut src_backend = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    assert!(src_backend.inner.capabilities().can_pin_move_source);
    assert!(!src_backend.inner.capabilities().can_conditional_trash);
    let (real, dst) = held.relay_target();
    let observed_ids: Arc<Mutex<Option<(StableId, StableId)>>> = Arc::new(Mutex::new(None));
    let mut wrapped;
    let destination_backend: &dyn BackendAdapter = if case == Mismatch {
        // The fault adapter must own its inner backend, not borrow it.
        let path = held.physical_path();
        wrapped = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
            path.parent().unwrap().to_owned(),
            dst.key.backend_id.clone(),
        ));
        wrapped.corrupt_after_write = Some(path.to_owned());
        wrapped.corrupted_destination_ids = Arc::clone(&observed_ids);
        &wrapped
    } else {
        real
    };
    let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
    let db = source_root.path().join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let saved = source_root.path().join("saved");
    let pinned = src_backend.inner.pin_move_source(&src).await.unwrap();
    let other = source_root.path().join("other");
    let setup = if case == MovedDirectory {
        fs::create_dir(&other).await.unwrap();
        fs::write(other.join("source.bin"), payload).await.unwrap();
        let adapter = LocalFsAdapter::new(other.clone(), src_id.clone());
        let entry = localfs_pinned_entry(&adapter, &src_id, "source.bin").await;
        adapter.pin_move_source(&entry).await.unwrap()
    } else {
        pinned.clone()
    };
    let provision = || MoveRetention::provision(store.clone(), &setup, &src_id, "saved");
    let retention = provision().unwrap();
    assert!(matches!(provision(), Err(RetentionError::Pin)));
    if case == InvalidDirectory {
        fs::rename(&saved, source_root.path().join("first"))
            .await
            .unwrap();
        provision().unwrap();
    }
    if case == MovedDirectory {
        use iris_backends::localfs::stable_id::get_stable_id;
        src_backend
            .inner
            .release_move_source_pin(&setup)
            .await
            .unwrap();
        let original = other.join("saved");
        let id = get_stable_id(&original).unwrap();
        fs::rename(original, &saved).await.unwrap();
        // Only parent binding should reject this otherwise valid sibling.
        require_move_source_pin(&pinned, &src_id)
            .unwrap()
            .with_parent(|parent| RecoverySibling::hold(parent, std::path::Path::new("saved"), &id))
            .unwrap();
    }
    drop(store);
    let control = TransferControl::new();
    if case == Cancel {
        src_backend.cancel_before_handoff = Some(control.clone());
    }
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let source_backend: &dyn BackendAdapter = if case == Restore {
        &src_backend.inner
    } else {
        &src_backend
    };
    let options = MoveCopyOptions {
        retention: Some(retention),
        on_conflict: if matches!(case, InvalidDirectory | MovedDirectory) {
            ConflictResolution::Overwrite
        } else {
            ConflictResolution::Fail
        },
        control: Some(&control),
        ..Default::default()
    };
    if case == Restore {
        for (object, server_side, on_conflict) in [
            (&src, false, ConflictResolution::Fail),
            (&pinned, true, ConflictResolution::Fail),
            (&pinned, false, ConflictResolution::Rename),
        ] {
            let refused = move_via_copy_with_verify_and_control(
                source_backend,
                object,
                destination_backend,
                dst,
                &tx,
                MoveCopyOptions {
                    server_side,
                    on_conflict,
                    ..options.clone()
                },
            )
            .await;
            assert!(matches!(refused, Err(BackendError::Unsupported { .. })));
            assert!(!destination.try_exists().unwrap());
        }
        assert!(std::fs::rename(&source, source_root.path().join("probe")).is_err());
    }
    let probe = destination_root.path().join("renamed");
    assert!(std::fs::rename(&parent, &probe).is_err());
    let result = move_via_copy_with_verify_and_control(
        source_backend,
        &pinned,
        destination_backend,
        dst,
        &tx,
        options,
    )
    .await;
    assert!(std::fs::rename(&parent, &probe).is_err());
    drop(held);
    std::fs::rename(&parent, &probe).expect("dropping reservation releases destination parent");
    std::fs::rename(probe, &parent).unwrap();
    assert!(require_move_source_pin(&pinned, &src_id)
        .unwrap()
        .try_clone_file()
        .is_err());
    source_backend
        .release_move_source_pin(&pinned)
        .await
        .unwrap();
    if case != Restore {
        assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 2);
    }
    assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
    if case != Restore {
        for leaf in ["source.bin"] {
            let path = source_root.path().join(leaf);
            let probe = source_root.path().join("release-probe");
            std::fs::rename(&path, &probe).expect("move must release source and sibling handles");
            std::fs::rename(probe, path).unwrap();
        }
    }
    let store = JobStore::open(&db).unwrap();
    match case {
        Restore => {
            assert!(result.unwrap().removed_pinned_source);
            assert!(!source.try_exists().unwrap());
            let rows = store.move_recoveries(None, 2).unwrap();
            let [intent] = rows.as_slice() else {
                panic!("expected one durable intent")
            };
            let retained = source_root.path().join("saved").join(&intent.recovery_id);
            assert_eq!(fs::read(retained).await.unwrap(), payload);
            assert!(crate::move_recovery::restore_selected(&store, intent));
            assert!(crate::move_recovery::clear_selected(&store, intent));
        }
        Cancel => {
            assert!(control.cancel_token().is_cancelled());
            let BackendError::Internal(error) = result.unwrap_err() else {
                panic!("expected cancellation")
            };
            assert_eq!(error.to_string(), "transfer canceled");
        }
        Mismatch => {
            let (before, after) = observed_ids
                .lock()
                .unwrap()
                .take()
                .expect("in-place mutation must record the committed destination identity");
            assert_eq!(
                before, after,
                "in-place destination content mutation must preserve its native file identity"
            );
            assert!(
                matches!(&result, Err(BackendError::Conflict { .. })),
                "a changed committed destination must block source removal: {result:?}"
            );
        }
        InvalidDirectory | MovedDirectory => assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "retention preflight"
            })
        )),
        Conflict => assert!(matches!(result, Err(BackendError::Conflict { .. }))),
    }
    assert!(store.move_recoveries(None, 1).unwrap().is_empty());
    if case == Restore {
        // Restore followed by Clear resolves the record, so the
        // now-empty sibling is removed with it.
        assert!(!source_root.path().join("saved").try_exists().unwrap());
    } else if matches!(case, InvalidDirectory | MovedDirectory) {
        // Reservation preparation refused before the attempt started, so
        // no cleanup ran; the provisioned sibling is preserved untouched.
        assert!(std::fs::read_dir(source_root.path().join("saved"))
            .unwrap()
            .next()
            .is_none());
    } else {
        // Definite failure before any durable record: the relay removed
        // the exact empty sibling it created, before releasing the pin.
        assert!(!source_root.path().join("saved").try_exists().unwrap());
    }
    assert_eq!(fs::read(&source).await.unwrap(), payload);
    assert_eq!(fs::read(&destination).await.unwrap(), expected);
    let mut entries = fs::read_dir(&parent).await.unwrap();
    assert_eq!(
        entries.next_entry().await.unwrap().unwrap().path(),
        destination
    );
    assert!(entries.next_entry().await.unwrap().is_none());
    std::fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .expect("source pin must no longer block writes");
}

async fn aborted_localfs_pinned_move(fault: MidCopyFault) -> Option<BackendError> {
    let control = match &fault {
        MidCopyFault::ReadFailure | MidCopyFault::Stall(_) => None,
        MidCopyFault::Cancel(control) => Some(control),
    };
    let sandbox = tempdir().expect("create source tempdir");
    let source_root = sandbox.path().join("source");
    std::fs::create_dir(&source_root).unwrap();
    let source = source_root.join("source.bin");
    let destination_root = tempdir().expect("create destination tempdir");
    let payload = b"pinned windows mid-copy failure bytes";
    fs::write(&source, payload)
        .await
        .expect("write synthetic source");
    let src_id = BackendId("local-pin-src".to_string());
    let dst_id = BackendId("local-pin-dst".to_string());
    let src_backend = LocalFsPinMoveAdapter {
        mid_copy_fault: Some(fault.clone()),
        ..LocalFsPinMoveAdapter::new(LocalFsAdapter::new(source_root.clone(), src_id.clone()))
    };
    // Eligible trusted Windows LocalFS roots support identity-bound source pinning.
    assert!(src_backend.inner.capabilities().can_pin_move_source);
    assert!(!src_backend.inner.capabilities().can_conditional_trash);
    assert!(src_backend.capabilities().can_pin_move_source);
    assert!(!src_backend.capabilities().can_conditional_trash);
    let dst_backend = LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id.clone());
    let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
    let dst = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: dst_id.clone(),
            stable_id: StableId("moved.bin".to_string()),
        },
        parent_stable_id: None,
        display_path: "moved.bin".to_string(),
    };
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let movement = move_via_copy_with_verify_and_control(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        MoveCopyOptions {
            control,
            ..Default::default()
        },
    );
    let error = if let MidCopyFault::Stall(pending) = &fault {
        let mut movement = Box::pin(movement);
        tokio::select! {
            _ = &mut movement => panic!("move finished before stalling"),
            signal = tokio::time::timeout(Duration::from_secs(10), pending.notified()) => {
                signal.expect("second pinned read never polled");
            }
        }
        let renamed = source_root.join("renamed.bin");
        let relocated = sandbox.path().join("relocated");
        for (from, to) in [(&source, &renamed), (&source_root, &relocated)] {
            let denied = std::fs::rename(from, to).unwrap_err();
            // ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION.
            assert!(matches!(denied.raw_os_error(), Some(5 | 32)), "{denied}");
        }
        // Drop the owner, not a pinned borrow. No cooperative release runs.
        drop(movement);
        std::fs::rename(&source, &renamed).expect("file still pinned");
        std::fs::rename(&renamed, &source).unwrap();
        std::fs::rename(&source_root, &relocated).expect("directory still pinned");
        std::fs::rename(&relocated, &source_root).unwrap();
        None
    } else {
        Some(
            movement
                .await
                .expect_err("mid-copy fault must fail the move"),
        )
    };
    assert_eq!(fs::read(&source).await.unwrap(), payload);
    assert!(!destination_root.path().join("moved.bin").exists());
    let residue: Vec<_> = std::fs::read_dir(destination_root.path())
        .expect("list destination")
        .map(|entry| entry.expect("read destination entry").file_name())
        .collect();
    assert!(
        residue.is_empty(),
        "mid-copy failure must clean destination staging, found {residue:?}"
    );
    assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        src_backend.release_calls.load(Ordering::Relaxed),
        u32::from(error.is_some())
    );
    error
}

#[tokio::test]
async fn localfs_pinned_move_drop_mid_copy_releases_pins() {
    let pending = Arc::new(tokio::sync::Notify::new());
    assert!(aborted_localfs_pinned_move(MidCopyFault::Stall(pending))
        .await
        .is_none());
}

#[tokio::test]
async fn localfs_pinned_move_mid_copy_source_read_failure_aborts() {
    let error = aborted_localfs_pinned_move(MidCopyFault::ReadFailure)
        .await
        .unwrap();
    let BackendError::Internal(injected) = &error else {
        panic!("expected the injected I/O failure, got {error:?}");
    };
    assert_eq!(
        injected
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::Other)
    );
    assert!(
        injected
            .to_string()
            .contains("injected mid-copy source read failure"),
        "unexpected I/O error: {injected}"
    );
}

#[tokio::test]
async fn localfs_pinned_move_mid_copy_cancellation_aborts() {
    let control = TransferControl::new();
    let error = aborted_localfs_pinned_move(MidCopyFault::Cancel(control.clone()))
        .await
        .unwrap();
    assert!(control.cancel_token().is_cancelled());
    let BackendError::Internal(canceled) = &error else {
        panic!("expected transfer cancellation, got {error:?}");
    };
    assert_eq!(
        canceled.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(canceled.to_string(), "transfer canceled");
}
