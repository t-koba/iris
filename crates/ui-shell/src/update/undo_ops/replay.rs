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

async fn undo_copies(
    op: &UndoableOp,
    guidance: &BackendErrorGuidance,
) -> Result<(), (std::ops::Range<usize>, String)> {
    for (index, item) in op.items.iter().enumerate() {
        let receipt = item
            .install_receipt
            .as_ref()
            .ok_or_else(|| (0..index, "missing copy receipt".to_string()))?;
        app_runtime()
            .delete_copy_revision(&item.destination_path, receipt, guidance)
            .await
            .map_err(|error| (0..index, error))?;
    }
    Ok(())
}

// Validate the whole batch before any item runs. Keep ownership of the
// journal entry even if the blocking worker fails to return normally.
pub(crate) fn prepare_replay(state: &mut AppState, op: UndoableOp, undo: bool) -> Task<Message> {
    if !matches!(
        op.kind,
        UndoOpKind::Copy
            | UndoOpKind::Move
            | UndoOpKind::Rename
            | UndoOpKind::DriveMove
            | UndoOpKind::CreateFolder
    ) {
        return run_replay(state, op, undo, Ok(()));
    }
    Task::perform(
        async move {
            let op = std::sync::Arc::new(op);
            let check = op.clone();
            let result = tokio::task::spawn_blocking(move || {
                if undo {
                    validate_undo_op(&check, UndoValidationTarget::Destination)
                } else if check.kind == UndoOpKind::CreateFolder {
                    if let Some(item) = check
                        .items
                        .first()
                        .filter(|item| item.destination_path.exists())
                    {
                        return Err(format!(
                            "{} already exists",
                            item.destination_path.display()
                        ));
                    }
                    Ok(())
                } else {
                    validate_undo_op(&check, UndoValidationTarget::Source)
                }
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::ReplayChecked {
                op: std::sync::Arc::unwrap_or_clone(op),
                undo,
                result,
            }
        },
        |message| message,
    )
}

pub(crate) fn run_replay(
    state: &mut AppState,
    op: UndoableOp,
    undo: bool,
    result: Result<(), String>,
) -> Task<Message> {
    match (undo, result) {
        (true, Err(error)) => undo_failure_task(op, error),
        (false, Err(error)) => redo_failure_task(op, error),
        (true, Ok(())) => perform_undo(state, op),
        (false, Ok(())) => perform_redo(state, op),
    }
}

fn perform_undo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, true)
        }
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, true),
        UndoOpKind::Move => {
            let items = replay_items(&op, true);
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
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move {
                    let outcome = undo_copies(&op, &guidance).await;
                    batch_completion(ReplayDirection::Undo, op, outcome, failure_title)
                },
                |message| message,
            )
        }
        UndoOpKind::DriveMove | UndoOpKind::Rename => {
            if op.items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, ReplayDirection::Undo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, true),
        UndoOpKind::CreateFolder => {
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
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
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

fn perform_redo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, false),
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, false)
        }
        UndoOpKind::Copy | UndoOpKind::Move => {
            let items = replay_items(&op, false);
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
            if op.items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, ReplayDirection::Redo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, false),
        UndoOpKind::CreateFolder => {
            let Some(item) = op.items.first().cloned() else {
                return redo_failure_task(op, "nothing to redo".to_string());
            };
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { create_folder_path(item.destination_path, &guidance).await },
                move |result| Message::RedoCompleted {
                    undo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::TrashDelete => {
            if op.items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let items = op.items.clone();
            let failure_title = tr("notification-redo-failed-title");
            Task::perform(trash_items_for_redo(items), move |result| {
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
