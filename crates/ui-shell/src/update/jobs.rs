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

fn load_move(state: &mut AppState, after: Option<String>) -> Task<Message> {
    let request = Arc::new(());
    state.move_inspection = MoveInspection::Loading(request.clone());
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || app_runtime().move_record_after(after.as_deref()))
                .await
                .unwrap_or(Err(()))
        },
        move |result| JobMessage::MoveLoaded(request.clone(), result).into(),
    )
}

pub fn handle(state: &mut AppState, message: JobMessage) -> Task<Message> {
    match message {
        JobMessage::InspectMoves | JobMessage::CloseMoves => {
            if matches!(state.move_inspection, MoveInspection::Record { .. }) {
                return Task::none();
            }
            if matches!(message, JobMessage::CloseMoves) {
                state.move_inspection = MoveInspection::Closed;
            } else if state.sidebar_visible
                && state.sidebar_jobs_visible
                && !matches!(state.move_inspection, MoveInspection::Loading(_))
            {
                return load_move(state, None);
            }
        }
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
        JobMessage::SelectedMove(request, action) => {
            use crate::messages::MoveAction::*;
            use iris_transfer::move_recovery::VerifiedLocation::Retained;
            let MoveInspection::Record {
                record,
                token,
                check,
            } = &mut state.move_inspection
            else {
                return Task::none();
            };
            if !Arc::ptr_eq(token, &request) {
                return Task::none();
            }
            // Rotate on every transition, including dispatch, cancellation and completion.
            let next = Arc::new(());
            match action {
                RestoreFinished(ok) if matches!(check, MoveCheck::Restoring) => {
                    *check = MoveCheck::Outcome(ok)
                }
                Checked(result) if matches!(check, MoveCheck::Checking) => {
                    *check = MoveCheck::Checked(result)
                }
                _ if !state.sidebar_visible
                    || !state.sidebar_jobs_visible
                    || matches!(check, MoveCheck::Restoring) =>
                {
                    return Task::none()
                }
                Close => {
                    state.move_inspection = MoveInspection::Closed;
                    return Task::none();
                }
                Refresh => return load_move(state, None),
                Next if record.has_next => {
                    let after = record.selected.recovery_id.clone();
                    return load_move(state, Some(after));
                }
                AskRestore if matches!(check, MoveCheck::Checked(Some(Retained))) => {
                    *check = MoveCheck::Confirming
                }
                CancelRestore if matches!(check, MoveCheck::Confirming) => {
                    *check = MoveCheck::Checked(Some(Retained))
                }
                ConfirmRestore if matches!(check, MoveCheck::Confirming) => {
                    *check = MoveCheck::Restoring;
                    *token = next.clone();
                    let record = record.clone();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                app_runtime().restore_move(&record.selected)
                            })
                            .await
                            .unwrap_or(false)
                        },
                        move |ok| {
                            JobMessage::SelectedMove(next.clone(), RestoreFinished(ok)).into()
                        },
                    );
                }
                Check if !matches!(check, MoveCheck::Checking | MoveCheck::Confirming) => {
                    *check = MoveCheck::Checking;
                    *token = next.clone();
                    let record = record.clone();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                app_runtime().check_move(&record.selected)
                            })
                            .await
                            .unwrap_or(None)
                        },
                        move |result| {
                            JobMessage::SelectedMove(next.clone(), Checked(result)).into()
                        },
                    );
                }
                _ => return Task::none(),
            }
            *token = next;
            return reset_move_scroll();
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
fn move_inspection_binds_checks_and_restore_to_one_selection_and_attempt() {
    use JobMessage::*;
    let mut state = AppState::default();
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    use crate::messages::MoveAction::*;
    use iris_transfer::move_recovery::VerifiedLocation::{Original, Retained};
    let start = |state: &mut AppState| {
        let action = match &state.move_inspection {
            MoveInspection::Record { token, .. } => SelectedMove(token.clone(), Refresh),
            _ => InspectMoves,
        };
        let _ = handle(state, action);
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
    // Drop tasks without polling; inject replies with the actual dispatch tokens.
    let token = |state: &AppState| {
        let MoveInspection::Record { token, .. } = &state.move_inspection else {
            panic!()
        };
        token.clone()
    };
    let send = |state: &mut AppState, action| {
        let request = token(state);
        assert_eq!(
            handle(state, SelectedMove(request.clone(), action)).units(),
            1
        );
        assert!(!Arc::ptr_eq(&request, &token(state)));
        request
    };
    let reject = |state: &mut AppState, request, action| {
        let current = token(state);
        assert_eq!(handle(state, SelectedMove(request, action)).units(), 0);
        assert!(Arc::ptr_eq(&current, &token(state)));
    };
    let first = load(&mut state);
    send(&mut state, Check);
    let late = token(&state);
    load(&mut state);
    reject(&mut state, first, Check);
    send(&mut state, Check);
    reject(&mut state, late, Checked(Some(Retained)));
    let previous = send(&mut state, Checked(Some(Original)));
    let original = token(&state);
    reject(&mut state, original, AskRestore);
    send(&mut state, Check);
    reject(&mut state, previous, Checked(Some(Retained)));
    send(&mut state, Checked(Some(Retained)));
    send(&mut state, AskRestore);
    let stale = token(&state);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    load(&mut state);
    for success in [false, true] {
        send(&mut state, Check);
        send(&mut state, Checked(Some(Retained)));
        let asked = send(&mut state, AskRestore);
        let cancelled = send(&mut state, CancelRestore);
        reject(&mut state, asked, AskRestore);
        send(&mut state, AskRestore);
        reject(&mut state, stale.clone(), ConfirmRestore);
        reject(&mut state, cancelled, ConfirmRestore);
        let confirmed = send(&mut state, ConfirmRestore);
        reject(&mut state, confirmed, ConfirmRestore);
        let running = token(&state);
        for action in [Close, Refresh, Check, ConfirmRestore] {
            reject(&mut state, running.clone(), action);
        }
        let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
        send(&mut state, RestoreFinished(success));
        let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
        reject(&mut state, running, RestoreFinished(!success));
        let outcome = token(&state);
        reject(&mut state, outcome, AskRestore);
        assert!(
            matches!(state.move_inspection, MoveInspection::Record { check: MoveCheck::Outcome(ok), .. } if ok == success)
        );
    }
}
