use super::*;
use iris_core_domain::types::{
    capability::CapabilitySet,
    list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
    operation::{OperationKind, OperationTicket, TicketId},
    read_handle::ReadHandle,
    session::BackendSession,
};

mod admission;
mod backend_contracts;
mod directory_safety;
#[cfg(unix)]
mod symlinks;

// Seed receipts using the former copy/Trash path without bypassing admission in
// production. Retry tests feed the resulting receipts through normal dispatch.
pub(crate) async fn seed_legacy_drive_move(
    runtime: &AppRuntime,
    item: PendingFileItem,
) -> (
    Result<TransferItemOutcome, TransferFailure>,
    Vec<crate::undo::UndoItem>,
) {
    let source = runtime.resolve_backend(Path::new(&item.source.display_path));
    let destination = Path::new(&item.destination_path);
    let target = runtime.resolve_backend(destination);
    let evidence = DestinationWriteEvidence::default();
    let overwrites = Mutex::default();
    let (progress_tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    let context = TransferExecutionContext {
        replay_source: None,
        job_id: &JobId(0),
        task_index: 0,
        record_chunk_state: false,
        is_move: true,
        retained_move: false,
        drive_target: None,
        drive_move_retry: None,
        overwrites: &overwrites,
        created_drive_objects: None,
        drive_move_sources: None,
        drive_copy_source: None,
        progress_tx: &progress_tx,
        control: &TransferControl::default(),
        evidence: &evidence,
        guidance: &runtime.backend_error_guidance(),
    };
    let result = runtime
        .transfer_drive_copy_delete(
            &context,
            &item.source,
            destination,
            (&source, &target),
            ConflictResolution::Fail,
        )
        .await
        .map_err(|error| evidence.failure(error));
    (
        result,
        overwrites.into_inner().expect("Drive move receipts"),
    )
}

static CANCEL_ON_WRITE: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();

/// Marks a job whose next completed destination write must be reported as canceled. The
/// write itself is performed by the real transfer; only the observed cancellation is
/// injected, so completion and journal handling are exercised unchanged.
pub(crate) fn cancel_after_destination_write(
    job_id: &JobId,
    result: Result<TransferResult, String>,
) -> Result<TransferResult, String> {
    let cancel = CANCEL_ON_WRITE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&job_id.0);
    if cancel && result.is_ok() {
        Err("transfer canceled".to_string())
    } else {
        result
    }
}

pub(crate) fn install_cancel_after_destination_write(job_id: &JobId) {
    CANCEL_ON_WRITE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(job_id.0);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AdmissionStage {
    BeforeRegistration,
    Preflight,
    AfterDestinationResolution,
    BeforeDirectoryChild,
    BeforeDriveMoveCleanup,
    BeforeDriveFolderRollbackTrash,
}

pub(crate) struct AdmissionHook {
    stage: AdmissionStage,
    pub(crate) entered: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
}

static ADMISSION_HOOKS: OnceLock<Mutex<HashMap<u64, Arc<AdmissionHook>>>> = OnceLock::new();

impl AdmissionHook {
    fn install(job_id: &JobId, stage: AdmissionStage) -> Arc<Self> {
        let hook = Arc::new(Self {
            stage,
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        ADMISSION_HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(job_id.0, Arc::clone(&hook));
        hook
    }
}

/// Pauses a transfer after destination resolution and write-evidence recording, before
/// anything is installed. The caller waits for `entered`, cancels, then notifies `release`.
pub(crate) fn install_post_resolution_pause(job_id: &JobId) -> Arc<AdmissionHook> {
    AdmissionHook::install(job_id, AdmissionStage::AfterDestinationResolution)
}

pub(crate) fn install_directory_child_pause(job_id: &JobId) -> Arc<AdmissionHook> {
    AdmissionHook::install(job_id, AdmissionStage::BeforeDirectoryChild)
}

pub(crate) fn install_drive_move_cleanup_pause(job_id: &JobId) -> Arc<AdmissionHook> {
    AdmissionHook::install(job_id, AdmissionStage::BeforeDriveMoveCleanup)
}

pub(crate) fn install_drive_folder_rollback_pause(job_id: &JobId) -> Arc<AdmissionHook> {
    AdmissionHook::install(job_id, AdmissionStage::BeforeDriveFolderRollbackTrash)
}

pub(crate) fn remove_pause_hook(job_id: &JobId) {
    ADMISSION_HOOKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&job_id.0);
}

pub(super) async fn pause_admission(job_id: &JobId, stage: AdmissionStage) {
    let hook = {
        let mut hooks = ADMISSION_HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap();
        if hooks.get(&job_id.0).is_some_and(|hook| hook.stage == stage) {
            hooks.remove(&job_id.0)
        } else {
            None
        }
    };
    if let Some(hook) = hook {
        hook.entered.notify_one();
        hook.release.notified().await;
    }
}

fn has_active_transfer(job_id: &JobId) -> bool {
    app_runtime()
        .active_transfers
        .lock()
        .unwrap()
        .contains_key(&job_id.0)
}

async fn assert_canceled_admission(stage: AdmissionStage, first_job_id: u64) {
    let runtime = app_runtime();
    for is_move in [false, true] {
        for existing_destination in [false, true] {
            let job_id =
                JobId(first_job_id + u64::from(is_move) * 2 + u64::from(existing_destination));
            runtime
                .job_manager
                .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("source");
            let destination = temp.path().join("destination");
            std::fs::write(&source, b"source content").unwrap();
            if existing_destination {
                std::fs::write(&destination, b"destination unchanged").unwrap();
            }
            // The later-item case already has an admitted item sharing the control.
            let admitted = (stage == AdmissionStage::Preflight)
                .then(|| runtime.admit_transfer(&job_id).unwrap());
            let hook = AdmissionHook::install(&job_id, stage);
            let pending = tokio::spawn(Arc::clone(runtime).apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem::new(local_ref(&source), destination.to_str().unwrap().to_owned()),
                is_move,
                ConflictResolution::Overwrite,
                0,
            ));
            tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
                .await
                .unwrap();
            assert_eq!(has_active_transfer(&job_id), admitted.is_some());
            runtime.cancel_job(&job_id);
            if let Some(admitted) = &admitted {
                assert!(admitted.control().cancel_token().is_cancelled());
            }
            hook.release.notify_one();
            let error = tokio::time::timeout(StdDuration::from_secs(10), pending)
                .await
                .unwrap()
                .unwrap()
                .expect_err("canceled admission must not transfer");
            assert_eq!(
                error,
                TransferFailure::Canceled(TransferWriteOutcome::NoWrite)
            );
            assert_eq!(
                runtime.job_manager.get_state(&job_id),
                Some(JobState::Canceled)
            );
            // A canceled admission remains visible to cleanup until its last
            // in-flight request returns. No new transfer may join it.
            assert_eq!(has_active_transfer(&job_id), admitted.is_some());
            drop(admitted);
            assert!(!has_active_transfer(&job_id));
            assert_eq!(
                runtime.admit_transfer(&job_id).err().unwrap(),
                "transfer canceled"
            );
            // An absent destination stays absent, and an overwrite target stays byte-exact:
            // neither a destination write nor a move's source deletion occurred.
            assert_eq!(std::fs::read(&source).unwrap(), b"source content");
            if existing_destination {
                assert_eq!(
                    std::fs::read(&destination).unwrap(),
                    b"destination unchanged"
                );
            } else {
                assert!(!destination.exists());
            }
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                1 + usize::from(existing_destination)
            );
        }
    }
}

fn local_ref(path: &Path) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId("local".to_string()),
            stable_id: StableId(path.to_string_lossy().into_owned()),
        },
        parent_stable_id: None,
        display_path: path.to_string_lossy().into_owned(),
    }
}

const READ_ONLY_BYTES: &[u8] = b"\x00\xff\x80\x01";

#[derive(Default)]
struct SyntheticCopyState {
    part_started: tokio::sync::Notify,
    release_part: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    part_requests: std::sync::atomic::AtomicUsize,
    later_parts: std::sync::atomic::AtomicUsize,
    completions: std::sync::atomic::AtomicUsize,
    aborts: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct SyntheticListState {
    page_calls: std::sync::atomic::AtomicUsize,
    second_page_started: tokio::sync::Notify,
    release_second_page: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[derive(Default)]
struct SyntheticSource {
    deleted: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    stat_calls: Arc<std::sync::atomic::AtomicUsize>,
    read_calls: Arc<std::sync::atomic::AtomicUsize>,
    unknown_metadata: bool,
    sftp_unknown_directory_link: bool,
    sftp_copy_tree: bool,
    can_permanently_delete: bool,
    can_pin_move_source: bool,
    can_server_side_copy: bool,
    copy_state: Option<Arc<SyntheticCopyState>>,
    delayed_listing: Option<Arc<SyntheticListState>>,
    has_version: std::sync::atomic::AtomicBool,
    pinned_reads: std::sync::atomic::AtomicUsize,
}

impl SyntheticSource {
    fn with_permanent_delete() -> Self {
        Self {
            can_permanently_delete: true,
            ..Self::default()
        }
    }

    fn listed_entry(
        dir: &ObjectRef,
        stable_id: &str,
        display_path: &str,
        name: &str,
        is_dir: bool,
    ) -> ListedEntry {
        ListedEntry::NameOnly(EntryNameOnly {
            object_ref: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: dir.key.backend_id.clone(),
                    stable_id: StableId(stable_id.into()),
                },
                parent_stable_id: Some(dir.key.stable_id.clone()),
                display_path: display_path.into(),
            },
            name: name.into(),
            is_dir,
            is_type_known: true,
            is_symlink: false,
            is_inaccessible: false,
        })
    }
}

#[async_trait::async_trait]
impl BackendAdapter for SyntheticSource {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        unreachable!("synthetic backend is registered directly")
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        if let Some(state) = &self.delayed_listing {
            let page_call = state
                .page_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match page_call {
                0 => {
                    return Ok(ListPage {
                        entries: Vec::new(),
                        next_cursor: Some(ListCursor("page-two".into())),
                    });
                }
                1 => {
                    assert_eq!(
                        cursor.as_ref().map(|cursor| cursor.0.as_str()),
                        Some("page-two")
                    );
                    state.second_page_started.notify_one();
                    let release = state
                        .release_second_page
                        .lock()
                        .unwrap()
                        .take()
                        .expect("one delayed listing page");
                    let _ = release.await;
                    return Ok(ListPage {
                        entries: Vec::new(),
                        next_cursor: Some(ListCursor("page-three".into())),
                    });
                }
                _ => {
                    return Ok(ListPage {
                        entries: Vec::new(),
                        next_cursor: None,
                    });
                }
            }
        }
        if self.sftp_unknown_directory_link {
            match dir.key.stable_id.0.as_str() {
                "sftp-root" => {
                    let mut listed = Self::listed_entry(
                        dir,
                        "sftp-root/link-to-root",
                        "sftp-root/link-to-root",
                        "link-to-root",
                        true,
                    );
                    let ListedEntry::NameOnly(entry) = &mut listed else {
                        unreachable!()
                    };
                    entry.is_type_known = false;
                    return Ok(ListPage {
                        entries: vec![listed],
                        next_cursor: None,
                    });
                }
                "sftp-root/link-to-root" => {
                    return Err(BackendError::Internal(Box::new(std::io::Error::other(
                        "synthetic directory link was traversed",
                    ))));
                }
                _ => {}
            }
        }
        if self.sftp_copy_tree {
            let child_path = |name: &str| {
                Path::new(&dir.display_path)
                    .join(name)
                    .to_string_lossy()
                    .into_owned()
            };
            let entries = match dir.key.stable_id.0.as_str() {
                "sftp-root" => vec![
                    Self::listed_entry(dir, "file", &child_path("source.bin"), "source.bin", false),
                    Self::listed_entry(
                        dir,
                        "folder:source",
                        &child_path("source-folder"),
                        "source-folder",
                        true,
                    ),
                ],
                "folder:source" => vec![Self::listed_entry(
                    dir,
                    "nested-file",
                    &child_path("nested.bin"),
                    "nested.bin",
                    false,
                )],
                _ => Vec::new(),
            };
            return Ok(ListPage {
                entries,
                next_cursor: None,
            });
        }
        let deleted = self.deleted.lock().unwrap();
        let entries = match dir.key.stable_id.0.as_str() {
            "smb-root" if !deleted.contains("photos") => {
                vec![Self::listed_entry(dir, "photos", "photos", "photos", true)]
            }
            "photos" if !deleted.contains("photos") && !deleted.contains("photos/nested.bin") => {
                vec![Self::listed_entry(
                    dir,
                    "photos/nested.bin",
                    "photos/nested.bin",
                    "nested.bin",
                    false,
                )]
            }
            _ => Vec::new(),
        };
        Ok(ListPage {
            entries,
            next_cursor: None,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.stat_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn read(
        &self,
        source: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        assert!(range.is_none(), "the binary fixture fits a single read");
        self.read_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.can_pin_move_source {
            assert!(source
                .context
                .as_ref()
                .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
            self.pinned_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ReadHandle {
            stream: Box::pin(READ_ONLY_BYTES),
            content_length: Some(READ_ONLY_BYTES.len() as u64),
            content_range: None,
        })
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        assert!(self.can_pin_move_source);
        if !self.has_version.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(BackendError::Unsupported {
                operation: "missing test version",
            });
        }
        Ok(ObjectRef {
            context: Some(iris_core_domain::types::object::ObjectContext::new(
                PinnedTestRevision,
            )),
            ..source.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        assert!(source
            .context
            .as_ref()
            .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
        assert_eq!(
            self.pinned_reads.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "verify the pinned bytes before deletion"
        );
        self.deleted
            .lock()
            .unwrap()
            .insert(source.key.stable_id.0.clone());
        Ok(())
    }

    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        assert!(source
            .context
            .as_ref()
            .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
        Ok(())
    }

    async fn write_object(
        &self,
        _: &ObjectRef,
        _: Vec<u8>,
        _: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("fixture is only used as a source")
    }

    async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
        unreachable!("fixture is only used as a source")
    }

    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("server-side copy must receive the job control")
    }

    async fn copy_with_control(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
        control: Option<&dyn iris_core_domain::backend_adapter::CopyControl>,
    ) -> Result<OperationTicket, BackendError> {
        let state = self
            .copy_state
            .as_ref()
            .expect("synthetic controlled copy state");
        let control = control.expect("job copy control");
        control.check_cancelled()?;
        state
            .part_requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.part_started.notify_one();
        let release = state
            .release_part
            .lock()
            .unwrap()
            .take()
            .expect("single delayed synthetic part");
        let _ = release.await;
        if let Err(error) = control.check_cancelled() {
            state
                .aborts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(error);
        }
        state
            .later_parts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        control.check_cancelled()?;
        state
            .completions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(OperationTicket {
            id: TicketId(1),
            kind: OperationKind::Copy,
        })
    }

    async fn move_object(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("fixture does not support rename")
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        _: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        let stable_id = &object.key.stable_id.0;
        if matches!(stable_id.as_str(), "photos" | "photos/nested.bin") {
            self.deleted.lock().unwrap().insert(stable_id.clone());
            return Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Delete,
            });
        }
        Err(BackendError::Unsupported {
            operation: "delete",
        })
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let stable_id = object.key.stable_id.0.as_str();
        let is_dir = matches!(stable_id, "smb-root" | "photos" | "sftp-root")
            || (self.sftp_unknown_directory_link && stable_id == "sftp-root/link-to-root")
            || self.unknown_metadata
            || stable_id.starts_with("folder:");
        Ok(MetadataResult {
            level,
            is_dir,
            is_type_known: !self.unknown_metadata,
            size: (!is_dir).then_some(READ_ONLY_BYTES.len() as u64),
            mtime: None,
            ctime: None,
            content_type: None,
            etag: None,
        })
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        Ok(object.key.stable_id.clone())
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_permanently_delete: self.can_permanently_delete,
            can_pin_move_source: self.can_pin_move_source,
            can_server_side_copy: self.can_server_side_copy,
            ..CapabilitySet::default()
        }
    }
}

struct PinnedTestRevision;

async fn assert_rejected_without_writes(source: &Path, destination: &Path) {
    // Neither conflict resolution nor moving may bypass the containment invariant.
    for is_move in [false, true] {
        for resolution in [
            ConflictResolution::Overwrite,
            ConflictResolution::Rename,
            ConflictResolution::Skip,
        ] {
            let error = Arc::clone(app_runtime())
                .apply_pending_item(
                    JobId(9_000_002),
                    0,
                    PendingFileItem::new(
                        local_ref(source),
                        destination.to_string_lossy().into_owned(),
                    ),
                    is_move,
                    resolution,
                    0,
                )
                .await
                .expect_err("recursive directory transfer must be rejected");
            assert!(
                error
                    .message()
                    .contains("into itself or one of its descendants"),
                "{error}"
            );
            assert_eq!(std::fs::read_dir(source).unwrap().count(), 0);
        }
    }
}
