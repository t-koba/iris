use super::*;
use crate::undo::{UndoJournal, UndoOpKind, UndoableOp};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::NetworkErrorDetail;
use iris_core_domain::types::list::{EntryNameOnly, ListCursor, ListPage, ListedEntry};
use iris_core_domain::types::operation::{
    ExactMove, MoveEndpoint, OperationKind, OperationTicket, TicketId, WriteOutcome,
};
use iris_core_domain::types::options::ExactMoveOptions;
use iris_core_domain::types::session::BackendSession;
use std::collections::HashMap;
use std::io::Cursor;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::Notify;

const BEFORE: &[u8] = b"\0old";
const AFTER: &[u8] = b"\xffnew!";
const CHANGED: &[u8] = b"\x80edit";
const RACED: &[u8] = b"race";
const TRANSFER: Transfer = (JobId(1), 0);
const PROBE_TIMEOUT: StdDuration = StdDuration::from_secs(5);

use fixtures::*;
struct Fixture {
    runtime: Arc<AppRuntime>,
    drive: Arc<MemoryDrive>,
    source: ObjectRef,
    target: ObjectRef,
    destination: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        *lock(&runtime.drive_overwrites.store) = Some(SnapshotStore::new_in(temp.path()).unwrap());
        let backend = BackendId("google-drive:overwrite-test".into());
        let root_id = StableId("root".into());
        let file = |id: &str, name: &str, bytes: &[u8]| File {
            object: ObjectRef {
                key: ObjectKey {
                    backend_id: backend.clone(),
                    stable_id: StableId(id.into()),
                },
                parent_stable_id: Some(root_id.clone()),
                display_path: name.into(),
                context: None,
                local_path_is_lossy: false,
            },
            bytes: bytes.to_vec(),
        };
        let source_file = file("source-id", "source.bin", AFTER);
        let target_file = file("target-id", "target.bin", BEFORE);
        let root = virtual_root_path(&backend);
        let source = ObjectRef {
            display_path: root
                .join(&source_file.object.display_path)
                .to_str()
                .unwrap()
                .into(),
            ..source_file.object.clone()
        };
        let target = target_file.object.clone();
        let destination = root.join(&target.display_path);
        let drive = Arc::new(MemoryDrive(Mutex::new(DriveState {
            source: source_file,
            target: target_file,
            target_etag: r#""target-original""#.into(),
            created_files: Vec::new(),
            created_file_etags: HashMap::new(),
            created_folder: None,
            source_directory: None,
            source_children: Vec::new(),
            late_source_child: None,
            trashed_ids: Vec::new(),
            next_created_id: 0,
            writes: 0,
            write_fault: WriteFault::None,
            target_read_fault: None,
            target_read_blocks: false,
            target_read_notify: Arc::new(Notify::new()),
            source_content_type: "application/octet-stream".into(),
            source_metadata_size: Some(AFTER.len() as u64),
            source_read_length: Some(AFTER.len() as u64),
            source_read_blocks: false,
            source_read_notify: Arc::new(Notify::new()),
            post_eof_identity_probe: None,
            mutate_target_after_source_read: false,
            replace_source_after_target_write: false,
            supports_delete: true,
            can_rename: false,
            can_pin_move_source: false,
            supports_remove_empty_directory: false,
            conditional_trash: Some(ConditionalTrash {
                etag: Some(ORIGINAL_REVISION),
                edit_on_overwrite: false,
                omit_create_etag: false,
            }),
            source_exists: true,
            source_at_original_path: true,
            source_stat_unknown: false,
            delete_fault: false,
            delete_after_commit_error: false,
            delete_after_commit_wait: false,
            delete_after_commit_started: Arc::new(Notify::new()),
            delete_after_commit_continue: Arc::new(Notify::new()),
            remove_empty_directory_calls: 0,
            source_id_seq: 0,
        })));
        runtime.register_remote_backend(
            backend,
            "Synthetic Drive".into(),
            root_id,
            VolumeKind::OtherNetwork,
            drive.clone(),
        );
        Self {
            runtime,
            drive,
            source,
            target,
            destination,
            _temp: temp,
        }
    }

    async fn overwrite(&self) -> Result<(u64, UndoItem), String> {
        self.overwrite_with_evidence(&DestinationWriteEvidence::default())
            .await
    }

    async fn overwrite_with_evidence(
        &self,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        self.overwrite_with_control(evidence, &TransferControl::default())
            .await
    }

    async fn overwrite_with_control(
        &self,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        self.overwrite_for_transfer(TRANSFER, evidence, control)
            .await
    }

    async fn overwrite_for_transfer(
        &self,
        transfer: Transfer,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        let dst = self.runtime.resolve_backend(&self.destination);
        let (progress, _receiver) = watch::channel(ProgressInfo::single_file(0, None, false));
        self.runtime
            .overwrite_drive_file(
                &self.source,
                &self.destination,
                &dst,
                &self.target,
                transfer,
                &progress,
                control,
                evidence,
            )
            .await
    }

    async fn replay(&self, item: &UndoItem, undo: bool) -> Result<(), String> {
        self.runtime.replay_drive_overwrite(item, undo).await
    }

    async fn drive_move(&self) -> Result<(u64, UndoItem), String> {
        self.drive_move_with_evidence(&DestinationWriteEvidence::default())
            .await
    }

    async fn drive_move_with_evidence(
        &self,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        self.drive_move_with_control(evidence, &TransferControl::default())
            .await
    }

    async fn drive_move_with_control(
        &self,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        self.drive_move_for_transfer(TRANSFER, evidence, control)
            .await
    }

    async fn drive_move_for_transfer(
        &self,
        transfer: Transfer,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        let dst = self.runtime.resolve_backend(&self.destination);
        let (progress, _receiver) = watch::channel(ProgressInfo::single_file(0, None, false));
        self.runtime
            .move_drive_file(
                &self.source,
                &self.destination,
                &dst,
                &self.target,
                transfer,
                &progress,
                control,
                evidence,
            )
            .await
    }

    fn ordered_source_directory(&self, children: &[(&str, &[u8])]) -> ObjectRef {
        let root = virtual_root_path(&self.target.key.backend_id);
        let mut directory = self.source.clone();
        directory.key.stable_id = StableId(TEST_SOURCE_DIR.into());
        directory.display_path = "test-source".into();
        let mut drive = lock(&self.drive.0);
        drive.source_directory = Some(directory.clone());
        drive.source_children = children
            .iter()
            .enumerate()
            .map(|(index, (name, bytes))| File {
                object: ObjectRef {
                    key: ObjectKey {
                        stable_id: StableId(format!("test-child-{index}")),
                        ..directory.key.clone()
                    },
                    parent_stable_id: Some(directory.key.stable_id.clone()),
                    display_path: format!("test-source/{name}"),
                    context: None,
                    local_path_is_lossy: false,
                },
                bytes: bytes.to_vec(),
            })
            .collect();
        directory.display_path = root
            .join(&directory.display_path)
            .to_string_lossy()
            .into_owned();
        directory
    }

    // Drive-specific transfer hooks require the concrete production adapter; keep this
    // synthetic source generic when the tests are about Drive-destination rollback.
    fn register_remote_source_backend(&self, mut source: ObjectRef) -> (ObjectRef, BackendId) {
        let backend_id = BackendId(TEST_REMOTE_SOURCE_BACKEND.into());
        let root_id = StableId("root".into());
        let source_path = virtual_root_path(&backend_id)
            .join("test-source")
            .to_string_lossy()
            .into_owned();
        {
            let mut drive = lock(&self.drive.0);
            let directory = drive
                .source_directory
                .as_mut()
                .expect("source directory was prepared");
            directory.key.backend_id = backend_id.clone();
            directory.parent_stable_id = Some(root_id.clone());
            directory.display_path = source_path.clone();
            for child in &mut drive.source_children {
                child.object.key.backend_id = backend_id.clone();
            }
        }
        source.key.backend_id = backend_id.clone();
        source.parent_stable_id = Some(root_id.clone());
        source.display_path = source_path;
        self.runtime.register_remote_backend(
            backend_id.clone(),
            "Synthetic remote source".into(),
            root_id,
            VolumeKind::OtherNetwork,
            self.drive.clone(),
        );
        (source, backend_id)
    }

    fn assert_target(&self, expected: &ObjectRef, bytes: &[u8], writes: usize) {
        let drive = lock(&self.drive.0);
        assert_ref(&drive.target.object, expected);
        assert_eq!(drive.target.bytes, bytes);
        assert_eq!(drive.writes, writes);
    }

    fn assert_source(&self, exists: bool, bytes: &[u8]) {
        let drive = lock(&self.drive.0);
        assert_eq!(drive.source_exists, exists);
        if exists {
            assert_eq!(drive.source.bytes, bytes);
        }
    }

    fn source_id(&self) -> StableId {
        lock(&self.drive.0).source.object.key.stable_id.clone()
    }

    fn block_post_eof_source_identity(&self) -> Arc<Notify> {
        let probe = PostEofIdentityProbe::default();
        let entered = probe.entered.clone();
        lock(&self.drive.0).post_eof_identity_probe = Some(probe);
        entered
    }

    fn recovery(&self) -> Option<Recovery> {
        self.runtime
            .drive_overwrites
            .reserve(&self.target)
            .unwrap()
            .saved()
    }
}

impl Fixture {
    /// Tracks the running job a pending item is applied under.
    fn track_pending_job(&self, job_id: u64) -> JobId {
        let job_id = JobId(job_id);
        self.runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        job_id
    }
}

/// One directory transfer item, as the driver receives it.
fn directory_item(source: ObjectRef, destination: &std::path::Path) -> PendingFileItem {
    PendingFileItem {
        replay_source: None,
        source,
        destination_path: destination.to_string_lossy().into_owned(),
        installed_path: None,
        undoable: false,
    }
}

mod directory_copy;
mod directory_move;
mod drive_move;
mod fixtures;
mod overwrite_snapshot_recovery;
