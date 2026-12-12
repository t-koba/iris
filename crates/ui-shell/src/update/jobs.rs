use super::*;
use crate::messages::JobMessage;
use iris_core_domain::types::transfer::JobId;

use crate::state::{MoveCheck, MoveInspection};
use std::sync::Arc;

fn reset_move_scroll() -> Task<Message> {
    iced::widget::operation::scroll_to(
        crate::app::ids::move_inspector_scroll_id(),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: 0.0 },
    )
}

pub fn handle(state: &mut AppState, message: JobMessage) -> Task<Message> {
    match message {
        JobMessage::InspectMoves | JobMessage::NextMove => {
            if !state.sidebar_visible
                || !state.sidebar_jobs_visible
                || matches!(state.move_inspection, MoveInspection::Loading(_))
            {
                return Task::none();
            }
            let after = if matches!(message, JobMessage::NextMove) {
                let MoveInspection::Record { record, .. } = &mut state.move_inspection else {
                    return Task::none();
                };
                if !record.has_next {
                    return Task::none();
                }
                Some(record.selected.recovery_id.clone())
            } else {
                None
            };
            let request = Arc::new(());
            state.move_inspection = MoveInspection::Loading(request.clone());
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        app_runtime().move_record_after(after.as_deref())
                    })
                    .await
                    .unwrap_or(Err(()))
                },
                move |result| JobMessage::MoveLoaded(request.clone(), result).into(),
            );
        }
        JobMessage::CloseMoves => state.move_inspection = MoveInspection::Closed,
        JobMessage::MoveLoaded(request, result) => {
            if matches!(&state.move_inspection, MoveInspection::Loading(current) if Arc::ptr_eq(current, &request))
            {
                state.move_inspection = match result {
                    Ok(Some(record)) => MoveInspection::Record {
                        record,
                        token: request,
                        check: MoveCheck::Unchecked,
                    },
                    Ok(None) => MoveInspection::Empty,
                    Err(()) => MoveInspection::Unavailable,
                };
                return reset_move_scroll();
            }
        }
        JobMessage::CheckMove(request) => {
            let MoveInspection::Record {
                record,
                token,
                check,
            } = &mut state.move_inspection
            else {
                return Task::none();
            };
            if !state.sidebar_visible
                || !state.sidebar_jobs_visible
                || !Arc::ptr_eq(token, &request)
                || matches!(check, MoveCheck::Checking)
            {
                return Task::none();
            }
            *check = MoveCheck::Checking;
            let record = record.clone();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || app_runtime().check_move(&record.selected))
                        .await
                        .unwrap_or(None)
                },
                move |result| JobMessage::MoveChecked(request.clone(), result).into(),
            );
        }
        JobMessage::MoveChecked(request, result) => {
            let MoveInspection::Record { token, check, .. } = &mut state.move_inspection else {
                return Task::none();
            };
            if Arc::ptr_eq(token, &request) && matches!(check, MoveCheck::Checking) {
                *check = MoveCheck::Checked(result);
                // A repeat check must reject both queued clicks and old results.
                *token = Arc::new(());
                return reset_move_scroll();
            }
        }
        JobMessage::Persisted(job_id) => {
            if let Some(pending) = &mut state.pending_operation {
                if pending.job_id == job_id {
                    pending.persisted = true;
                    return process_pending_operation(state);
                }
            }
            // Canceled before it was stored: storing it recorded it as queued, so record the
            // cancellation again or it would be offered for resuming after a restart.
            if state
                .jobs
                .iter()
                .any(|job| job.id == job_id && job.state == JobState::Canceled)
            {
                app_runtime().cancel_job(&job_id);
            }
        }
        JobMessage::Pause(job_id) => {
            app_runtime().pause_job(&job_id);
            // Stop starting new files right away, not only once the runtime reports the state.
            set_job_state_if(state, &job_id, JobState::Running, JobState::Paused);
        }
        JobMessage::Resume(job_id) => {
            app_runtime().resume_job(&job_id);
            set_job_state_if(state, &job_id, JobState::Paused, JobState::Running);
            let resumes_this_session = state
                .pending_operation
                .as_ref()
                .is_some_and(|pending| pending.job_id == job_id);
            if resumes_this_session || restore_pending_operation(state, &job_id) {
                return process_pending_operation(state);
            }
        }
        JobMessage::Cancel(job_id) => cancel_job_state(state, &job_id),
        JobMessage::Retry(job_id) => {
            let failed_in_this_session = state
                .pending_operation
                .as_ref()
                .is_some_and(|pending| pending.job_id == job_id);
            if failed_in_this_session {
                return resolve_failed_items(state, &job_id, true);
            }
            // A job interrupted in an earlier session: resume it from the job store.
            dismiss_job_decisions(state, &job_id);
            app_runtime().resume_job(&job_id);
            if restore_pending_operation(state, &job_id) {
                if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
                    job.state = JobState::Running;
                }
                return process_pending_operation(state);
            }
        }
        JobMessage::RuntimeProgress(job_id, progress) => {
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                job.progress.bytes_completed = progress.bytes_completed;
                job.progress.bytes_total = progress.bytes_total;
                update_job_speed(job);
            }
        }
        JobMessage::RuntimeState(job_id, job_state) => {
            // Files still finishing report Running, but the job waits for the user's decision.
            let awaits_decision = state
                .pending_operation
                .as_ref()
                .is_some_and(|pending| pending.job_id == job_id && !pending.failed.is_empty());
            if awaits_decision && job_state == JobState::Running {
                return Task::none();
            }
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                job.state = job_state.clone();
                if !matches!(job_state, JobState::Running) {
                    reset_job_speed(job);
                }
            }
        }
    }

    Task::none()
}

fn set_job_state_if(state: &mut AppState, job_id: &JobId, from: JobState, to: JobState) {
    if let Some(job) = state
        .jobs
        .iter_mut()
        .find(|job| job.id == *job_id && job.state == from)
    {
        job.state = to;
    }
}

/// Restores the pending operation of a persisted job unless another operation is running.
fn restore_pending_operation(state: &mut AppState, job_id: &JobId) -> bool {
    if state.pending_operation.is_some() {
        return false;
    }
    let Ok(Some((items, current_index, is_move, skipped))) =
        app_runtime().restore_pending_operation(job_id)
    else {
        return false;
    };
    let max_in_flight = super::file_ops::max_concurrent_transfers_for_items(&items);
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        items,
        is_move,
        Some(PendingUndoAction::RecordTransfer),
        max_in_flight,
    );
    pending.current_index = current_index;
    pending.skipped = skipped;
    // Restored from the job store, so it is already persisted.
    pending.persisted = true;
    state.pending_operation = Some(pending);
    true
}

#[test]
fn move_inspection_rejects_late_pages_even_after_reopening() {
    use JobMessage::*;
    let mut state = AppState::default();
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let start = |state: &mut AppState| {
        let _ = handle(state, InspectMoves);
        let MoveInspection::Loading(token) = &state.move_inspection else {
            panic!()
        };
        token.clone()
    };
    let old = start(&mut state);
    let _ = handle(&mut state, CloseMoves);
    let current = start(&mut state);
    assert_eq!(handle(&mut state, MoveLoaded(old, Ok(None))).units(), 0);
    assert!(matches!(state.move_inspection, MoveInspection::Loading(_)));
    let _ = handle(&mut state, MoveLoaded(current, Err(())));
    assert!(matches!(state.move_inspection, MoveInspection::Unavailable));
    let refreshed = start(&mut state);
    assert_eq!(
        handle(&mut state, MoveLoaded(refreshed, Ok(None))).units(),
        1
    );
    assert!(matches!(state.move_inspection, MoveInspection::Empty));
    let load = |state: &mut AppState| {
        let token = start(state);
        let record = crate::state::MoveRecord {
            original: "source".into(),
            recovery: "saved".into(),
            has_next: false,
            selected: iris_jobstore::repository::MoveRecovery {
                recovery_id: "same".into(),
                original_path: "private".into(),
                retained_path: "saved".into(),
                volume: 1,
                original_parent: 2,
                recovery_parent: 3,
                source: 4,
            },
        };
        assert_eq!(
            handle(state, MoveLoaded(token.clone(), Ok(Some(Arc::new(record))))).units(),
            1
        );
        token
    };
    let first = load(&mut state);
    assert_eq!(handle(&mut state, CheckMove(first.clone())).units(), 1);
    let second = load(&mut state);
    assert_eq!(handle(&mut state, CheckMove(first.clone())).units(), 0);
    assert_eq!(handle(&mut state, CheckMove(second.clone())).units(), 1);
    assert_eq!(handle(&mut state, CheckMove(second.clone())).units(), 0);
    assert_eq!(handle(&mut state, MoveChecked(first, None)).units(), 0);
    use iris_transfer::move_recovery::VerifiedLocation::Original;
    assert_eq!(
        handle(&mut state, MoveChecked(second.clone(), Some(Original))).units(),
        1
    );
    let MoveInspection::Record {
        check: MoveCheck::Checked(Some(Original)),
        token,
        ..
    } = &state.move_inspection
    else {
        panic!()
    };
    let retry = token.clone();
    assert_eq!(handle(&mut state, CheckMove(second.clone())).units(), 0);
    assert_eq!(handle(&mut state, CheckMove(retry.clone())).units(), 1);
    assert_eq!(handle(&mut state, MoveChecked(second, None)).units(), 0);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert_eq!(handle(&mut state, MoveChecked(retry, None)).units(), 0);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
}
