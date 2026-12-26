use super::*;
use crate::messages::{ConflictMessage, DialogMessage};

pub fn handle_dialog(state: &mut AppState, message: DialogMessage) -> Task<Message> {
    match message {
        DialogMessage::Close => {
            state.remote_transport_edit_buffer = None;
            state.shortcut_recording_action = None;
            let closed = state.active_dialog.take();
            // The transfer waits for this answer; dismissing the question stops it instead of
            // leaving the job running forever.
            if let Some(DialogState::Conflict { prompt, .. }) = closed {
                if state.pending_operation.as_ref().is_some_and(|p| {
                    p.job_id == prompt.job_id && p.next_index() == Some(prompt.index)
                }) {
                    return update(state, Message::AbortJob(prompt.job_id.clone()));
                }
            }
        }
        DialogMessage::InputChanged(value) => {
            if let Some(DialogState::CreateFolder { input_value }) = &mut state.active_dialog {
                *input_value = value;
            }
        }
    }

    Task::none()
}

pub fn handle_conflict(
    state: &mut AppState,
    answer: &std::sync::Arc<crate::state::ConflictPrompt>,
    message: ConflictMessage,
) -> Task<Message> {
    let Some(DialogState::Conflict {
        prompt,
        remember_choice,
    }) = &mut state.active_dialog
    else {
        return Task::none();
    };
    if !std::sync::Arc::ptr_eq(prompt, answer) {
        return Task::none();
    }
    let (resolution, all) = match message {
        ConflictMessage::ToggleRememberChoice => {
            *remember_choice = !*remember_choice;
            return Task::none();
        }
        ConflictMessage::Cancel => return handle_dialog(state, DialogMessage::Close),
        ConflictMessage::Skip => (ConflictResolution::Skip, false),
        ConflictMessage::Rename => (ConflictResolution::Rename, false),
        ConflictMessage::Overwrite => (ConflictResolution::Overwrite, false),
        ConflictMessage::SkipAll => (ConflictResolution::Skip, true),
        ConflictMessage::OverwriteAll => (ConflictResolution::Overwrite, true),
    };
    let Some(pending) = &mut state.pending_operation else {
        return Task::none();
    };
    if all != *remember_choice
        || !pending.conflict_check_pending
        || pending.job_id != prompt.job_id
        || pending.next_index() != Some(prompt.index)
    {
        return Task::none();
    }
    if all {
        pending.remember_resolution = Some(resolution.clone());
    }
    state.active_dialog = None;
    apply_conflict_resolution(state, resolution)
}
