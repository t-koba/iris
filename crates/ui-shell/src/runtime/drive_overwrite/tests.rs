use super::*;
use crate::undo::{UndoJournal, UndoOpKind, UndoableOp};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::NetworkErrorDetail;
use iris_core_domain::types::list::{ListCursor, ListPage};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::session::BackendSession;
use std::io::Cursor;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::Notify;

const BEFORE: &[u8] = b"\0old";
const AFTER: &[u8] = b"\xffnew!";
const CHANGED: &[u8] = b"\x80edit";
const TRANSFER: Transfer = (JobId(1), 0);

struct File {
    object: ObjectRef,
    bytes: Vec<u8>,
}

#[derive(Default)]
enum WriteFault {
    #[default]
    None,
    BeforeCommit,
    AfterCommit,
    AfterCommitUnreadable,
    BeforeCommitUnreadable,
    AfterCommitReadBlocks,
}

#[derive(Clone, Copy)]
enum ReadFault {
    WrongLengthHeader,
    Truncated,
}

struct DriveState {
    source: File,
    target: File,
    writes: usize,
    write_fault: WriteFault,
    target_read_fault: Option<ReadFault>,
    target_read_blocks: bool,
    target_read_notify: Arc<Notify>,
    source_content_type: String,
    source_metadata_size: Option<u64>,
    source_read_length: Option<u64>,
    source_read_blocks: bool,
    source_read_notify: Arc<Notify>,
}

impl DriveState {
    fn file(&self, object: &ObjectRef) -> &File {
        assert_eq!(object.key.backend_id, self.target.object.key.backend_id);
        match object.display_path.as_str() {
            "source.bin" => &self.source,
            "target.bin" => &self.target,
            other => panic!("unexpected object {other}"),
        }
    }
}

struct PendingRead {
    notify: Arc<Notify>,
    notified: bool,
}

impl AsyncRead for PendingRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.notified {
            self.notified = true;
            self.notify.notify_one();
        }
        Poll::Pending
    }
}

struct MemoryDrive(Mutex<DriveState>);

#[async_trait::async_trait]
impl BackendAdapter for MemoryDrive {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        unreachable!("synthetic Drive is registered directly")
    }

    async fn list_names(
        &self,
        _: &ObjectRef,
        _: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        unreachable!("exact overwrite does not list names")
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let drive = lock(&self.0);
        let size = if object.display_path == drive.source.object.display_path {
            drive.source_metadata_size
        } else {
            Some(drive.file(object).bytes.len() as u64)
        };
        let content_type = if object.display_path == drive.source.object.display_path {
            drive.source_content_type.clone()
        } else {
            "application/octet-stream".into()
        };
        Ok(MetadataResult {
            level,
            is_dir: false,
            size,
            mtime: None,
            ctime: None,
            content_type: Some(content_type),
            etag: None,
        })
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        assert!(range.is_none());
        let drive = lock(&self.0);
        if object.display_path == drive.source.object.display_path && drive.source_read_blocks {
            return Ok(ReadHandle {
                stream: Box::pin(PendingRead {
                    notify: drive.source_read_notify.clone(),
                    notified: false,
                }),
                content_length: None,
                content_range: None,
            });
        }
        if object.display_path == drive.target.object.display_path && drive.target_read_blocks {
            return Ok(ReadHandle {
                stream: Box::pin(PendingRead {
                    notify: drive.target_read_notify.clone(),
                    notified: false,
                }),
                content_length: Some(drive.target.bytes.len() as u64),
                content_range: None,
            });
        }
        let mut bytes = drive.file(object).bytes.clone();
        let mut length = if object.display_path == drive.source.object.display_path {
            drive.source_read_length
        } else {
            Some(bytes.len() as u64)
        };
        if object.display_path == drive.target.object.display_path {
            match drive.target_read_fault {
                Some(ReadFault::WrongLengthHeader) => length = length.map(|length| length + 1),
                Some(ReadFault::Truncated) => {
                    bytes.pop();
                }
                None => {}
            }
        }
        Ok(ReadHandle {
            stream: Box::pin(Cursor::new(bytes)),
            content_length: length,
            content_range: None,
        })
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        Ok(lock(&self.0).file(object).object.key.stable_id.clone())
    }

    async fn write_from_reader(
        &self,
        target: &ObjectRef,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        length: Option<u64>,
        policy: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| BackendError::Internal(Box::new(error)))?;
        assert_eq!(length, Some(bytes.len() as u64));
        assert!(matches!(policy, ConflictResolution::Overwrite));

        let mut drive = lock(&self.0);
        drive.writes += 1;
        assert_ref(target, &drive.target.object);
        let fault = std::mem::take(&mut drive.write_fault);
        if !matches!(
            fault,
            WriteFault::BeforeCommit | WriteFault::BeforeCommitUnreadable
        ) {
            drive.target.bytes = bytes;
        }
        match fault {
            WriteFault::AfterCommitUnreadable | WriteFault::BeforeCommitUnreadable => {
                drive.target_read_fault = Some(ReadFault::Truncated);
            }
            WriteFault::AfterCommitReadBlocks => drive.target_read_blocks = true,
            _ => {}
        }
        if !matches!(fault, WriteFault::None) {
            return Err(BackendError::Network(NetworkErrorDetail {
                message: "synthetic write timeout".into(),
                is_timeout: true,
            }));
        }
        Ok(WriteOutcome {
            ticket: OperationTicket {
                id: TicketId(drive.writes as u64),
                kind: OperationKind::Copy,
            },
            stable_id: Some(drive.target.object.key.stable_id.clone()),
        })
    }

    async fn write_object(
        &self,
        _: &ObjectRef,
        _: Vec<u8>,
        _: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite streams its snapshots")
    }

    async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
        unreachable!("exact overwrite does not create directories")
    }

    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite does not use server-side copy")
    }

    async fn move_object(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite does not move objects")
    }

    async fn delete(&self, _: &ObjectRef, _: DeleteMode) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite does not delete objects")
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::default()
    }
}

fn assert_ref(actual: &ObjectRef, expected: &ObjectRef) {
    assert_eq!(actual.key, expected.key);
    assert_eq!(actual.parent_stable_id, expected.parent_stable_id);
    assert_eq!(actual.display_path, expected.display_path);
    assert_eq!(actual.local_path_is_lossy, expected.local_path_is_lossy);
}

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

    fn assert_target(&self, expected: &ObjectRef, bytes: &[u8], writes: usize) {
        let drive = lock(&self.drive.0);
        assert_ref(&drive.target.object, expected);
        assert_eq!(drive.target.bytes, bytes);
        assert_eq!(drive.writes, writes);
    }

    fn recovery(&self) -> Option<Recovery> {
        self.runtime
            .drive_overwrites
            .reserve(&self.target)
            .unwrap()
            .saved()
    }
}

#[tokio::test]
async fn exact_overwrite_undo_and_redo_keep_the_target_identity() {
    let f = Fixture::new();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    assert_ref(&item.drive_overwrite.as_ref().unwrap().0.target, &f.target);
    f.assert_target(&f.target, AFTER, 1);

    // Redo must use the captured bytes, not the live source.
    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
    f.replay(&item, false).await.unwrap();
    f.assert_target(&f.target, AFTER, 3);
}

#[tokio::test]
async fn cancel_interrupts_a_blocked_snapshot_capture_before_any_write() {
    let fixture = Fixture::new();
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_content_type = "application/vnd.google-apps.document".into();
        drive.source_metadata_size = None;
        drive.source_read_length = None;
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_control = control.clone();
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    source_read_notify.notified().await;
    control.cancel();
    assert_eq!(task.await.unwrap().unwrap_err(), "transfer canceled");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
}

#[tokio::test]
async fn drive_move_overwrite_requires_source_bytes_to_match_exact_target() {
    let fixture = Fixture::new();
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.bytes = CHANGED.to_vec();
    }
    let destination = fixture.runtime.resolve_backend(&fixture.destination);

    assert!(!fixture
        .runtime
        .drive_move_target_matches_source(
            &fixture.source,
            &destination,
            &fixture.target,
            &TransferControl::default(),
        )
        .await
        .unwrap());
    fixture.assert_target(&fixture.target, CHANGED, 0);
}

#[tokio::test]
async fn unknown_length_workspace_export_source_is_staged_before_overwrite() {
    let f = Fixture::new();
    {
        let mut state = lock(&f.drive.0);
        state.source_content_type = "application/vnd.google-apps.document".into();
        state.source_metadata_size = None;
        state.source_read_length = None;
    }

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn undo_refuses_changed_bytes_before_writing() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("bytes no longer match"), "{error}");
    f.assert_target(&f.target, CHANGED, 1);
}

#[tokio::test]
async fn undo_refuses_a_different_stable_id_even_with_matching_bytes() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    let mut replacement = f.target.clone();
    replacement.key.stable_id = StableId("replacement-id".into());
    lock(&f.drive.0).target.object = replacement.clone();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("file identity changed"), "{error}");
    f.assert_target(&replacement, AFTER, 1);
}

#[tokio::test]
async fn a_committed_write_with_a_lost_acknowledgement_is_applied_once() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::AfterCommit;

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn a_new_transfer_reconciles_an_abandoned_write_and_captures_current_source() {
    for (fault, before) in [
        (WriteFault::BeforeCommitUnreadable, BEFORE),
        (WriteFault::AfterCommitUnreadable, AFTER),
    ] {
        let fixture = Fixture::new();
        lock(&fixture.drive.0).write_fault = fault;
        let first_evidence = DestinationWriteEvidence::default();
        assert!(fixture
            .overwrite_with_evidence(&first_evidence)
            .await
            .is_err());
        assert_eq!(
            first_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture
            .recovery()
            .is_some_and(|recovery| recovery.uncertain));

        {
            let mut drive = lock(&fixture.drive.0);
            drive.source.bytes = CHANGED.to_vec();
            drive.target_read_fault = None;
        }
        let second_evidence = DestinationWriteEvidence::default();
        let (bytes, item) = fixture
            .overwrite_for_transfer((JobId(2), 0), &second_evidence, &TransferControl::default())
            .await
            .unwrap();

        assert_eq!(bytes, CHANGED.len() as u64);
        assert_eq!(
            item.drive_overwrite.as_ref().unwrap().0.before.len(),
            before.len() as u64
        );
        assert_eq!(
            second_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture.recovery().is_none());
        fixture.assert_target(&fixture.target, CHANGED, 2);
    }
}

#[tokio::test]
async fn a_new_transfer_keeps_uncertain_recovery_when_target_matches_neither_snapshot() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.bytes = CHANGED.to_vec();
        drive.target_read_fault = None;
        drive.source.bytes = b"new payload".to_vec();
    }
    let evidence = DestinationWriteEvidence::default();
    let error = fixture
        .overwrite_for_transfer((JobId(2), 0), &evidence, &TransferControl::default())
        .await
        .unwrap_err();

    assert!(error.contains("neither retained snapshot"));
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, CHANGED, 1);
}

#[tokio::test]
async fn canceled_new_capture_keeps_the_previous_uncertain_recovery() {
    let fixture = Arc::new(Fixture::new());
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.target_read_fault = None;
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        task_fixture
            .overwrite_for_transfer((JobId(2), 0), &task_evidence, &task_control)
            .await
    });

    source_read_notify.notified().await;
    control.cancel();
    assert!(task
        .await
        .unwrap()
        .unwrap_err()
        .contains("transfer canceled"));
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain && recovery.transfer == Some(TRANSFER)));
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn cancel_during_ambiguous_reconciliation_keeps_recovery_snapshots() {
    let fixture = Arc::new(Fixture::new());
    let target_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.write_fault = WriteFault::AfterCommitReadBlocks;
        drive.target_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        task_fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    target_read_notify.notified().await;
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"));
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn an_unchanged_failed_write_keeps_snapshots_for_retry() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::BeforeCommit;

    let evidence = DestinationWriteEvidence::default();
    let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
    assert!(error.contains("synthetic write timeout"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    f.assert_target(&f.target, BEFORE, 1);
    let paths = {
        let saved = f
            .recovery()
            .expect("failed transfer should retain recovery");
        assert!(!saved.uncertain);
        let change = &saved.overwrite.0;
        [
            change.before.test_path().to_owned(),
            change.after.test_path().to_owned(),
        ]
    };
    assert!(paths.iter().all(|path| path.is_file()));

    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 2);
    assert!(f.recovery().is_none());
    assert!(paths.iter().all(|path| path.is_file()));
    drop(item);
    assert!(paths.iter().all(|path| !path.exists()));
}

#[tokio::test]
async fn malformed_or_truncated_target_capture_leaves_the_target_untouched() {
    let f = Fixture::new();
    for (fault, message) in [
        (
            ReadFault::WrongLengthHeader,
            "full stream matching the file size",
        ),
        (
            ReadFault::Truncated,
            "stream did not match its declared size",
        ),
    ] {
        lock(&f.drive.0).target_read_fault = Some(fault);
        let evidence = DestinationWriteEvidence::default();
        let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
        assert!(error.contains(message), "{error}");
        assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
        f.assert_target(&f.target, BEFORE, 0);
        assert!(f.recovery().is_none());
    }
}

#[tokio::test]
async fn snapshot_files_follow_undo_history_eviction_and_redo_clearing() {
    async fn snapshot_pair(fixture: &Fixture) -> (DriveOverwrite, [PathBuf; 2]) {
        let store = lock(&fixture.runtime.drive_overwrites.store)
            .as_ref()
            .unwrap()
            .clone();
        let before = store.capture(BEFORE).await.unwrap();
        let after = store.capture(AFTER).await.unwrap();
        let paths = [before.test_path().to_owned(), after.test_path().to_owned()];
        let overwrite = DriveOverwrite(Arc::new(Change {
            source: fixture.source.clone(),
            target: fixture.target.clone(),
            before,
            after,
            before_mtime: None,
            after_mtime: None,
        }));
        (overwrite, paths)
    }

    fn operation(
        source: &ObjectRef,
        target: &ObjectRef,
        overwrite: Option<DriveOverwrite>,
    ) -> UndoableOp {
        UndoableOp {
            kind: if overwrite.is_some() {
                UndoOpKind::DriveOverwrite
            } else {
                UndoOpKind::Copy
            },
            items: vec![UndoItem {
                source_path: PathBuf::from(&source.display_path),
                destination_path: PathBuf::from(&target.display_path),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: overwrite,
            }],
            performed_at: SystemTime::UNIX_EPOCH,
        }
    }

    let fixture = Fixture::new();
    let mut journal = UndoJournal::with_limit(1);

    let (overwrite, redo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(redo_paths.iter().all(|path| path.is_file()));
    let redo_op = journal.pop_undo().unwrap();
    journal.push_redo(redo_op);
    assert!(redo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(redo_paths.iter().all(|path| !path.exists()));

    let (overwrite, undo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(undo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(undo_paths.iter().all(|path| !path.exists()));
}
