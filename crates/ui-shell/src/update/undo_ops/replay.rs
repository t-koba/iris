//! Replay of undoable Drive and rename operations against the live runtime.

use super::*;
use std::collections::HashSet;

pub(super) fn replay_drive_folder(op: UndoableOp, undo: bool) -> Task<Message> {
    let (UndoOpKind::CreateDriveFolder { key, parent }, [item]) = (&op.kind, op.items.as_slice())
    else {
        let error = "Missing created Drive folder".into();
        return if undo {
            undo_failure_task(op, error)
        } else {
            redo_failure_task(op, error)
        };
    };
    let folder = ObjectRef {
        key: key.clone(),
        parent_stable_id: parent.clone(),
        display_path: item.destination_path.to_string_lossy().into_owned(),
        context: None,
        local_path_is_lossy: false,
    };
    let guidance = app_runtime().backend_error_guidance();
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    Task::perform(
        async move {
            if undo {
                let result = app_runtime()
                    .undo_created_drive_folder(&folder, &guidance)
                    .await;
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                let result = app_runtime()
                    .recreate_drive_folder(&folder, &guidance)
                    .await;
                match result {
                    Ok(created) => {
                        let (kind, item) = created_folder_undo(created);
                        let next = UndoableOp {
                            kind,
                            items: vec![item],
                            ..op.clone()
                        };
                        Message::RedoCompleted {
                            op,
                            undo_op: Some(next),
                            failure_title,
                            result: Ok(()),
                        }
                    }
                    Err(error) => Message::RedoCompleted {
                        op,
                        undo_op: None,
                        failure_title,
                        result: Err(error),
                    },
                }
            }
        },
        |message| message,
    )
}

pub(super) fn replay_drive_transfer_move(op: UndoableOp, undo: bool) -> Task<Message> {
    let receipt = match op.items.as_slice() {
        [item] => item.drive_transfer_move.clone(),
        _ => None,
    };
    let Some(receipt) = receipt else {
        let error = "Missing exact Google Drive transfer Move receipt".into();
        return if undo {
            undo_failure_task(op, error)
        } else {
            redo_failure_task(op, error)
        };
    };
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    let guidance = app_runtime().backend_error_guidance();
    Task::perform(
        async move {
            let result = app_runtime()
                .replay_drive_transfer_move(&receipt, undo, &guidance)
                .await;
            if undo {
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                Message::RedoCompleted {
                    undo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            }
        },
        |message| message,
    )
}

pub(crate) fn perform_undo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, true)
        }
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, true),
        UndoOpKind::Move => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let items = undo_transfer_items(&op);
            if items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            start_pending_file_operation_with_undo_action(
                state,
                items,
                true,
                Some(PendingUndoAction::PushRedo(op)),
            )
        }
        UndoOpKind::Copy => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let op_for_task = op.clone();
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move {
                    let mut local_paths = Vec::new();
                    for item in &op_for_task.items {
                        if is_remote_undo_path(&item.destination_path) {
                            let guard = item.copy_undo_guard.as_ref().ok_or_else(|| {
                                "remote Copy Undo requires an exact installed-revision guard"
                                    .to_string()
                            })?;
                            app_runtime()
                                .delete_copy_revision(&item.destination_path, guard, &guidance)
                                .await?;
                        } else {
                            local_paths.push(item.destination_path.clone());
                        }
                    }
                    if !local_paths.is_empty() {
                        delete_paths(local_paths, true, &guidance).await?;
                    }
                    Ok(())
                },
                move |result| Message::UndoCompleted {
                    op: op.clone(),
                    redo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::DriveMove | UndoOpKind::Rename => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            if op.items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, RenameDirection::Undo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, true),
        UndoOpKind::CreateFolder => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let paths = op
                .items
                .iter()
                .map(|item| item.destination_path.clone())
                .collect();
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { delete_empty_directories(paths, &guidance).await },
                move |result| Message::UndoCompleted {
                    op: op.clone(),
                    redo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::TrashDelete => {
            if op.items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            let failure_title = tr("notification-undo-failed-title");
            let items = op.items.clone();
            Task::perform(
                async move { restore_trash_undo_items(items).await },
                move |result| trash_undo_completed(op, result, failure_title),
            )
        }
    }
}

pub(crate) fn perform_redo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, false),
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, false)
        }
        UndoOpKind::Copy | UndoOpKind::Move => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            let items = redo_transfer_items(&op);
            if items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let is_move = matches!(op.kind, UndoOpKind::Move);
            start_pending_file_operation_with_undo_action(
                state,
                items,
                is_move,
                Some(PendingUndoAction::RecordOp(op)),
            )
        }
        UndoOpKind::DriveMove | UndoOpKind::Rename => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            if op.items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, RenameDirection::Redo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, false),
        UndoOpKind::CreateFolder => {
            let Some(item) = op.items.first().cloned() else {
                return redo_failure_task(op, "nothing to redo".to_string());
            };
            if item.destination_path.exists() {
                return redo_failure_task(
                    op,
                    format!("{} already exists", item.destination_path.display()),
                );
            }
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { create_folder_path(item.destination_path, &guidance).await },
                move |result| Message::RedoCompleted {
                    op: op.clone(),
                    undo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::TrashDelete => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            if op.items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let paths = op
                .items
                .iter()
                .map(|item| item.source_path.clone())
                .collect();
            let failure_title = tr("notification-redo-failed-title");
            Task::perform(trash_paths_for_undo(paths), move |result| {
                trash_redo_completed(op, result, failure_title)
            })
        }
    }
}

pub(super) fn replay_drive_overwrite(op: UndoableOp, undo: bool) -> Task<Message> {
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    Task::perform(
        async move {
            let result = match op.items.as_slice() {
                [item] => app_runtime().replay_drive_overwrite(item, undo).await,
                _ => Err("Expected one exact Drive overwrite target".into()),
            };
            if undo {
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                Message::RedoCompleted {
                    undo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            }
        },
        |message| message,
    )
}

fn split_trash_outcome(
    op: &UndoableOp,
    outcome: TrashPathsOutcome,
) -> (UndoableOp, Option<UndoableOp>) {
    let completed_paths = outcome
        .items
        .iter()
        .map(|item| item.source_path.clone())
        .collect::<HashSet<_>>();
    let remaining = op
        .items
        .iter()
        .filter(|item| !completed_paths.contains(&item.source_path))
        .cloned()
        .collect();
    let moved = (!outcome.items.is_empty()).then(|| UndoableOp {
        items: outcome.items,
        ..op.clone()
    });
    (
        UndoableOp {
            items: remaining,
            ..op.clone()
        },
        moved,
    )
}

fn trash_undo_completed(
    op: UndoableOp,
    result: Result<TrashPathsOutcome, String>,
    failure_title: String,
) -> Message {
    match result {
        Err(error) => Message::UndoCompleted {
            op,
            redo_op: None,
            failure_title,
            result: Err(error),
        },
        Ok(outcome) => {
            let error = outcome.failure_message();
            let (retry, moved) = split_trash_outcome(&op, outcome);
            match error {
                Some(error) => Message::UndoCompleted {
                    op: retry,
                    redo_op: moved,
                    failure_title,
                    result: Err(error),
                },
                None => Message::UndoCompleted {
                    op,
                    redo_op: moved,
                    failure_title,
                    result: Ok(()),
                },
            }
        }
    }
}

pub(super) fn trash_redo_completed(
    op: UndoableOp,
    result: Result<TrashPathsOutcome, String>,
    failure_title: String,
) -> Message {
    match result {
        Err(error) => Message::RedoCompleted {
            op,
            undo_op: None,
            failure_title,
            result: Err(error),
        },
        Ok(outcome) => {
            let error = outcome.failure_message();
            let (retry, moved) = split_trash_outcome(&op, outcome);
            match error {
                Some(error) => Message::RedoCompleted {
                    op: retry,
                    undo_op: moved,
                    failure_title,
                    result: Err(error),
                },
                None => Message::RedoCompleted {
                    op,
                    undo_op: moved,
                    failure_title,
                    result: Ok(()),
                },
            }
        }
    }
}
