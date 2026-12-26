use super::*;
use crate::test_support::push_test_job;

#[test]
fn job_persistence_failure_does_not_start_the_pending_transfer() {
    let mut state = AppState::default();
    let job_id = JobId(7_600_001);
    let item = PendingFileItem::new(
        local_entry("/src/file", false).object_ref,
        "/dst/file".into(),
    );
    state.pending_operation = Some(PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        false,
        None,
        1,
    ));
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: "Copy one file".into(),
        state: JobState::Running,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });

    let task = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::PersistenceFailed(job_id)),
    );

    assert_eq!(task.units(), 0);
    assert!(state.pending_operation.is_none());
    assert!(state.jobs.is_empty());
    assert_eq!(
        state.notifications[0].title,
        tr("job-operation-not-started-title")
    );
}

fn item_done() -> Result<crate::messages::PendingItemResult, TransferFailure> {
    Ok(crate::messages::PendingItemResult {
        bytes_completed: 10,
        files_completed: 1,
        applied: true,
        installed_path: None,
        undoable: true,
        exact_move: None,
        install_receipt: None,
        drive_overwrite_undo_recorded: false,
    })
}

fn remote_copy_guard() -> iris_core_domain::types::operation::CopyUndoGuard {
    iris_core_domain::types::operation::CopyUndoGuard {
        object: iris_core_domain::types::object::ObjectKey {
            backend_id: iris_core_domain::types::object::BackendId("s3:test".into()),
            stable_id: iris_core_domain::types::object::StableId("copied.txt".into()),
        },
        revision: "copy-v1".into(),
    }
}

async fn complete_remote_copy(
    state: &mut AppState,
    guard: Option<iris_core_domain::types::operation::CopyUndoGuard>,
) {
    let job_id = running_transfer(state, 1, 1);
    let pending = state.pending_operation.as_mut().expect("pending operation");
    pending.undo_action = Some(PendingUndoAction::RecordTransfer);
    pending.items[0].destination_path = "/__iris_remote__/s3:test/copied.txt".into();
    let _ = process_pending_operation(state);
    let undoable = guard.is_some();
    let task = update(
        state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 5,
                files_completed: 1,
                applied: true,
                installed_path: Some("/__iris_remote__/s3:test/copied.txt".into()),
                undoable,
                exact_move: None,
                install_receipt: guard.map(crate::undo::InstallReceipt::Remote),
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    drain_completion_tasks(task, state).await;
}

#[tokio::test]
async fn guarded_remote_copy_records_revision_for_confirmed_undo() {
    let mut state = AppState::default();
    let guard = remote_copy_guard();
    complete_remote_copy(&mut state, Some(guard.clone())).await;

    let undo = state.undo_journal.peek_undo().expect("guarded copy undo");
    assert_eq!(
        undo.items[0].install_receipt,
        Some(crate::undo::InstallReceipt::Remote(guard))
    );
    let _ = update(&mut state, Message::Undo);
    assert!(matches!(
        state.active_dialog,
        Some(DialogState::RemoteUndoConfirmation { item_count: 1, .. })
    ));
}

#[tokio::test]
async fn copy_redo_records_the_new_revision_guard() {
    let mut state = AppState::default();
    let mut original = UndoItem::installed(
        PathBuf::from("/tmp/source.txt"),
        PathBuf::from("/__iris_remote__/s3:test/copied.txt"),
        None,
    );
    original.install_receipt = Some(crate::undo::InstallReceipt::Remote(remote_copy_guard()));
    let op = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![original],
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    let job_id = running_transfer(&mut state, 1, 1);
    let pending = state.pending_operation.as_mut().expect("pending operation");
    pending.undo_action = Some(PendingUndoAction::RecordOp(op));
    pending.items[0].destination_path = "/__iris_remote__/s3:test/copied.txt".into();
    let _ = process_pending_operation(&mut state);

    let mut next_guard = remote_copy_guard();
    next_guard.revision = "copy-v2".into();
    let task = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 5,
                files_completed: 1,
                applied: true,
                installed_path: Some("/__iris_remote__/s3:test/copied.txt".into()),
                undoable: true,
                exact_move: None,
                install_receipt: Some(crate::undo::InstallReceipt::Remote(next_guard.clone())),
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    drain_completion_tasks(task, &mut state).await;

    let undo = state.undo_journal.peek_undo().expect("redone copy undo");
    assert_eq!(
        undo.items[0].install_receipt,
        Some(crate::undo::InstallReceipt::Remote(next_guard))
    );
}

#[tokio::test]
async fn unguarded_remote_copy_is_not_journaled_and_completion_explains_why() {
    let mut state = AppState::default();
    complete_remote_copy(&mut state, None).await;

    assert!(state.undo_journal.peek_undo().is_none());
    assert_eq!(
        state.notifications.last().unwrap().message,
        tr("file-operation-completed-copy-undo-unavailable-body")
    );
}

#[tokio::test]
async fn drive_overwrite_receipt_does_not_report_copy_undo_unavailable() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    let destination = "/__iris_remote__/drive:test/file.txt";
    let pending = state.pending_operation.as_mut().expect("pending operation");
    pending.undo_action = Some(PendingUndoAction::RecordTransfer);
    pending.items[0].destination_path = destination.into();
    let _ = process_pending_operation(&mut state);

    // Exercise the UI completion contract with a same-destination Drive receipt;
    // the runtime owns the receipt's snapshot details.
    let receipt = UndoItem::installed(PathBuf::from("/src/0"), PathBuf::from(destination), None);
    let task = update(
        &mut state,
        Message::DriveTransferReceiptsCompleted(
            vec![receipt],
            Box::new(Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 5,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some(destination.into()),
                    undoable: false,
                    exact_move: None,
                    install_receipt: None,
                    drive_overwrite_undo_recorded: true,
                }),
            )),
        ),
    );
    drain_completion_tasks(task, &mut state).await;

    assert_eq!(
        state.notifications.last().unwrap().message,
        tr("file-operation-completed-body")
    );
    assert_eq!(
        state
            .undo_journal
            .peek_undo()
            .expect("Drive overwrite Undo")
            .kind,
        UndoOpKind::DriveOverwrite
    );
}

fn assert_completion_ignored_after_resume(
    result: Result<crate::messages::PendingItemResult, TransferFailure>,
) {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 1);
    let runtime = app_runtime();
    runtime.track_running_job_for_test(job_id.clone(), 2);
    let dispatch_generation = runtime.cancel_generation(&job_id);
    let _ = process_pending_operation(&mut state);

    runtime.cancel_job(&job_id);
    state.jobs[0].state = JobState::Canceled;
    let completion = Message::PendingItemCompleted(job_id.clone(), 0, dispatch_generation, result);
    runtime.resume_job(&job_id);
    state.jobs[0].state = JobState::Running;
    assert_ne!(runtime.cancel_generation(&job_id), dispatch_generation);

    let task = update(&mut state, completion);

    assert_eq!(task.units(), 0);
    let job = &state.jobs[0];
    assert_eq!(job.state, JobState::Running);
    assert_eq!(job.progress.files_completed, 0);
    assert_eq!(job.progress.bytes_completed, 0);
    assert_eq!(job.progress.bytes_total, None);
    let pending = state.pending_operation.as_ref().expect("resumed operation");
    assert_eq!(pending.job_id, job_id);
    assert_eq!((pending.in_flight, pending.current_index), (1, 1));
}

/// Drives only the messages of the transfer completion path; unrelated refresh and
/// directory tasks are deliberately left unrun so the test stays deterministic.
async fn drain_completion_tasks(task: Task<Message>, state: &mut AppState) {
    use iced::futures::StreamExt;

    let mut tasks = vec![task];
    while let Some(task) = tasks.pop() {
        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = stream.next().await {
            let iced_runtime::Action::Output(message) = action else {
                continue;
            };
            match message {
                Message::Job(crate::messages::JobMessage::Persisted(_))
                | Message::ConflictCheckCompleted(..)
                | Message::PendingItemCompleted(..)
                | Message::RecordUndoOp { .. } => tasks.push(update(state, message)),
                _ => {}
            }
        }
    }
}

async fn copy_one_item(
    state: &mut AppState,
    source: &std::path::Path,
    destination: &std::path::Path,
    expect_conflict: bool,
) -> JobId {
    let (job_id, completion) = start_one_item_copy(
        state,
        source,
        destination,
        expect_conflict,
        Some(PendingUndoAction::RecordTransfer),
    )
    .await;
    drain_completion_tasks(update(state, completion), state).await;
    job_id
}

#[test]
fn each_finished_transfer_starts_the_next_file() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 5, 2);

    let _ = process_pending_operation(&mut state);
    let pending = state.pending_operation.as_ref().expect("pending");
    assert_eq!((pending.in_flight, pending.current_index), (2, 2));

    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id, 1, 0, item_done()),
    );

    let pending = state.pending_operation.as_ref().expect("pending");
    assert_eq!((pending.in_flight, pending.current_index), (2, 3));
}

#[test]
fn stale_transfer_completion_does_not_cancel_the_resumed_job() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 1);
    let _ = process_pending_operation(&mut state);

    let task = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id.clone(),
            0,
            0,
            Err(crate::runtime::STALE_TRANSFER_DISPATCH.into()),
        ),
    );

    assert_eq!(task.units(), 0);
    assert_eq!(state.jobs[0].state, JobState::Running);
    let pending = state.pending_operation.as_ref().expect("pending");
    assert_eq!(pending.job_id, job_id);
    assert_eq!(pending.in_flight, 1);

    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
        ),
    );

    assert_eq!(state.jobs[0].state, JobState::Canceled);
    assert!(state.pending_operation.is_none());
}

#[test]
fn queued_cancellation_does_not_cancel_the_resumed_job() {
    assert_completion_ignored_after_resume(Err(TransferFailure::Canceled(
        TransferWriteOutcome::NoWrite,
    )));
}

#[test]
fn queued_success_does_not_advance_the_resumed_job() {
    assert_completion_ignored_after_resume(item_done());
}

#[test]
fn first_transfer_failure_keeps_its_launch_locale() {
    use crate::i18n::{initialize, tr};
    use crate::state::NotificationAction;

    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state
        .pending_operation
        .as_mut()
        .unwrap()
        .remember_resolution = None;

    initialize(Some("ja-JP"));
    let launch_title = tr("file-operation-failed-title");
    let stat_error = tr("backend-error-permission");
    // Construct (but never poll) the conflict check and the first transfer it dispatches.
    drop(process_pending_operation(&mut state));
    drop(update(
        &mut state,
        Message::ConflictCheckCompleted(job_id.clone(), 0, Ok(None)),
    ));
    assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 1);
    let dispatch_generation = app_runtime().cancel_generation(&job_id);

    initialize(Some("en-US"));
    assert_ne!(tr("file-operation-failed-title"), launch_title);
    drop(update(
        &mut state,
        Message::PendingItemCompleted(
            job_id.clone(),
            0,
            dispatch_generation,
            Err(TransferFailure::Error(stat_error.clone())),
        ),
    ));
    initialize(None);

    assert_eq!(state.jobs[0].state, JobState::Failed);
    assert_eq!(state.notifications.len(), 1);
    let notice = &state.notifications[0];
    assert_eq!(notice.severity, NotificationSeverity::Error);
    assert_eq!(notice.title, launch_title);
    assert_eq!(notice.message, stat_error);
    assert!(matches!(
        notice.actions.as_slice(),
        [NotificationAction::Retry(retry), NotificationAction::SkipAndContinue(skip), NotificationAction::AbortAll(abort)]
            if retry == &job_id && skip == &job_id && abort == &job_id
    ));
}

#[test]
fn skip_after_a_failure_skips_the_failed_file_not_the_next_one() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 4, 2);
    let _ = process_pending_operation(&mut state);

    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
    );
    // The other file in flight finishes, but nothing new starts while a decision is pending.
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 1, 0, item_done()),
    );
    let pending = state.pending_operation.as_ref().expect("pending");
    assert_eq!(pending.failed, vec![0]);
    assert_eq!((pending.in_flight, pending.current_index), (0, 2));
    assert_eq!(state.notifications.len(), 1);

    let _ = update(&mut state, Message::SkipError(job_id));

    let pending = state.pending_operation.as_ref().expect("pending");
    assert!(pending.failed.is_empty());
    assert!(pending.skipped.contains(&0), "the failed file was skipped");
    // Files 2 and 3 start; none of them was skipped in place of file 0.
    assert_eq!((pending.in_flight, pending.current_index), (2, 4));
    assert!(
        state.notifications.is_empty(),
        "the decision is no longer offered"
    );
}

#[test]
fn retry_after_a_failure_starts_the_failed_file_again_first() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 3, 1);
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("timeout".into())),
    );

    let _ = update(
        &mut state,
        crate::messages::JobMessage::Retry(job_id.clone()).into(),
    );

    let pending = state.pending_operation.as_ref().expect("pending");
    assert!(pending.failed.is_empty() && pending.retry.is_empty());
    assert!(
        pending.skipped.is_empty(),
        "the retried file was not skipped"
    );
    assert_eq!((pending.in_flight, pending.current_index), (1, 1));
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Running)
    );
}

#[test]
fn dismissing_the_conflict_question_stops_the_transfer() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 1);
    if let Some(pending) = &mut state.pending_operation {
        pending.remember_resolution = None;
    }
    let _ = process_pending_operation(&mut state);
    state.active_dialog = Some(DialogState::Conflict {
        source: local_entry("/src/0", false).object_ref,
        destination_path: "/dst/0".to_string(),
        source_size: 1,
        destination_size: 2,
        source_mtime: None,
        destination_mtime: None,
        remember_choice: false,
    });

    let _ = update(&mut state, crate::messages::DialogMessage::Close.into());

    assert!(state.pending_operation.is_none());
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Canceled)
    );
}

#[test]
fn skip_after_a_failed_conflict_check_moves_past_that_file() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 1);
    if let Some(pending) = &mut state.pending_operation {
        pending.remember_resolution = None;
    }
    let _ = process_pending_operation(&mut state);

    let _ = update(
        &mut state,
        Message::ConflictCheckCompleted(job_id.clone(), 0, Err("unreachable".to_string())),
    );
    let _ = update(&mut state, Message::SkipError(job_id.clone()));

    // The next conflict check is for file 1, not file 0 again.
    let pending = state.pending_operation.as_ref().expect("pending");
    assert_eq!(pending.next_index(), Some(1));
    assert_eq!(pending.in_flight, 0);
    assert!(pending.conflict_check_pending);
}

#[test]
fn successful_single_file_messages_record_undo_ops() {
    let mut state = AppState::default();

    let _ = update(
        &mut state,
        Message::RecordUndoOp {
            kind: UndoOpKind::Rename,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/old.txt"),
                destination_path: PathBuf::from("/tmp/new.txt"),
                size: None,
                mtime: None,
                source_size: None,
                source_mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
                install_receipt: None,
            }],
        },
    );
    let rename = state.undo_journal.pop_undo().unwrap();
    assert_eq!(rename.kind, UndoOpKind::Rename);
    assert_eq!(rename.items[0].source_path, PathBuf::from("/tmp/old.txt"));
    assert_eq!(
        rename.items[0].destination_path,
        PathBuf::from("/tmp/new.txt")
    );

    let _ = update(
        &mut state,
        Message::RecordUndoOp {
            kind: UndoOpKind::CreateFolder,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/new-folder"),
                destination_path: PathBuf::from("/tmp/new-folder"),
                size: None,
                mtime: None,
                source_size: None,
                source_mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
                install_receipt: None,
            }],
        },
    );
    let create = state.undo_journal.pop_undo().unwrap();
    assert_eq!(create.kind, UndoOpKind::CreateFolder);
    assert_eq!(
        create.items[0].source_path,
        PathBuf::from("/tmp/new-folder")
    );

    let _ = update(
        &mut state,
        Message::RecordUndoOp {
            kind: UndoOpKind::TrashDelete,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/deleted.txt"),
                destination_path: PathBuf::from("/tmp/deleted.txt"),
                size: None,
                mtime: None,
                source_size: None,
                source_mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
                install_receipt: None,
            }],
        },
    );
    let delete = state.undo_journal.pop_undo().unwrap();
    assert_eq!(delete.kind, UndoOpKind::TrashDelete);
    assert_eq!(
        delete.items[0].source_path,
        PathBuf::from("/tmp/deleted.txt")
    );
}

#[test]
fn failed_single_file_messages_do_not_record_undo_ops() {
    let mut state = AppState::default();

    let _ = update(
        &mut state,
        Message::RenameCompleted {
            original_path: PathBuf::from("/tmp/old.txt"),
            renamed_path: PathBuf::from("/tmp/new.txt"),
            failure_title: tr("notification-rename-failed-title"),
            result: Err("failed".to_string()),
        },
    );

    assert!(!state.undo_journal.can_undo());
}

#[tokio::test]
async fn exact_drive_completions_journal_verified_paths_and_parents() {
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::operation::{ExactMove, MoveEndpoint};

    for is_move in [false, true] {
        let mut state = AppState::default();
        let endpoint = |parent: &str, path: &str, name: &str| MoveEndpoint {
            object: ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId("google-drive:journal-test".into()),
                    stable_id: StableId("selected-id".into()),
                },
                parent_stable_id: Some(StableId(parent.into())),
                display_path: path.into(),
                context: None,
                local_path_is_lossy: false,
            },
            name: name.into(),
        };
        let receipt = Box::new(ExactMove {
            before: endpoint("parent", "/before/Old%2FName.svg", "Old/Name"),
            after: endpoint(
                if is_move { "other" } else { "parent" },
                "/after/New%25Name.svg",
                "New%Name",
            ),
        });
        let completion = if is_move {
            let job_id = JobId(802_443);
            let mut pending = PendingFileOperation::new(
                job_id.clone(),
                vec![PendingFileItem::new(
                    receipt.before.object.clone(),
                    "/requested".into(),
                )],
                true,
                Some(PendingUndoAction::RecordTransfer),
                1,
            );
            pending.current_index = 1;
            pending.in_flight = 1;
            pending.persisted = true;
            state.pending_operation = Some(pending);
            let generation = app_runtime().cancel_generation(&job_id);
            Message::PendingItemCompleted(
                job_id,
                0,
                generation,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 0,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some(receipt.after.object.display_path.clone()),
                    undoable: true,
                    exact_move: Some(receipt.clone()),
                    install_receipt: None,
                    drive_overwrite_undo_recorded: false,
                }),
            )
        } else {
            Message::RenameCompleted {
                original_path: PathBuf::from("/old"),
                renamed_path: PathBuf::from("/requested"),
                failure_title: String::new(),
                result: Ok(Some(receipt.clone())),
            }
        };
        let task = update(&mut state, completion);
        drain_completion_tasks(task, &mut state).await;
        let op = state.undo_journal.peek_undo().unwrap();
        assert_eq!(
            op.kind,
            if is_move {
                UndoOpKind::DriveMove
            } else {
                UndoOpKind::Rename
            }
        );
        let [item] = op.items.as_slice() else {
            panic!("expected one undo item");
        };
        assert_eq!(item.exact_move.as_ref(), Some(&receipt));
        assert_eq!(
            item.source_path,
            PathBuf::from(&receipt.before.object.display_path)
        );
        assert_eq!(
            item.destination_path,
            PathBuf::from(&receipt.after.object.display_path)
        );
    }
}

/// A batch cannot represent recursive directory transfer outcomes, so a fresh copy
/// of directories must fall back to the per-item path.
#[tokio::test]
async fn fresh_directory_batch_falls_back_to_per_item_transfers() {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_610_000);
    let mut state = AppState::default();
    let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed));
    push_test_job(&mut state, job_id.clone(), JobState::Running, Some(2));

    let temp = tempfile::tempdir().expect("temp directory");
    let source_dir = temp.path().join("album");
    let destination_dir = temp.path().join("out");
    std::fs::create_dir(&source_dir).expect("source directory");
    std::fs::create_dir(&destination_dir).expect("destination directory");
    let source = local_entry(&source_dir.to_string_lossy(), true).object_ref;
    let items = (0..2)
        .map(|index| PendingFileItem {
            replay_source: None,
            source: source.clone(),
            destination_path: destination_dir
                .join(format!("copy-{index}"))
                .to_string_lossy()
                .into_owned(),
            installed_path: None,
            undoable: true,
        })
        .collect();
    // No undo action: this is a fresh copy, not an Undo/Redo replay.
    let mut pending = PendingFileOperation::new(job_id.clone(), items, false, None, 2);
    pending.persisted = true;
    pending.remember_resolution = Some(ConflictResolution::Overwrite);
    state.pending_operation = Some(pending);

    let task = process_pending_operation(&mut state);
    let messages = collect_task_messages(task).await;
    let [Message::RsyncBatchCompleted(batch_job, 2, generation, Ok(result))] = messages.as_slice()
    else {
        panic!("expected one declined batch completion: {messages:?}");
    };
    assert_eq!(batch_job, &job_id);
    assert_eq!(
        *generation,
        app_runtime().cancel_generation(&job_id),
        "the batch captures the dispatch generation"
    );
    assert_eq!(result.files_completed, 0, "no aggregate batch ownership");
    assert_eq!(std::fs::read_dir(&destination_dir).unwrap().count(), 0);

    // The sentinel completion rewinds the batch and starts each directory as its own
    // item, where installation and creation are checked separately.
    let task = update(&mut state, messages.into_iter().next().unwrap());
    let pending = state.pending_operation.as_ref().expect("pending operation");
    assert!(pending.rsync_failed);
    assert_eq!((pending.in_flight, pending.current_index), (2, 2));
    drop(task);
}

/// A batch task dispatched before cancellation must not update the resumed job, just as a
/// single-item transfer with an older cancel generation is ignored.
#[tokio::test]
async fn stale_rsync_batch_completion_does_not_credit_a_resumed_job() {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_620_000);
    let mut state = AppState::default();
    let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed));
    push_test_job(&mut state, job_id.clone(), JobState::Running, Some(2));

    let temp = tempfile::tempdir().expect("temp directory");
    let source_dir = temp.path().join("src");
    let destination_dir = temp.path().join("dst");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::create_dir_all(&destination_dir).unwrap();
    let items = ["first.txt", "second.txt"]
        .into_iter()
        .map(|name| {
            let source = source_dir.join(name);
            std::fs::write(&source, name.as_bytes()).unwrap();
            PendingFileItem::new(
                local_entry(source.to_str().unwrap(), false).object_ref,
                destination_dir.join(name).to_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut pending = PendingFileOperation::new(job_id.clone(), items, false, None, 2);
    pending.persisted = true;
    pending.remember_resolution = Some(ConflictResolution::Overwrite);
    state.pending_operation = Some(pending);

    let runtime = app_runtime();
    runtime.track_running_job_for_test(job_id.clone(), 2);
    let dispatch_generation = runtime.cancel_generation(&job_id);
    let task = process_pending_operation(&mut state);
    let messages = collect_task_messages(task).await;
    let [Message::RsyncBatchCompleted(batch_job, 2, captured_generation, Ok(_))] =
        messages.as_slice()
    else {
        panic!("expected one batch completion: {messages:?}");
    };
    assert_eq!(batch_job, &job_id);
    assert_eq!(*captured_generation, dispatch_generation);
    assert_eq!(state.pending_operation.as_ref().unwrap().current_index, 2);

    runtime.cancel_job(&job_id);
    runtime.resume_job(&job_id);
    assert_ne!(runtime.cancel_generation(&job_id), dispatch_generation);

    let task = update(&mut state, messages.into_iter().next().unwrap());
    assert_eq!(task.units(), 0, "a stale batch completion starts no work");
    assert_eq!(state.jobs[0].progress.files_completed, 0);
    assert_eq!(state.jobs[0].progress.bytes_completed, 0);
    let pending = state.pending_operation.as_ref().expect("pending operation");
    assert_eq!(pending.current_index, 2, "the batch was not rewound");
    assert_eq!(
        pending.in_flight, 1,
        "the resumed dispatch still owns the batch"
    );
}

/// An overwrite batch has no per-destination restore receipts, so it cannot be undone safely.
#[tokio::test]
async fn local_rsync_copy_overwrite_batch_is_not_journaled() {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_600_000);
    let mut state = AppState::default();
    push_test_job(
        &mut state,
        JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed)),
        JobState::Running,
        Some(2),
    );
    let job_id = state.jobs[0].id.clone();

    let temp = tempfile::tempdir().expect("temp directory");
    let source_dir = temp.path().join("src");
    let destination_dir = temp.path().join("dst");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::create_dir_all(&destination_dir).unwrap();
    let sources: Vec<_> = ["first.txt", "second.txt"]
        .into_iter()
        .map(|name| {
            let source = source_dir.join(name);
            std::fs::write(&source, name.as_bytes()).unwrap();
            source
        })
        .collect();
    let destinations: Vec<_> = sources
        .iter()
        .map(|source| destination_dir.join(source.file_name().unwrap()))
        .collect();
    for destination in &destinations {
        std::fs::write(destination, b"previous destination contents").unwrap();
    }
    for (source, destination) in sources.iter().zip(&destinations) {
        std::fs::copy(source, destination).unwrap();
    }

    let items = sources
        .iter()
        .zip(&destinations)
        .map(|(source, destination)| {
            PendingFileItem::new(
                local_entry(source.to_str().unwrap(), false).object_ref,
                destination.to_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        items,
        false,
        Some(PendingUndoAction::RecordTransfer),
        4,
    );
    pending.persisted = true;
    pending.remember_resolution = Some(ConflictResolution::Overwrite);
    // Dispatch of a two-item batch advances past every item and holds its one task.
    pending.current_index = 2;
    pending.in_flight = 1;
    state.pending_operation = Some(pending);

    // The aggregate completion has no per-item path and is not itself undoable; the
    // handler must recover ownership from the batch's pending state.
    let dispatch_generation = app_runtime().cancel_generation(&job_id);
    let task = update(
        &mut state,
        Message::RsyncBatchCompleted(
            job_id,
            2,
            dispatch_generation,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 22,
                files_completed: 2,
                applied: true,
                installed_path: None,
                undoable: false,
                exact_move: None,
                install_receipt: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    drain_completion_tasks(task, &mut state).await;

    assert!(state.pending_operation.is_none(), "the job completed");
    assert!(state.undo_journal.peek_undo().is_none());
    assert_eq!(
        state.notifications.last().unwrap().message,
        tr("file-operation-completed-copy-undo-unavailable-body")
    );
}

#[tokio::test]
async fn skipped_conflict_destination_stays_out_of_undo() {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_200_000);
    let mut state = AppState::default();
    push_test_job(
        &mut state,
        JobId(NEXT_TEST_JOB.fetch_add(2, Ordering::Relaxed)),
        JobState::Completed,
        None,
    );

    let temp = tempfile::tempdir().expect("temp directory");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    let empty_source = src.join("empty.txt");
    let colliding_source = src.join("colliding.txt");
    let empty_destination = dst.join("empty.txt");
    let colliding_destination = dst.join("colliding.txt");
    let sentinel = b"keep this destination";
    std::fs::write(&empty_source, b"").unwrap();
    std::fs::write(&colliding_source, b"replacement").unwrap();
    std::fs::write(&colliding_destination, sentinel).unwrap();

    let items = [
        (&empty_source, &empty_destination),
        (&colliding_source, &colliding_destination),
    ]
    .into_iter()
    .map(|(source, destination)| {
        PendingFileItem::new(
            local_entry(source.to_str().unwrap(), false).object_ref,
            destination.to_str().unwrap().to_owned(),
        )
    })
    .collect();
    let start = start_pending_file_operation_with_undo_action(
        &mut state,
        items,
        false,
        Some(PendingUndoAction::RecordTransfer),
    );
    let job_id = state
        .pending_operation
        .as_ref()
        .expect("pending job")
        .job_id
        .clone();
    // SkipAll is remembered as the same per-item resolution as a single Skip choice.
    if let Some(pending) = &mut state.pending_operation {
        pending.remember_resolution = Some(ConflictResolution::Skip);
    }
    drain_completion_tasks(start, &mut state).await;

    assert!(empty_destination.exists(), "the empty file was copied");
    assert_eq!(std::fs::read(&empty_destination).unwrap(), b"");
    assert_eq!(std::fs::read(&colliding_destination).unwrap(), sentinel);
    assert!(state.pending_operation.is_none(), "the job completed");

    let undo = state.undo_journal.peek_undo().expect("an undo record");
    assert_eq!(undo.kind, UndoOpKind::Copy);
    assert_eq!(undo.items.len(), 1, "only the applied copy is undoable");
    assert_eq!(undo.items[0].source_path, empty_source);
    assert_eq!(undo.items[0].destination_path, empty_destination);
    let runtime = app_runtime();
    assert_eq!(
        runtime.persisted_task_state(&job_id, 0),
        Some(TaskState::Completed)
    );
    assert_eq!(
        runtime.persisted_task_state(&job_id, 1),
        Some(TaskState::Skipped)
    );
}

#[tokio::test]
async fn local_copy_overwrite_is_not_journaled_for_path_deletion() {
    let mut state = AppState::default();
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    let source_contents = b"new copied content";
    let previous_contents = b"content that an Undo would need to restore";
    std::fs::write(&source, source_contents).unwrap();
    std::fs::write(&destination, previous_contents).unwrap();

    let task = start_pending_file_operation_with_undo_action(
        &mut state,
        vec![PendingFileItem::new(
            local_entry(source.to_str().unwrap(), false).object_ref,
            destination.to_string_lossy().into_owned(),
        )],
        false,
        Some(PendingUndoAction::RecordTransfer),
    );
    state
        .pending_operation
        .as_mut()
        .expect("pending operation")
        .remember_resolution = Some(ConflictResolution::Overwrite);
    drain_completion_tasks(task, &mut state).await;

    assert_eq!(std::fs::read(&destination).unwrap(), source_contents);
    assert!(state.pending_operation.is_none());
    assert!(state.undo_journal.peek_undo().is_none());
    assert_eq!(
        state.notifications.last().unwrap().message,
        tr("file-operation-completed-copy-undo-unavailable-body")
    );
}

#[tokio::test]
async fn renamed_conflict_destination_is_journaled_and_undone() {
    let mut state = AppState::default();
    let _ = next_job(&mut state, 6_000_000);
    let temp = tempfile::tempdir().expect("temp directory");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    let source = src.join("report.txt");
    let requested = dst.join("report.txt");
    let renamed = dst.join("report (1).txt");
    let payload = b"original report";
    let sentinel = b"pre-existing report";
    std::fs::write(&source, payload).unwrap();
    std::fs::write(&requested, sentinel).unwrap();

    let start = start_pending_file_operation_with_undo_action(
        &mut state,
        vec![PendingFileItem::new(
            local_entry(source.to_str().unwrap(), false).object_ref,
            requested.to_str().unwrap().to_owned(),
        )],
        true,
        Some(PendingUndoAction::RecordTransfer),
    );
    let mut conflict_check = Task::none();
    for message in collect_task_messages(start).await {
        if matches!(
            message,
            Message::Job(crate::messages::JobMessage::Persisted(_))
        ) {
            conflict_check = update(&mut state, message);
        }
    }
    let mut checked = false;
    for message in collect_task_messages(conflict_check).await {
        if matches!(message, Message::ConflictCheckCompleted(..)) {
            checked = true;
            let _ = update(&mut state, message);
        }
    }
    assert!(
        checked,
        "the occupied destination is checked before transfer"
    );
    assert!(
        state.active_dialog.is_some(),
        "the conflict is offered to the user"
    );

    // The user picks Rename: the runtime installs a numbered sibling, never the occupied path.
    let transfer = file_ops::apply_conflict_resolution(&mut state, ConflictResolution::Rename);
    drain_completion_tasks(transfer, &mut state).await;

    assert!(!source.exists(), "the source was moved");
    assert_eq!(std::fs::read(&requested).unwrap(), sentinel.to_vec());
    assert_eq!(std::fs::read(&renamed).unwrap(), payload.to_vec());
    assert!(state.pending_operation.is_none(), "the move completed");

    let undo = state.undo_journal.peek_undo().expect("an undo record");
    assert_eq!(undo.kind, UndoOpKind::Move);
    assert_eq!(undo.items.len(), 1);
    assert_eq!(undo.items[0].source_path, source);
    assert_eq!(
        undo.items[0].destination_path, renamed,
        "Undo must name the file the transfer actually installed"
    );

    let undo_task = update(&mut state, Message::Undo);
    drain_completion_tasks(undo_task, &mut state).await;

    assert_eq!(std::fs::read(&source).unwrap(), payload.to_vec());
    assert_eq!(std::fs::read(&requested).unwrap(), sentinel.to_vec());
    assert!(!renamed.exists(), "the renamed sibling was moved back");

    // Stop after Redo preflight and persistence. A replacement while Iris is
    // closed must not be moved by the restored job.
    let start = update(&mut state, Message::Redo);
    let job_id = state.pending_operation.as_ref().unwrap().job_id.clone();
    let _ = collect_task_messages(start).await;
    std::fs::rename(&source, src.join("saved")).unwrap();
    std::fs::write(&source, b"replacement").unwrap();
    let mut restarted = AppState::default();
    push_test_job(&mut restarted, job_id.clone(), JobState::Paused, Some(1));
    let resumed = update(
        &mut restarted,
        Message::Job(crate::messages::JobMessage::Resume(job_id.clone())),
    );
    drain_completion_tasks(resumed, &mut restarted).await;
    assert_eq!(
        app_runtime().persisted_task_state(&job_id, 0),
        Some(TaskState::Failed)
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"replacement");
    assert!(!renamed.exists());
}

#[tokio::test]
async fn restarted_transfers_only_undo_fresh_installs() {
    check_restarted_transfer(false).await;
    check_restarted_transfer(true).await;
}

async fn check_restarted_transfer(is_move: bool) {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_400_000);
    let mut state = AppState::default();
    let base = JobId(NEXT_TEST_JOB.fetch_add(2, Ordering::Relaxed));
    push_test_job(&mut state, base, JobState::Running, Some(2));

    let temp = tempfile::tempdir().expect("temp directory");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    let first_source = src.join("first.txt");
    let second_source = src.join("second.txt");
    let requested = dst.join("first.txt");
    let renamed = dst.join("first (1).txt");
    let second_destination = dst.join("second.txt");
    let first_payload = b"first source";
    let second_payload = b"second source";
    let sentinel = b"pre-existing conflict";
    std::fs::write(&first_source, first_payload).unwrap();
    std::fs::write(&second_source, second_payload).unwrap();
    std::fs::write(&requested, sentinel).unwrap();

    let start = start_pending_file_operation_with_undo_action(
        &mut state,
        vec![
            PendingFileItem::new(
                local_entry(first_source.to_str().unwrap(), false).object_ref,
                requested.to_str().unwrap().to_owned(),
            ),
            PendingFileItem::new(
                local_entry(second_source.to_str().unwrap(), false).object_ref,
                second_destination.to_str().unwrap().to_owned(),
            ),
        ],
        is_move,
        Some(PendingUndoAction::RecordTransfer),
    );
    let job_id = state
        .pending_operation
        .as_ref()
        .expect("pending job")
        .job_id
        .clone();
    if let Some(pending) = &mut state.pending_operation {
        pending.max_in_flight = 1;
    }

    let persisted = collect_task_messages(start)
        .await
        .into_iter()
        .find(|message| {
            matches!(
                message,
                Message::Job(crate::messages::JobMessage::Persisted(_))
            )
        })
        .expect("persisted job");
    let conflict_check = update(&mut state, persisted);
    let checked = collect_task_messages(conflict_check)
        .await
        .into_iter()
        .find(|message| matches!(message, Message::ConflictCheckCompleted(..)))
        .expect("first item's conflict check");
    let _ = update(&mut state, checked);
    assert!(state.active_dialog.is_some(), "the conflict is offered");

    // Keep Both/Rename installs a numbered sibling for the first item.
    let transfer = file_ops::apply_conflict_resolution(&mut state, ConflictResolution::Rename);
    assert!(collect_task_messages(transfer)
        .await
        .into_iter()
        .any(|message| matches!(message, Message::PendingItemCompleted(..))));
    // The completion message is deliberately not dispatched: a restart must
    // restore the remaining item from the job store instead of this UI state.
    assert_eq!(state.pending_operation.as_ref().unwrap().current_index, 1);

    let runtime = app_runtime();
    assert_eq!(
        runtime.persisted_task_state(&job_id, 0),
        Some(TaskState::Completed)
    );
    assert_eq!(
        runtime.persisted_task_installed_path(&job_id, 0),
        Some(renamed.to_str().unwrap().to_owned()),
        "the installed sibling is persisted with task completion"
    );
    assert_eq!(std::fs::read(&requested).unwrap(), sentinel);
    assert_eq!(std::fs::read(&renamed).unwrap(), first_payload);

    std::fs::remove_file(&renamed).unwrap();
    std::fs::write(&renamed, b"replacement").unwrap();

    // Fresh UI state: Resume restores the operation through the job store's
    // real reader, and the remaining item finishes there.
    let mut state = AppState::default();
    push_test_job(&mut state, job_id.clone(), JobState::Paused, Some(2));
    let resumed = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::Resume(job_id.clone())),
    );
    {
        let pending = state
            .pending_operation
            .as_ref()
            .expect("restored pending operation");
        assert_eq!(pending.current_index, 1);
        assert_eq!(
            pending.items[0].installed_path.as_deref(),
            Some(renamed.to_str().unwrap())
        );
        assert_eq!(pending.items[1].installed_path, None);
    }
    drain_completion_tasks(resumed, &mut state).await;

    assert!(state.pending_operation.is_none(), "the job completed");
    assert_eq!(std::fs::read(&second_destination).unwrap(), second_payload);
    let undo = state.undo_journal.peek_undo().expect("an undo record");
    if is_move {
        assert_eq!(undo.kind, UndoOpKind::Move);
        assert!(!first_source.exists());
    } else {
        let resumed_job = state.jobs.iter().find(|job| job.id == job_id).unwrap();
        assert_eq!(
            resumed_job.progress.bytes_completed,
            second_payload.len() as u64
        );
        assert_eq!(undo.kind, UndoOpKind::Copy);
    }
    assert!(undo.items[0].install_receipt.is_some());
    assert_eq!(
        undo.items.len(),
        1,
        "a restored path is not proof of ownership"
    );
    assert_eq!(undo.items[0].source_path, second_source);
    assert_eq!(undo.items[0].destination_path, second_destination);
    assert_eq!(std::fs::read(&renamed).unwrap(), b"replacement");
    assert_eq!(
        std::fs::read(&requested).unwrap(),
        sentinel,
        "the pre-existing conflict file stays untouched"
    );
}

/// Directory Copy Undo would remove the whole destination tree, so it must not be
/// offered even when Iris created the root: children may have been added since the copy.
#[tokio::test]
async fn directory_copy_undo_does_not_remove_unrelated_children() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    std::fs::write(source.join("nested/new.txt"), b"new payload").unwrap();

    let created = temp.path().join("created");
    let mut state = AppState::default();
    let _ = next_job(&mut state, 1_000_000);
    copy_one_item(&mut state, &source, &created, false).await;

    assert!(created.join("nested/new.txt").exists());
    assert!(state.undo_journal.peek_undo().is_none());

    let unrelated = created.join("added-after-copy.txt");
    std::fs::write(&unrelated, b"user data").unwrap();
    let undo_task = update(&mut state, Message::Undo);
    assert_eq!(undo_task.units(), 0, "there is no unsafe whole-tree Undo");
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"user data");
    assert!(created.join("nested/new.txt").exists());
}

/// A folder copied into an existing same-name folder merges into a directory Iris did
/// not create, and is likewise excluded from the whole-tree Undo journal.
#[tokio::test]
async fn merged_directory_copy_stays_out_of_undo() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source");
    let merged = temp.path().join("merged");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&merged).unwrap();
    std::fs::write(source.join("new.txt"), b"new payload").unwrap();
    std::fs::write(merged.join("sentinel.txt"), b"keep this file").unwrap();

    let mut state = AppState::default();
    let _ = next_job(&mut state, 2_000_000);
    copy_one_item(&mut state, &source, &merged, true).await;

    assert!(state.pending_operation.is_none(), "the copy completed");
    assert_eq!(
        std::fs::read(merged.join("new.txt")).unwrap(),
        b"new payload"
    );
    assert_eq!(
        std::fs::read(merged.join("sentinel.txt")).unwrap(),
        b"keep this file"
    );
    assert!(state.undo_journal.peek_undo().is_none());
}

/// The ownership decision survives a restart: a completed merge is restored without an
/// installed path, so it is excluded from the replayed Undo journal too.
#[tokio::test]
async fn restarted_merged_directory_copy_stays_out_of_undo() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source");
    let merged = temp.path().join("merged");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&merged).unwrap();
    std::fs::write(source.join("new.txt"), b"new payload").unwrap();
    std::fs::write(merged.join("sentinel.txt"), b"keep this file").unwrap();

    let mut state = AppState::default();
    let _ = next_job(&mut state, 2_000_000);
    let (job_id, completion) = start_one_item_copy(
        &mut state,
        &source,
        &merged,
        true,
        Some(PendingUndoAction::RecordTransfer),
    )
    .await;
    // Leave the completion undispatched: the next session restores from the job store.
    assert!(matches!(completion, Message::PendingItemCompleted(..)));
    assert_eq!(
        app_runtime().persisted_task_installed_path(&job_id, 0),
        None
    );

    let mut state = AppState::default();
    push_test_job(&mut state, job_id.clone(), JobState::Paused, Some(1));
    let resumed = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::Resume(job_id)),
    );
    drain_completion_tasks(resumed, &mut state).await;

    assert!(
        state.pending_operation.is_none(),
        "the resumed job completed"
    );
    assert!(
        state
            .undo_journal
            .peek_undo()
            .is_none_or(|op| op.items.iter().all(|item| item.destination_path != merged)),
        "a restored merge must not become an Undo target"
    );
    assert_eq!(
        std::fs::read(merged.join("sentinel.txt")).unwrap(),
        b"keep this file"
    );
}

/// A restored operation must not transfer again what an earlier session already
/// installed or the user skipped: those items stay in the list for Undo only.
#[test]
fn restored_operation_does_not_restart_installed_or_skipped_items() {
    let mut state = AppState::default();
    running_transfer(&mut state, 3, 4);
    {
        let pending = state.pending_operation.as_mut().expect("pending operation");
        pending.items[0].installed_path = Some("/dst/0 (1)".to_string());
        pending.mark_skipped(2);
        assert!(
            !pending.remaining_are_runnable(),
            "a restored completion and a skip remain in the tail"
        );
        assert_eq!(pending.next_index(), Some(1));
    }

    let _ = process_pending_operation(&mut state);

    let pending = state.pending_operation.as_ref().expect("pending operation");
    assert_eq!(pending.in_flight, 1, "only the pending item is dispatched");
    assert_eq!(
        pending.current_index, 3,
        "installed and skipped items are passed over"
    );
}

/// When only restored completions and skips remain, the operation finishes
/// instead of waiting for a transfer that never starts.
#[test]
fn restored_operation_without_a_runnable_item_finishes() {
    let mut state = AppState::default();
    running_transfer(&mut state, 2, 4);
    {
        let pending = state.pending_operation.as_mut().expect("pending operation");
        pending.items[0].installed_path = Some("/dst/0".to_string());
        pending.mark_skipped(1);
    }

    let _ = process_pending_operation(&mut state);

    assert!(state.pending_operation.is_none(), "the operation finished");
    assert_eq!(state.jobs[0].state, JobState::Completed);
}
