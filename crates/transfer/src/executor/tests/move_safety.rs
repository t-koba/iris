//! Move-safety and pinned-move behavior tests: verification-gated deletes,
//! cancellation before and at verification completion, pin release on
//! failure, and retained-move recovery proposals.
use super::support::*;
use super::*;

async fn relay_move_with_blocked_verification(cancel_while_pending: bool, cancel_on_finish: bool) {
    let control = TransferControl::new();
    let gate = Arc::new(VerificationReadGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        cancel_on_finish: cancel_on_finish.then(|| control.clone()),
    });
    let mut source = MockBackend::new("src", false);
    source.can_etag = false;
    let src_backend = Arc::new(source);
    let mut dst_backend = MockBackend::new("dst", false);
    // Only strong verification reads the destination, after the copy finishes.
    dst_backend.verification_read_gate = Some(Arc::clone(&gate));
    let dst_backend = Arc::new(dst_backend);
    let payload = b"keep the completed destination";
    src_backend.put("a.bin", payload);
    let mut task = tokio::spawn({
        let src_backend = Arc::clone(&src_backend);
        let dst_backend = Arc::clone(&dst_backend);
        let control = control.clone();
        async move {
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
            execute_copy_delete_move(
                src_backend.as_ref(),
                &make_ref("src", "a.bin"),
                dst_backend.as_ref(),
                &make_ref("dst", "b.bin"),
                &tx,
                MoveCopyOptions {
                    control: Some(&control),
                    user_requested_strong_verify: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await
        }
    });
    let deadline = Duration::from_secs(2);
    tokio::time::timeout(deadline, gate.started.notified())
        .await
        .expect("strong verification must start");
    assert_eq!(
        dst_backend.get("b.bin").as_deref(),
        Some(payload.as_slice())
    );
    assert_eq!(dst_backend.stream_write_count(), 1);
    assert!(src_backend.deleted_paths().is_empty());

    let result = if cancel_while_pending {
        control.cancel();
        // The independent task must wake and return before we release verification.
        let completed = tokio::time::timeout(deadline, &mut task).await;
        gate.release.notify_one();
        if completed.is_err() {
            task.abort();
        }
        completed.expect("cancellation must wake blocked verification")
    } else {
        gate.release.notify_one();
        tokio::time::timeout(deadline, &mut task)
            .await
            .expect("released verification must finish")
    }
    .expect("transfer task must not panic");

    if cancel_while_pending || cancel_on_finish {
        assert!(
            src_backend.deleted_paths().is_empty(),
            "canceled source was deleted"
        );
        let error = result.expect_err("canceled move must not succeed");
        assert_eq!(error.to_string(), "internal error: transfer canceled");
        let BackendError::Internal(inner) = error else {
            panic!("expected the existing copy-cancellation representation");
        };
        assert_eq!(
            inner.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(
            src_backend.get("a.bin").as_deref(),
            Some(payload.as_slice())
        );
    } else {
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));
        assert!(src_backend.deleted_paths().is_empty());
        assert_eq!(
            src_backend.get("a.bin").as_deref(),
            Some(payload.as_slice())
        );
    }
    assert_eq!(
        dst_backend.get("b.bin").as_deref(),
        Some(payload.as_slice())
    );
    assert_eq!(dst_backend.stream_write_count(), 1);
    assert!(dst_backend.deleted_paths().is_empty());
}

#[tokio::test]
async fn relay_move_cancellation_wakes_blocked_verification_and_retains_both_copies() {
    relay_move_with_blocked_verification(true, false).await;
}

#[tokio::test]
async fn relay_move_cancellation_at_verification_completion_skips_delete() {
    relay_move_with_blocked_verification(false, true).await;
}

#[tokio::test]
async fn relay_move_uncancelled_retains_source_without_conditional_removal() {
    relay_move_with_blocked_verification(false, false).await;
}

#[tokio::test]
async fn pinned_move_releases_source_after_copy_failure() {
    let mut source = MockBackend::new("versioned", false);
    source.versioned = true;
    source.read_failures_remaining.store(1, Ordering::Relaxed);
    let source = Arc::new(source);
    let destination = MockBackend::new("destination", false);
    let src = make_ref("versioned", "a.bin");
    let dst = make_ref("destination", "b.bin");
    source.put(&src.display_path, b"source revision");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        source.as_ref(),
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(result.is_err());
    assert_eq!(source.pin_release_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        source.get(&src.display_path).as_deref(),
        Some(b"source revision".as_slice())
    );
    assert!(destination.get(&dst.display_path).is_none());
    assert!(source.removed_revision.lock().unwrap().is_none());
}

#[tokio::test]
async fn aborted_relay_move_drops_pinned_source_without_explicit_release() {
    let mut source = MockBackend::new("versioned", false);
    source.versioned = true;
    let payload: Vec<u8> = (0..256 * 1024).map(|index| (index % 251) as u8).collect();
    source.put("a.bin", &payload);
    let pin_drops = Arc::new(AtomicU32::new(0));
    source.pin_drop_counter = Some(Arc::clone(&pin_drops));
    let source = Arc::new(source);
    let mut destination = MockBackend::new("destination", false);
    let gate = Arc::new(StreamWriteGate::new(Arc::clone(&source.source_bytes_read)));
    destination.stream_write_gate = Some(Arc::clone(&gate));
    let destination = Arc::new(destination);
    let src = make_ref("versioned", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let task = tokio::spawn({
        let source = Arc::clone(&source);
        let destination = Arc::clone(&destination);
        let src = src.clone();
        let dst = dst.clone();
        async move {
            move_via_copy_with_verify_and_control(
                source.as_ref(),
                &src,
                destination.as_ref(),
                &dst,
                &tx,
                MoveCopyOptions {
                    server_side: false,
                    ..MoveCopyOptions::default()
                },
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
        .await
        .expect("destination should block after the source is pinned and partially read");
    task.abort();
    let join = task.await;
    assert!(join.is_err(), "aborted transfer should not complete");
    assert!(
        join.unwrap_err().is_cancelled(),
        "abort should cancel the transfer task"
    );

    assert_eq!(
        pin_drops.load(Ordering::Relaxed),
        1,
        "dropping the transfer future must release the pinned RAII context"
    );
    assert_eq!(
        source.pin_release_calls.load(Ordering::Relaxed),
        0,
        "explicit async pin release cannot run after the future is dropped"
    );
    assert_eq!(
        source.get(&src.display_path).as_deref(),
        Some(payload.as_slice()),
        "aborted move must leave the source revision untouched"
    );
    assert!(source.deleted_paths().is_empty());
    assert!(source.removed_revision.lock().unwrap().is_none());
    assert!(destination.get(&dst.display_path).is_none());
    assert_eq!(destination.stream_write_count(), 0);
}

#[tokio::test]
async fn pinned_move_releases_source_after_verification_cancellation() {
    let control = TransferControl::new();
    let gate = Arc::new(VerificationReadGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        cancel_on_finish: None,
    });
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.verification_read_gate = Some(Arc::clone(&gate));
    let src_backend = Arc::new(backend);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    src_backend.put(&src.display_path, b"original revision");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let task_backend = Arc::clone(&src_backend);
    let task_control = control.clone();
    let task_src = src.clone();
    let task_dst = dst.clone();
    let src_path = src.display_path.clone();
    let dst_path = dst.display_path.clone();
    let task = tokio::spawn(async move {
        move_via_copy_with_verify_and_control(
            task_backend.as_ref(),
            &task_src,
            task_backend.as_ref(),
            &task_dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                control: Some(&task_control),
                ..MoveCopyOptions::default()
            },
        )
        .await
    });

    gate.started.notified().await;
    control.cancel();
    gate.release.notify_one();
    assert!(task.await.unwrap().is_err());
    assert_eq!(src_backend.pin_release_calls.load(Ordering::Relaxed), 1);
    assert!(src_backend.removed_revision.lock().unwrap().is_none());
    let source_after_copy = src_backend.get(&src_path).unwrap();
    let destination_after_copy = src_backend.get(&dst_path).unwrap();
    assert_ne!(source_after_copy, b"original revision");
    assert_eq!(destination_after_copy, b"original revision");
}

#[tokio::test]
async fn localfs_move_is_refused_before_copy_and_source_removal() {
    let source_root = tempdir().expect("create source tempdir");
    let destination_root = tempdir().expect("create destination tempdir");
    let source_path = source_root.path().join("source.bin");
    let destination_path = destination_root.path().join("destination.bin");
    fs::write(&source_path, b"source bytes")
        .await
        .expect("write synthetic source");
    let source = LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        BackendId("local-source".into()),
    );
    let destination = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-destination".into()),
    );
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let error = move_via_copy_with_verify_and_control(
        &source,
        &make_ref("local-source", "source.bin"),
        &destination,
        &make_ref("local-destination", "destination.bin"),
        &tx,
        MoveCopyOptions::default(),
    )
    .await
    .expect_err("LocalFS must not advertise identity-bound source removal");

    assert!(matches!(error, BackendError::Unsupported { .. }));
    assert_eq!(fs::read(&source_path).await.unwrap(), b"source bytes");
    assert!(!destination_path.exists());
    let mut entries = fs::read_dir(destination_root.path()).await.unwrap();
    assert!(entries.next_entry().await.unwrap().is_none());
}

// Windows-only synthetic end-to-end of the production LocalFS pin
// lifecycle through `move_via_copy_with_verify_and_control`. The wrapper
// opts into `can_pin_move_source` and injects test faults; pin/stat/read/delete/release
// all run the production `LocalFsAdapter` against tempdirs.
#[cfg(windows)]
struct LocalFsPinMoveAdapter {
    inner: LocalFsAdapter,
    cancel_before_handoff: Option<TransferControl>,
    release_calls: AtomicU32,
    delete_calls: AtomicU32,
    mid_copy_fault: Option<MidCopyFault>,
    corrupt_after_write: Option<std::path::PathBuf>,
}

#[cfg(windows)]
impl LocalFsPinMoveAdapter {
    fn new(inner: LocalFsAdapter) -> Self {
        Self {
            inner,
            cancel_before_handoff: None,
            release_calls: AtomicU32::new(0),
            delete_calls: AtomicU32::new(0),
            mid_copy_fault: None,
            corrupt_after_write: None,
        }
    }
}

#[cfg(windows)]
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
            let mut bytes = fs::read(path).await.unwrap();
            bytes[0] ^= 1;
            fs::write(path, bytes).await.unwrap();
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

#[cfg(windows)]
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
#[cfg(windows)]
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
    // Production LocalFS never advertises identity-bound source removal.
    assert!(!src_backend.inner.capabilities().can_pin_move_source);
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

#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_invalid_retention_prevents_overwrite() {
    check_localfs_retention(RetentionCase::InvalidDirectory).await;
    check_localfs_retention(RetentionCase::MovedDirectory).await;
}

// A conflicting destination fails the move, keeps the source intact, and
// still releases the production pin.
#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_conflict_keeps_source_and_releases_pin() {
    check_localfs_retention(RetentionCase::Conflict).await;
}

#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_destination_hash_mismatch_keeps_source_and_releases_pin() {
    check_localfs_retention(RetentionCase::Mismatch).await;
}

#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_verified_retention_restores_after_restart() {
    check_localfs_retention(RetentionCase::Restore).await;
}

#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_cancel_after_verify_skips_retention() {
    check_localfs_retention(RetentionCase::Cancel).await;
}

#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(windows)]
#[tokio::test]
async fn retained_proposal_success_restores_after_restart() {
    let (source_root, dest_root, source, unpinned, held, store, payload) =
        proposal_parts(None).await;
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .unwrap();
    let (_, destination, sibling) = proposal.review();
    assert_eq!(
        destination.file_name().unwrap(),
        std::ffi::OsStr::new("moved.bin")
    );
    let sibling = sibling.to_owned();
    assert!(!sibling.try_exists().unwrap());
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = proposal.confirm(&control, &tx).await.unwrap();
    assert!(result.removed_pinned_source);
    assert!(!source_root.path().join("source.bin").try_exists().unwrap());
    assert_eq!(
        fs::read(dest_root.path().join("parent/moved.bin"))
            .await
            .unwrap(),
        payload
    );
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

#[cfg(windows)]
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

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq)]
enum RetentionCase {
    InvalidDirectory,
    MovedDirectory,
    Conflict,
    Mismatch,
    Cancel,
    Restore,
}

#[cfg(windows)]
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
    assert!(!src_backend.inner.capabilities().can_pin_move_source);
    assert!(!src_backend.inner.capabilities().can_conditional_trash);
    let (real, dst) = held.relay_target();
    let mut wrapped;
    let destination_backend: &dyn BackendAdapter = if case == Mismatch {
        // The fault adapter must own its inner backend, not borrow it.
        let path = held.physical_path();
        wrapped = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
            path.parent().unwrap().to_owned(),
            dst.key.backend_id.clone(),
        ));
        wrapped.corrupt_after_write = Some(path.to_owned());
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
            let BackendError::Internal(error) = result.unwrap_err() else {
                panic!("expected a strong verification failure");
            };
            assert!(
                error
                    .to_string()
                    .starts_with("verify strong failed: hash mismatch:"),
                "{error}"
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

#[cfg(windows)]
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
    // Production LocalFS never advertises identity-bound source removal.
    assert!(!src_backend.inner.capabilities().can_pin_move_source);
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

#[cfg(windows)]
#[tokio::test]
async fn localfs_pinned_move_drop_mid_copy_releases_pins() {
    let pending = Arc::new(tokio::sync::Notify::new());
    assert!(aborted_localfs_pinned_move(MidCopyFault::Stall(pending))
        .await
        .is_none());
}

#[cfg(windows)]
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

#[cfg(windows)]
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

#[tokio::test]
async fn copy_delete_move_without_revision_removal_is_refused_before_copy() {
    let source = MockBackend::new("s3-compatible", false);
    let destination = MockBackend::new("dst", false);
    let src = make_ref("s3-compatible", "a.bin");
    let dst = make_ref("dst", "b.bin");
    source.put("a.bin", b"source");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;
    assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    assert!(destination.get("b.bin").is_none());
}

#[tokio::test]
async fn conditional_move_rejects_source_aliases_before_overwrite() {
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let src = make_ref("src", "a.bin");
    let mut same_key = src.clone();
    same_key.display_path = "alias.bin".into();
    let mut same_path = src.clone();
    same_path.key.stable_id = StableId("other".into());
    for dst in [&src, &same_key, &same_path] {
        let mut backend = MockBackend::new("src", false);
        backend.conditional_trash_etag = Some(Mutex::new(Some(r#""old""#.into())));
        backend.expect_overwrite = true;
        backend.put("a.bin", b"source");
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            dst,
            &tx,
            MoveCopyOptions {
                on_conflict: ConflictResolution::Overwrite,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(backend.get("a.bin"), Some(b"source".to_vec()));
        assert_eq!(*backend.stream_writes.lock().unwrap(), 0);
        assert_eq!(backend.range_writes.load(Ordering::Relaxed), 0);
        assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    }
}

#[tokio::test]
async fn relay_move_without_a_strong_tag_never_creates_or_overwrites() {
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    for tag in [None, Some(r#"W/"weak""#), Some("malformed")] {
        let mut source = MockBackend::new("src", false);
        source.conditional_trash_etag = Some(Mutex::new(tag.map(str::to_owned)));
        source.put("a.bin", b"source");
        let destination = MockBackend::new("dst", false);
        for on_conflict in [ConflictResolution::Fail, ConflictResolution::Overwrite] {
            if matches!(on_conflict, ConflictResolution::Overwrite) {
                destination.put("b.bin", b"existing");
            }
            let before = destination.get("b.bin");
            let result = move_via_copy_with_verify_and_control(
                &source,
                &make_ref("src", "a.bin"),
                &destination,
                &make_ref("dst", "b.bin"),
                &tx,
                MoveCopyOptions {
                    on_conflict,
                    ..Default::default()
                },
            )
            .await;
            assert!(matches!(result, Err(BackendError::Unsupported { .. })));
            assert_eq!(destination.get("b.bin"), before);
            assert_eq!(*destination.stream_writes.lock().unwrap(), 0);
            assert!(source.read_ranges.lock().unwrap().is_empty());
            assert!(source.get("a.bin").is_some());
        }
    }
}

#[tokio::test]
async fn relay_move_trashes_only_a_matching_revision_captured_before_the_copy() {
    let old = r#""old""#;
    let new = r#""new""#;
    let payload = b"same bytes even after a revision change";
    for live in [old, new] {
        let mut source = MockBackend::new("src", false);
        source.conditional_trash_etag = Some(Mutex::new(Some(old.into())));
        source.put("a.bin", payload);
        let mut destination = MockBackend::new("dst", false);
        let gate = Arc::new(VerificationReadGate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            cancel_on_finish: None,
        });
        destination.verification_read_gate = Some(gate.clone());
        let src = make_ref("src", "a.bin");
        let dst = make_ref("dst", "b.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(
                move_via_copy_with_verify_and_control(
                    &source,
                    &src,
                    &destination,
                    &dst,
                    &tx,
                    MoveCopyOptions::default(),
                ),
                async {
                    gate.started.notified().await;
                    assert_eq!(
                        destination.get("b.bin").as_deref(),
                        Some(payload.as_slice())
                    );
                    *source
                        .conditional_trash_etag
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap() = Some(live.into());
                    gate.release.notify_one();
                },
            );
            result
        })
        .await
        .unwrap();
        if live == old {
            assert_eq!(result.unwrap().source_etag.as_deref(), Some(old));
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
        }
        assert!(source.deleted_paths().is_empty());
        assert_eq!(source.get("a.bin").is_none(), old == live);
        assert_eq!(
            destination.get("b.bin").as_deref(),
            Some(payload.as_slice())
        );
    }
}

#[tokio::test]
async fn untagged_source_update_after_verification_is_not_deleted() {
    let mut source = MockBackend::new("src", false);
    source.can_etag = false;
    source.put("a.bin", b"copied bytes");
    let destination = MockBackend::new("dst", false);
    let src = make_ref("src", "a.bin");
    let dst = make_ref("dst", "b.bin");
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));

    client_relay_copy(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("copy succeeds");
    assert!(verify_copy(&source, &src, &destination, &dst, true, false)
        .await
        .unwrap()
        .is_ok());
    source.put("a.bin", b"concurrent update");

    let result = delete_source_after_verify(&source, &src, None).await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));
    assert!(source.deleted_paths().is_empty());
    assert_eq!(
        source.get("a.bin").as_deref(),
        Some(b"concurrent update".as_slice())
    );
    assert_eq!(
        destination.get("b.bin").as_deref(),
        Some(b"copied bytes".as_slice())
    );
}

#[tokio::test]
async fn delete_after_verify_rejects_unconditional_removal_for_etag_backend() {
    let mut source = MockBackend::new("s3", false);
    source.can_etag = true;
    source.put("a.bin", b"keep source bytes");
    let src = make_ref("s3", "a.bin");

    let result = delete_source_after_verify(&source, &src, Some("\"etag-17\"")).await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));
    assert!(source.deleted_paths().is_empty());
    assert_eq!(
        source.get("a.bin").as_deref(),
        Some(b"keep source bytes".as_slice())
    );
}

#[tokio::test]
async fn move_via_relay_with_verify_does_not_delete_on_mismatch() {
    let src_backend = MockBackend::new("src", false);
    let dst_backend = MockBackend::new("dst", true);

    let src = make_ref("src", "a.bin");
    let dst = make_ref("dst", "b.bin");
    src_backend.put("a.bin", b"source-bytes");

    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let result = execute_copy_delete_move(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(result.is_err());
    assert!(src_backend.deleted_paths().is_empty());
}
