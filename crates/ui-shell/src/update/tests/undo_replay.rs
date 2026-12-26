use super::*;

fn replay_transfer_with_second_item(
    push_redo: bool,
    second_applied: bool,
    second_undoable: bool,
) -> AppState {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 2);
    let op = UndoableOp {
        kind: UndoOpKind::Move,
        items: (0..2)
            .map(|index| UndoItem {
                source_path: PathBuf::from(format!("/src/{index}")),
                destination_path: PathBuf::from(format!("/dst/{index}")),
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
                copy_undo_guard: None,
            })
            .collect(),
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    let action = if push_redo {
        PendingUndoAction::PushRedo(op)
    } else {
        PendingUndoAction::RecordOp(op)
    };
    state
        .pending_operation
        .as_mut()
        .expect("pending")
        .undo_action = Some(action);

    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id.clone(),
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 10,
                files_completed: 1,
                applied: true,
                installed_path: Some("/dst/0 (2)".to_string()),
                undoable: true,
                exact_move: None,
                copy_undo_guard: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            1,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 10,
                files_completed: u64::from(second_applied),
                applied: second_applied,
                installed_path: second_applied.then(|| "/dst/1 (2)".to_string()),
                undoable: second_undoable,
                exact_move: None,
                copy_undo_guard: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    state
}

fn replay_transfer_with_installed_path(
    action: PendingUndoAction,
    installed_path: &str,
) -> AppState {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state
        .pending_operation
        .as_mut()
        .expect("pending")
        .undo_action = Some(action);

    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 10,
                files_completed: 1,
                applied: true,
                installed_path: Some(installed_path.to_string()),
                undoable: true,
                exact_move: None,
                copy_undo_guard: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    state
}

fn replay_that_fails_before_writing(op: UndoableOp, push_redo: bool) -> (AppState, JobId) {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
        PendingUndoAction::PushRedo(op)
    } else {
        PendingUndoAction::RecordOp(op)
    });
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
    );
    assert!(state.pending_operation.as_ref().is_some_and(|pending| {
        pending.failed == [0]
            && pending
                .items
                .iter()
                .all(|item| item.installed_path.is_none())
    }));
    (state, job_id)
}

fn replay_op() -> UndoableOp {
    undo_op(UndoOpKind::Move, vec![undo_item("/src/0", "/dst/0")])
}

fn unstarted_replay_for_persistence_failure(redo_replay: bool) -> (AppState, JobId, UndoableOp) {
    let mut state = AppState::default();
    let op = replay_op();
    let action = if redo_replay {
        state.undo_journal.push_redo(op.clone());
        PendingUndoAction::RecordOp(state.undo_journal.pop_redo().unwrap())
    } else {
        state.undo_journal.record(op.clone());
        PendingUndoAction::PushRedo(state.undo_journal.pop_undo().unwrap())
    };
    let job_id = running_transfer(&mut state, 1, 1);
    let pending = state.pending_operation.as_mut().expect("pending replay");
    pending.undo_action = Some(action);
    pending.persisted = false;
    (state, job_id, op)
}

#[test]
fn failed_undo_job_persistence_restores_undo_entry() {
    let (mut state, job_id, expected) = unstarted_replay_for_persistence_failure(false);

    let task = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::PersistenceFailed(job_id)),
    );

    assert_eq!(task.units(), 0);
    assert!(state.pending_operation.is_none());
    assert!(state.jobs.is_empty());
    assert!(state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
    assert_eq!(state.undo_journal.pop_undo(), Some(expected));
}

#[test]
fn failed_redo_job_persistence_restores_redo_entry() {
    let (mut state, job_id, expected) = unstarted_replay_for_persistence_failure(true);

    let task = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::PersistenceFailed(job_id)),
    );

    assert_eq!(task.units(), 0);
    assert!(state.pending_operation.is_none());
    assert!(state.jobs.is_empty());
    assert!(state.undo_journal.can_redo());
    assert!(!state.undo_journal.can_undo());
    assert_eq!(state.undo_journal.pop_redo(), Some(expected));
}

fn undo_item(source: &str, destination: &str) -> UndoItem {
    UndoItem {
        source_path: PathBuf::from(source),
        destination_path: PathBuf::from(destination),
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
        copy_undo_guard: None,
    }
}

fn undo_op(kind: UndoOpKind, items: Vec<UndoItem>) -> UndoableOp {
    UndoableOp {
        kind,
        items,
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    }
}

fn runtime_cancel_of_unwritten_replay(op: UndoableOp, push_redo: bool) -> AppState {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
        PendingUndoAction::PushRedo(op)
    } else {
        PendingUndoAction::RecordOp(op)
    });
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
        ),
    );
    state
}

fn two_item_replay_op() -> UndoableOp {
    let mut op = replay_op();
    let first = op.items[0].clone();
    op.items.push(UndoItem {
        source_path: PathBuf::from("/src/1"),
        destination_path: PathBuf::from("/dst/1"),
        ..first
    });
    op
}

fn runtime_cancel_of_may_have_written_replay(op: UndoableOp, push_redo: bool) -> AppState {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
        PendingUndoAction::PushRedo(op)
    } else {
        PendingUndoAction::RecordOp(op)
    });
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Err(TransferFailure::Canceled(
                TransferWriteOutcome::MayHaveWritten,
            )),
        ),
    );
    state
}

fn guarded_remote_copy_item() -> UndoItem {
    let mut item = undo_item("/tmp/source.txt", "/__iris_remote__/s3:test/copied.txt");
    item.copy_undo_guard = Some(crate::undo::CopyReceipt::Remote(
        iris_core_domain::types::operation::CopyUndoGuard {
            object: iris_core_domain::types::object::ObjectKey {
                backend_id: iris_core_domain::types::object::BackendId("s3:test".into()),
                stable_id: iris_core_domain::types::object::StableId("copied.txt".into()),
            },
            revision: "copy-v1".into(),
        },
    ));
    item
}

#[test]
fn remote_copy_undo_requires_confirmation_without_popping_stack() {
    let mut state = AppState::default();
    let op = undo_op(UndoOpKind::Copy, vec![guarded_remote_copy_item()]);
    state.undo_journal.record(op);

    let _ = update(&mut state, Message::Undo);

    assert_eq!(state.undo_journal.undo_len(), 1);
    assert!(matches!(
        state.active_dialog,
        Some(DialogState::RemoteUndoConfirmation { item_count: 1, .. })
    ));
}

#[test]
fn disabled_remote_copy_undo_warns_without_popping_stack() {
    let mut state = AppState::default();
    state.remote_copy_undo_enabled = false;
    let op = undo_op(UndoOpKind::Copy, vec![guarded_remote_copy_item()]);
    state.undo_journal.record(op);

    let _ = update(&mut state, Message::Undo);

    assert_eq!(state.undo_journal.undo_len(), 1);
    assert!(state.active_dialog.is_none());
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(
        state.notifications[0].title,
        tr("notification-remote-undo-disabled-title")
    );
}

#[test]
fn remote_copy_without_revision_guard_is_left_untouched_and_not_offered_for_undo() {
    let mut state = AppState::default();
    let op = undo_op(
        UndoOpKind::Copy,
        vec![undo_item(
            "/tmp/source.txt",
            "/__iris_remote__/s3:test/copied.txt",
        )],
    );
    state.undo_journal.record(op);

    let _ = update(&mut state, Message::Undo);

    assert_eq!(state.undo_journal.undo_len(), 1);
    assert!(state.active_dialog.is_none());
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(
        state.notifications[0].title,
        tr("notification-remote-copy-undo-unavailable-title")
    );
}

#[test]
fn undo_completed_success_shows_notification() {
    let mut state = AppState::default();
    let op = undo_op(UndoOpKind::Move, vec![undo_item("/tmp/a", "/tmp/b")]);

    let _ = update(
        &mut state,
        Message::UndoCompleted {
            op,
            redo_op: None,
            failure_title: tr("notification-undo-failed-title"),
            result: Ok(()),
        },
    );

    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].severity, NotificationSeverity::Info);
}

#[test]
fn failed_undo_keeps_operation_available_for_retry() {
    let mut state = AppState::default();
    let op = undo_op(
        UndoOpKind::Copy,
        vec![undo_item("/tmp/source.txt", "/tmp/copy.txt")],
    );

    let _ = update(
        &mut state,
        Message::UndoCompleted {
            op: op.clone(),
            redo_op: Some(op.clone()),
            failure_title: tr("notification-undo-failed-title"),
            result: Err("delete failed".to_string()),
        },
    );

    assert_eq!(state.undo_journal.pop_undo(), Some(op));
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn failed_redo_keeps_operation_available_for_retry() {
    let mut state = AppState::default();
    let op = undo_op(
        UndoOpKind::CreateFolder,
        vec![undo_item("/tmp/parent", "/tmp/parent/new")],
    );

    let _ = update(
        &mut state,
        Message::RedoCompleted {
            op: op.clone(),
            undo_op: None,
            failure_title: tr("notification-redo-failed-title"),
            result: Err("create failed".to_string()),
        },
    );

    assert_eq!(state.undo_journal.pop_redo(), Some(op));
}

#[test]
fn failed_rename_replays_without_moved_items_stay_available() {
    let mut state = AppState::default();
    let op = undo_op(UndoOpKind::Rename, vec![undo_item("/tmp/a", "/tmp/b")]);

    let _ = update(
        &mut state,
        Message::UndoCompleted {
            op: op.clone(),
            redo_op: None,
            failure_title: tr("notification-undo-failed-title"),
            result: Err("destination missing".to_string()),
        },
    );
    assert_eq!(state.undo_journal.pop_undo(), Some(op.clone()));
    assert!(!state.undo_journal.can_redo());

    let _ = update(
        &mut state,
        Message::RedoCompleted {
            op: op.clone(),
            undo_op: None,
            failure_title: tr("notification-redo-failed-title"),
            result: Err("source missing".to_string()),
        },
    );
    assert_eq!(state.undo_journal.pop_redo(), Some(op));
}

#[test]
fn partial_trash_delete_completion_records_undo_for_successful_items() {
    let mut state = AppState::default();
    let mut item = undo_item("/tmp/trashed.txt", "/tmp/trashed.txt");
    item.trash_id = Some("fresh-id".into());
    item.normalized_path = Some(PathBuf::from("/backend/trashed.txt"));
    item.deletion_instance = Some("instance".into());

    let _ = update(
        &mut state,
        Message::DeleteCompleted {
            trashed_items: vec![item.clone()],
            failure_title: tr("notification-delete-failed-title"),
            result: Err("another item could not be trashed".into()),
        },
    );

    let undo = state
        .undo_journal
        .pop_undo()
        .expect("successful item is undoable");
    assert_eq!(undo.kind, UndoOpKind::TrashDelete);
    assert_eq!(undo.items, vec![item]);
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].severity, NotificationSeverity::Error);
}

#[test]
fn partial_trash_replays_keep_successes_and_failed_items_on_opposite_stacks() {
    let moved = undo_op(
        UndoOpKind::TrashDelete,
        vec![undo_item("/tmp/moved.txt", "/tmp/moved.txt")],
    );
    let retry = undo_op(
        UndoOpKind::TrashDelete,
        vec![undo_item("/tmp/retry.txt", "/tmp/retry.txt")],
    );

    let mut undo_state = AppState::default();
    let _ = update(
        &mut undo_state,
        Message::UndoCompleted {
            op: retry.clone(),
            redo_op: Some(moved.clone()),
            failure_title: tr("notification-undo-failed-title"),
            result: Err("one item could not be restored".into()),
        },
    );
    assert_eq!(undo_state.undo_journal.pop_undo(), Some(retry.clone()));
    assert_eq!(undo_state.undo_journal.pop_redo(), Some(moved.clone()));

    let mut redo_state = AppState::default();
    let _ = update(
        &mut redo_state,
        Message::RedoCompleted {
            op: retry.clone(),
            undo_op: Some(moved.clone()),
            failure_title: tr("notification-redo-failed-title"),
            result: Err("one item could not be trashed again".into()),
        },
    );
    assert_eq!(redo_state.undo_journal.pop_redo(), Some(retry));
    assert_eq!(redo_state.undo_journal.pop_undo(), Some(moved));
}

#[test]
fn skipped_undo_replay_item_remains_undoable() {
    let mut state = replay_transfer_with_second_item(true, false, true);

    let redo = state.undo_journal.pop_redo().expect("redo entry");
    assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0 (2)"));
    let undo = state.undo_journal.pop_undo().expect("undo entry");
    assert_eq!(undo.items.len(), 1);
    assert_eq!(undo.items[0].source_path, PathBuf::from("/src/1"));
}

#[test]
fn skipped_redo_replay_item_remains_redoable() {
    let mut state = replay_transfer_with_second_item(false, false, true);

    let undo = state.undo_journal.pop_undo().expect("undo entry");
    assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0 (2)"));
    let redo = state.undo_journal.pop_redo().expect("redo entry");
    assert_eq!(redo.items.len(), 1);
    assert_eq!(redo.items[0].source_path, PathBuf::from("/src/1"));
}

#[test]
fn applied_but_not_undoable_replay_item_is_dropped_from_both_stacks() {
    let mut undo_replay = replay_transfer_with_second_item(true, true, false);
    assert!(!undo_replay.undo_journal.can_undo());
    let redo = undo_replay.undo_journal.pop_redo().expect("redo entry");
    assert_eq!(redo.items.len(), 1);
    assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0 (2)"));

    let mut redo_replay = replay_transfer_with_second_item(false, true, false);
    assert!(!redo_replay.undo_journal.can_redo());
    let undo = redo_replay.undo_journal.pop_undo().expect("undo entry");
    assert_eq!(undo.items.len(), 1);
    assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0 (2)"));
}

#[test]
fn pending_completion_moves_transfer_ops_to_expected_stack() {
    let mut state = AppState::default();
    let job_id = JobId(99);
    let op = undo_op(UndoOpKind::Move, vec![undo_item("/tmp/a", "/tmp/b")]);
    let mut pending = PendingFileOperation::new(
        job_id,
        Vec::new(),
        true,
        Some(PendingUndoAction::PushRedo(op.clone())),
        4,
    );
    pending.persisted = true;
    state.pending_operation = Some(pending);

    let _ = process_pending_operation(&mut state);

    assert!(state.undo_journal.can_redo());
    assert_eq!(state.undo_journal.pop_redo().unwrap(), op);
}

#[test]
fn undo_replay_records_installed_path_in_redo() {
    let requested = PathBuf::from("/dst/0");
    let installed = PathBuf::from("/dst/0 (2)");
    let original_source = PathBuf::from("/src/0");
    let op = undo_op(
        UndoOpKind::Move,
        vec![UndoItem {
            source_path: requested,
            destination_path: original_source.clone(),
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
            copy_undo_guard: None,
        }],
    );

    let mut state = replay_transfer_with_installed_path(
        PendingUndoAction::PushRedo(op),
        installed.to_str().unwrap(),
    );

    let redo = state.undo_journal.pop_redo().expect("redo entry");
    assert_eq!(redo.items[0].source_path, installed);
    assert_eq!(redo.items[0].destination_path, original_source);
}

#[test]
fn redo_replay_records_installed_path_in_undo() {
    let requested = PathBuf::from("/dst/0");
    let installed = PathBuf::from("/dst/0 (2)");
    let op = undo_op(
        UndoOpKind::Move,
        vec![UndoItem {
            source_path: PathBuf::from("/src/0"),
            destination_path: requested,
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
            copy_undo_guard: None,
        }],
    );

    let mut state = replay_transfer_with_installed_path(
        PendingUndoAction::RecordOp(op),
        installed.to_str().unwrap(),
    );

    let undo = state.undo_journal.pop_undo().expect("undo entry");
    assert_eq!(undo.items[0].destination_path, installed);
    assert_eq!(undo.items[0].source_path, PathBuf::from("/src/0"));
}

#[test]
fn aborting_failed_undo_replay_keeps_it_undoable() {
    let op = replay_op();
    let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), true);

    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    assert_eq!(state.undo_journal.pop_undo(), Some(op));
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn aborting_failed_redo_replay_keeps_it_redoable() {
    let op = replay_op();
    let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), false);

    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    assert_eq!(state.undo_journal.pop_redo(), Some(op));
    assert!(!state.undo_journal.can_undo());
}

#[test]
fn canceling_failed_undo_replay_keeps_it_undoable() {
    let op = replay_op();
    let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), true);

    let _ = update(
        &mut state,
        Message::Job(crate::messages::JobMessage::Cancel(job_id)),
    );

    assert!(state.pending_operation.is_none());
    assert_eq!(state.undo_journal.pop_undo(), Some(op));
}

#[test]
fn abort_keeps_replay_while_a_transfer_outcome_is_unknown() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 2);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::PushRedo(two_item_replay_op()));
    let _ = process_pending_operation(&mut state);
    assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 2);

    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn runtime_cancel_keeps_replay_while_a_sibling_outcome_is_unknown() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 2);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::PushRedo(two_item_replay_op()));
    let _ = process_pending_operation(&mut state);
    assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 2);

    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
        ),
    );

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn runtime_cancel_of_unwritten_undo_replay_keeps_it_undoable() {
    let op = replay_op();
    let mut state = runtime_cancel_of_unwritten_replay(op.clone(), true);

    assert!(state.pending_operation.is_none());
    assert_eq!(state.undo_journal.pop_undo(), Some(op));
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn runtime_cancel_of_unwritten_redo_replay_keeps_it_redoable() {
    let op = replay_op();
    let mut state = runtime_cancel_of_unwritten_replay(op.clone(), false);

    assert!(state.pending_operation.is_none());
    assert_eq!(state.undo_journal.pop_redo(), Some(op));
    assert!(!state.undo_journal.can_undo());
}

#[test]
fn runtime_cancel_of_may_have_written_undo_replay_leaves_replay_stacks_empty() {
    let state = runtime_cancel_of_may_have_written_replay(replay_op(), true);

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

#[test]
fn runtime_cancel_of_may_have_written_redo_replay_leaves_replay_stacks_empty() {
    let state = runtime_cancel_of_may_have_written_replay(replay_op(), false);

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

/// A replay item is popped before its transfer starts. Even if a real transfer installed
/// the destination and its completion was only delivered after Abort, the journal entry
/// must not be resurrected by the abort or by the late success.
#[tokio::test]
async fn applied_transfer_completion_withheld_until_abort_leaves_replay_stacks_empty() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"real payload").unwrap();

    let mut state = AppState::default();
    let _ = next_job(&mut state, 3_000_000);
    let (job_id, completion) = start_one_item_copy(
        &mut state,
        &source,
        &destination,
        false,
        Some(PendingUndoAction::PushRedo(replay_op())),
    )
    .await;
    assert_eq!(std::fs::read(&destination).unwrap(), b"real payload");
    assert!(matches!(completion, Message::PendingItemCompleted(..)));

    let _ = update(&mut state, Message::AbortJob(job_id));
    let _ = update(&mut state, completion);

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

/// The runtime observes cancellation only after the real destination write. The completion
/// carries that evidence, so settling the item must not restore the popped replay entry.
#[tokio::test]
async fn cancellation_after_destination_write_does_not_restore_replay() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"real payload").unwrap();

    let mut state = AppState::default();
    let _ = next_job(&mut state, 4_000_000);
    let planned_job_id = file_ops::next_job_id(&state);
    install_cancel_after_destination_write(&planned_job_id);
    let (job_id, completion) = start_one_item_copy(
        &mut state,
        &source,
        &destination,
        false,
        Some(PendingUndoAction::RecordOp(replay_op())),
    )
    .await;
    assert_eq!(job_id, planned_job_id);
    assert_eq!(std::fs::read(&destination).unwrap(), b"real payload");
    assert!(
        matches!(
            &completion,
            Message::PendingItemCompleted(
                _,
                _,
                _,
                Err(TransferFailure::Canceled(
                    TransferWriteOutcome::Applied { .. }
                ))
            )
        ),
        "the runtime must report the write it made: {completion:?}"
    );

    let _ = update(&mut state, completion);

    assert!(state.pending_operation.is_none());
    assert_eq!(state.jobs[1].state, JobState::Canceled);
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

/// Cancellation observed between destination resolution and installation is ambiguous:
/// the runtime must report MayHaveWritten, and no popped replay entry may be restored.
#[tokio::test]
async fn may_have_written_at_destination_resolution_clears_replay() {
    let temp = tempfile::tempdir().expect("temp directory");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"real payload").unwrap();

    let mut state = AppState::default();
    let _ = next_job(&mut state, 5_000_000);
    let planned_job_id = file_ops::next_job_id(&state);
    let hook = install_post_resolution_pause(&planned_job_id);

    let ((job_id, completion), ()) = tokio::join!(
        start_one_item_copy(
            &mut state,
            &source,
            &destination,
            false,
            Some(PendingUndoAction::RecordOp(replay_op())),
        ),
        async {
            tokio::time::timeout(std::time::Duration::from_secs(10), hook.entered.notified())
                .await
                .expect("post-resolution hook was reached");
            crate::runtime::app_runtime().cancel_job(&planned_job_id);
            hook.release.notify_one();
        }
    );
    remove_pause_hook(&planned_job_id);

    assert_eq!(job_id, planned_job_id);
    assert!(!destination.exists());
    match &completion {
        Message::PendingItemCompleted(_, _, _, Err(TransferFailure::Canceled(outcome))) => {
            assert_eq!(*outcome, TransferWriteOutcome::MayHaveWritten);
        }
        other => panic!("unexpected completion: {other:?}"),
    }

    // Mirror the UI job-state transition carried by the Cancel message, which cannot be
    // dispatched while `start_one_item_copy` holds the state borrow.
    state
        .jobs
        .iter_mut()
        .find(|job| job.id == job_id)
        .expect("canceled job")
        .state = JobState::Canceled;
    let _ = update(&mut state, completion);

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

/// A cancellation settlement without an explicit no-write proof is not a no-write proof.
#[test]
fn cancellation_settlement_without_write_proof_does_not_restore_replay() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 1, 1);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::PushRedo(replay_op()));
    let _ = process_pending_operation(&mut state);

    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id,
            0,
            0,
            Err(TransferFailure::Error("transfer canceled".into())),
        ),
    );

    assert!(state.pending_operation.is_none());
    assert!(!state.undo_journal.can_undo());
    assert!(!state.undo_journal.can_redo());
}

/// Aborting after a Skip and an unwritten failure must keep the whole replay entry: no
/// destination was written, so every item stays retryable, skipped or failed alike.
#[test]
fn abort_after_skip_and_failure_without_writes_keeps_whole_replay() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 1);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::PushRedo(two_item_replay_op()));
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
    );
    let _ = update(&mut state, Message::SkipError(job_id.clone()));
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
    );
    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    let restored = state
        .undo_journal
        .pop_undo()
        .expect("whole replay restored");
    assert_eq!(
        restored.items.len(),
        2,
        "the skipped and failed items both stay retryable"
    );
    assert!(!state.undo_journal.can_redo());
}

/// A half-finished undo replay keeps its confirmed install redoable; the sibling whose
/// outcome is unknown is not guessed into either journal.
#[test]
fn aborting_partly_applied_undo_replay_journals_only_confirmed_install() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 2);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::PushRedo(two_item_replay_op()));
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id.clone(),
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 10,
                files_completed: 1,
                applied: true,
                installed_path: Some("/dst/0".into()),
                undoable: true,
                exact_move: None,
                copy_undo_guard: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
    );

    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    let redo = state.undo_journal.pop_redo().expect("confirmed install");
    assert_eq!(
        redo.items.len(),
        1,
        "the unknown item must not be journaled"
    );
    assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0"));
    assert!(!state.undo_journal.can_undo());
}

#[test]
fn aborting_partly_applied_redo_replay_journals_only_confirmed_install() {
    let mut state = AppState::default();
    let job_id = running_transfer(&mut state, 2, 2);
    state.pending_operation.as_mut().unwrap().undo_action =
        Some(PendingUndoAction::RecordOp(two_item_replay_op()));
    let _ = process_pending_operation(&mut state);
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(
            job_id.clone(),
            0,
            0,
            Ok(crate::messages::PendingItemResult {
                bytes_completed: 10,
                files_completed: 1,
                applied: true,
                installed_path: Some("/dst/0".into()),
                undoable: true,
                exact_move: None,
                copy_undo_guard: None,
                drive_overwrite_undo_recorded: false,
            }),
        ),
    );
    let _ = update(
        &mut state,
        Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
    );

    let _ = update(&mut state, Message::AbortJob(job_id));

    assert!(state.pending_operation.is_none());
    let undo = state.undo_journal.pop_undo().expect("confirmed install");
    assert_eq!(
        undo.items.len(),
        1,
        "the unknown item must not be journaled"
    );
    assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0"));
    assert!(!state.undo_journal.can_redo());
}
