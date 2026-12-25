//! Undo and redo file actions routed from the file actions dispatcher.

use super::refresh_after_replay;
use crate::i18n::tr;
use crate::messages::Message;
use crate::state::{AppState, DialogState, NotificationAction, NotificationSeverity};
use crate::undo::UndoOpKind;
use crate::update::undo_ops::{
    perform_redo, perform_undo, record_undo_op, redo_success_message, remote_copy_undo_unavailable,
    undo_requires_remote_confirmation, undo_success_message,
};
use iced::Task;

pub(super) fn handle(state: &mut AppState, msg: Message) -> Task<Message> {
    match msg {
        Message::Undo => {
            let Some(op) = state.undo_journal.peek_undo().cloned() else {
                return Task::none();
            };
            if remote_copy_undo_unavailable(&op) {
                state.add_notification(
                    NotificationSeverity::Warning,
                    tr("notification-remote-copy-undo-unavailable-title"),
                    tr("notification-remote-copy-undo-unavailable-body"),
                    vec![NotificationAction::Dismiss],
                );
                return Task::none();
            }
            if undo_requires_remote_confirmation(&op) {
                if !state.remote_copy_undo_enabled {
                    state.add_notification(
                        NotificationSeverity::Warning,
                        tr("notification-remote-undo-disabled-title"),
                        tr("notification-remote-undo-disabled-body"),
                        vec![NotificationAction::Dismiss],
                    );
                    return Task::none();
                }
                state.active_dialog = Some(DialogState::RemoteUndoConfirmation {
                    item_count: op.items.len(),
                    op,
                });
                return Task::none();
            }
            let Some(op) = state.undo_journal.pop_undo() else {
                return Task::none();
            };
            perform_undo(state, op)
        }
        Message::ConfirmRemoteUndo => {
            let expected_op = match &state.active_dialog {
                Some(DialogState::RemoteUndoConfirmation { op, .. }) => Some(op.clone()),
                _ => None,
            };
            state.active_dialog = None;
            let Some(expected_op) = expected_op else {
                return Task::none();
            };
            let Some(op) = state.undo_journal.pop_undo() else {
                return Task::none();
            };
            if op != expected_op {
                state.undo_journal.push_undo_from_redo(op);
                return Task::none();
            }
            perform_undo(state, expected_op)
        }
        Message::Redo => {
            let Some(op) = state.undo_journal.pop_redo() else {
                return Task::none();
            };
            perform_redo(state, op)
        }
        Message::RecordUndoOp { kind, items } => {
            record_undo_op(state, kind, items);
            Task::none()
        }
        Message::UndoCompleted {
            op,
            redo_op,
            failure_title,
            result,
        } => {
            let refresh = refresh_after_replay(state, &op);
            match result {
                Ok(()) => {
                    if let Some(redo_op) = redo_op {
                        state.undo_journal.push_redo(redo_op);
                    }
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-undo-completed-title"),
                        undo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    // Partial Rename and Trash replay keep moved items in the
                    // opposite slot and failed/unattempted items in `op`.
                    if op.kind == UndoOpKind::Rename || op.kind == UndoOpKind::TrashDelete {
                        if let Some(moved) = redo_op.filter(|moved| !moved.items.is_empty()) {
                            state.undo_journal.push_redo(moved);
                        }
                    }
                    // The failed undo did not happen; keep it available for a retry.
                    state.undo_journal.push_undo_from_redo(op);
                    state.add_notification(
                        NotificationSeverity::Warning,
                        failure_title,
                        error,
                        vec![NotificationAction::Dismiss],
                    );
                }
            }
            refresh
        }
        Message::RedoCompleted {
            op,
            undo_op,
            failure_title,
            result,
        } => {
            let refresh = refresh_after_replay(state, undo_op.as_ref().unwrap_or(&op));
            match result {
                Ok(()) => {
                    if let Some(undo_op) = undo_op {
                        state.undo_journal.push_undo_from_redo(undo_op);
                    }
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-redo-completed-title"),
                        redo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    // Partial Rename and Trash replay keep moved items in the
                    // opposite slot and failed/unattempted items in `op`.
                    if op.kind == UndoOpKind::Rename || op.kind == UndoOpKind::TrashDelete {
                        if let Some(moved) = undo_op.filter(|moved| !moved.items.is_empty()) {
                            state.undo_journal.push_undo_from_redo(moved);
                        }
                    }
                    // The failed redo did not happen; keep it available for a retry.
                    state.undo_journal.push_redo(op);
                    state.add_notification(
                        NotificationSeverity::Warning,
                        failure_title,
                        error,
                        vec![NotificationAction::Dismiss],
                    );
                }
            }
            refresh
        }
        _ => {
            debug_assert!(false, "message routed to the wrong file action handler");
            Task::none()
        }
    }
}
