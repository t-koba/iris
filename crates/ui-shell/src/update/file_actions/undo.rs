//! Undo and redo file actions routed from the file actions dispatcher.

use super::refresh_after_replay;
use crate::i18n::tr;
use crate::messages::Message;
use crate::state::{AppState, DialogState, NotificationAction, NotificationSeverity};
use crate::update::undo_ops::{
    prepare_replay, record_undo_op, redo_success_message, remote_copy_undo_unavailable, run_replay,
    undo_requires_remote_confirmation, undo_success_message,
};
use iced::Task;

pub(super) fn handle(state: &mut AppState, msg: Message) -> Task<Message> {
    let task = match msg {
        Message::Undo => {
            let Some(op) = state.undo_journal.peek_undo() else {
                return Task::none();
            };
            if remote_copy_undo_unavailable(op) {
                state.add_notification(
                    NotificationSeverity::Warning,
                    tr("notification-remote-copy-undo-unavailable-title"),
                    tr("notification-remote-copy-undo-unavailable-body"),
                    vec![NotificationAction::Dismiss],
                );
                return Task::none();
            }
            if undo_requires_remote_confirmation(op) {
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
                    op: op.clone(),
                });
                return Task::none();
            }
            let Some(op) = state.undo_journal.pop_undo() else {
                return Task::none();
            };
            prepare_replay(state, op, true)
        }
        Message::ConfirmRemoteUndo => {
            let Some(DialogState::RemoteUndoConfirmation { op, .. }) = &state.active_dialog else {
                return Task::none();
            };
            let confirmed = state.undo_journal.peek_undo() == Some(op);
            state.active_dialog = None;
            if !confirmed {
                return Task::none();
            }
            let expected_op = state
                .undo_journal
                .pop_undo()
                .expect("confirmed journal entry");
            prepare_replay(state, expected_op, true)
        }
        Message::Redo => {
            let Some(op) = state.undo_journal.pop_redo() else {
                return Task::none();
            };
            prepare_replay(state, op, false)
        }
        Message::ReplayChecked { op, undo, result } => {
            if !std::mem::take(&mut state.replay_in_progress) {
                return Task::none();
            }
            run_replay(state, op, undo, result)
        }
        Message::RecordUndoOp { kind, items } => {
            record_undo_op(state, kind, items);
            return Task::none();
        }
        Message::UndoCompleted {
            op,
            redo_op,
            failure_title,
            result,
        } => {
            state.replay_in_progress = false;
            let refresh = refresh_after_replay(state, &op);
            if let Some(completed) = redo_op.filter(|op| !op.items.is_empty()) {
                state.undo_journal.push_redo(completed);
            }
            match result {
                Ok(()) => {
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-undo-completed-title"),
                        undo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    state.undo_journal.push_undo_from_redo(op);
                    state.add_notification(
                        NotificationSeverity::Warning,
                        failure_title,
                        error,
                        vec![NotificationAction::Dismiss],
                    );
                }
            }
            return refresh;
        }
        Message::RedoCompleted {
            op,
            undo_op,
            failure_title,
            result,
        } => {
            state.replay_in_progress = false;
            let refresh = refresh_after_replay(state, undo_op.as_ref().unwrap_or(&op));
            if let Some(completed) = undo_op.filter(|op| !op.items.is_empty()) {
                state.undo_journal.push_undo_from_redo(completed);
            }
            match result {
                Ok(()) => {
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-redo-completed-title"),
                        redo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    state.undo_journal.push_redo(op);
                    state.add_notification(
                        NotificationSeverity::Warning,
                        failure_title,
                        error,
                        vec![NotificationAction::Dismiss],
                    );
                }
            }
            return refresh;
        }
        _ => {
            debug_assert!(false, "message routed to the wrong file action handler");
            return Task::none();
        }
    };
    // Hold the mutation slot through validation until a pending transfer
    // takes ownership or a standalone completion releases it.
    state.replay_in_progress = state.pending_operation.is_none();
    task
}
