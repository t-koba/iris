use super::*;
use crate::i18n::{tr, tr_with};
use crate::messages::JobMessage;
use iris_core_domain::types::transfer::JobId;

use crate::state::{MoveCheck, MoveInspection, NotificationAction, NotificationSeverity};
use std::sync::Arc;

fn reset_move_scroll() -> Task<Message> {
    iced::widget::operation::scroll_to(
        crate::app::ids::move_inspector_scroll_id(),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: 0.0 },
    )
}

fn inspector_visible(state: &AppState) -> bool {
    state.sidebar_visible
        && state.sidebar_jobs_visible
        && (!state.responsive_sidebar_dismissed
            || crate::app::resolved_layout::ResolvedLayout::resolve(state).sidebar_inline)
}

fn load_move(state: &mut AppState, after: Option<String>) -> Task<Message> {
    let drain = state.move_flush_required;
    let request = Arc::new(());
    state.move_inspection = MoveInspection::Loading(request.clone());
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                app_runtime().move_record_after(after.as_deref(), drain)
            })
            .await
            .unwrap_or(Err(()))
        },
        move |result| JobMessage::MoveLoaded(request.clone(), result).into(),
    )
}

/// Runtime the move-record Check/Confirm Tasks run against. Production always
/// resolves the process-global runtime; tests can bind an isolated store with
/// `crate::runtime::with_test_jobs_runtime` for the synchronous `handle`
/// dispatch. The runtime is resolved once per dispatch and captured in the
/// returned `Task`, so polling needs no override.
fn jobs_runtime() -> Arc<crate::runtime::AppRuntime> {
    #[cfg(test)]
    if let Some(runtime) = crate::runtime::test_jobs_runtime() {
        return runtime;
    }
    app_runtime().clone()
}

pub fn handle(state: &mut AppState, message: JobMessage) -> Task<Message> {
    match message {
        JobMessage::InspectMoves | JobMessage::CloseMoves => {
            if matches!(state.move_inspection, MoveInspection::Record { .. }) {
                return Task::none();
            }
            if matches!(message, JobMessage::CloseMoves) {
                state.move_inspection = MoveInspection::Closed;
            } else if inspector_visible(state)
                && !matches!(state.move_inspection, MoveInspection::Loading(_))
            {
                return load_move(state, None);
            }
        }
        JobMessage::MoveLoaded(request, result) => {
            if matches!(&state.move_inspection, MoveInspection::Loading(current) if Arc::ptr_eq(current, &request))
            {
                if result.is_ok() {
                    state.move_flush_required = false;
                }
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
            use crate::messages::MoveOperation::{ClearRecord, DiscardRetained};
            let visible = inspector_visible(state);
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
                Finished(op, ok) if matches!(check, MoveCheck::Running(active) if *active == op) => {
                    state.move_flush_required = (op == ClearRecord || op == DiscardRetained) && !ok;
                    *check = MoveCheck::Outcome(op, ok)
                }
                Checked(result) if matches!(check, MoveCheck::Checking) => {
                    *check = MoveCheck::Checked(result)
                }
                _ if !visible || matches!(check, MoveCheck::Running(_)) => return Task::none(),
                Close => {
                    state.move_inspection = MoveInspection::Closed;
                    return Task::none();
                }
                Refresh => return load_move(state, None),
                _ if matches!(check, MoveCheck::Outcome(ClearRecord, _)) => return Task::none(),
                Next if record.has_next => {
                    let after = record.selected.recovery_id.clone();
                    return load_move(state, Some(after));
                }
                Ask(op)
                    if matches!(check, MoveCheck::Checked(Some(at)) if *at == op.location())
                        || (op == DiscardRetained && matches!(check, MoveCheck::Checked(None))) =>
                {
                    *check = MoveCheck::Confirming(op)
                }
                CancelPrompt => {
                    let MoveCheck::Confirming(op) = check else {
                        return Task::none();
                    };
                    // DiscardRetained may originate from Checked(None); never
                    // claim Retained without a fresh check.
                    *check = if *op == DiscardRetained {
                        MoveCheck::Checked(None)
                    } else {
                        MoveCheck::Checked(Some(op.location()))
                    }
                }
                Confirm(op) if matches!(check, MoveCheck::Confirming(active) if *active == op) => {
                    *check = MoveCheck::Running(op);
                    *token = next.clone();
                    let record = record.clone();
                    let runtime = jobs_runtime();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                runtime.execute_move_recovery(op, &record.selected)
                            })
                            .await
                            .unwrap_or(false)
                        },
                        move |ok| JobMessage::SelectedMove(next.clone(), Finished(op, ok)).into(),
                    );
                }
                Check if !matches!(check, MoveCheck::Checking | MoveCheck::Confirming(_)) => {
                    *check = MoveCheck::Checking;
                    *token = next.clone();
                    let record = record.clone();
                    let runtime = jobs_runtime();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                runtime.check_move(&record.selected)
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
            return apply_persisted_job(state, &job_id);
        }
        JobMessage::RetainedReplacementPersisted {
            job_id,
            supersedes,
            persisted_ok,
        } => {
            // The durable cancel already ran in the confirm path's blocking
            // persist task; only the UI-side remainder runs here, and only
            // when the replacement is actually stored. A failed persist with a
            // superseded job restores the stashed live failed operation instead
            // of starting the replacement, so Retry(old) keeps working even
            // when the old job existed only in memory.
            if persisted_ok {
                // Only the owning replacement consumes the backup; a stale
                // delayed success for an older replacement leaves a newer
                // retry's backup untouched.
                let _ = take_retained_retry_backup_for(state, &job_id);
                if let Some(old) = supersedes.as_ref() {
                    if *old != job_id {
                        supersede_retained_job(state, old);
                    }
                }
                return apply_persisted_job(state, &job_id);
            }
            if let Some(old) = supersedes.as_ref() {
                if *old != job_id {
                    // Ownership: restore only while the replacement still
                    // owns the live pending slot (mirrors apply_persisted_job).
                    // If it was canceled or replaced meanwhile, this late
                    // failure must not overwrite the newer operation.
                    let still_owns = state
                        .pending_operation
                        .as_ref()
                        .is_some_and(|pending| pending.job_id == job_id);
                    if !still_owns {
                        // Only the owning replacement consumes the backup; a
                        // stale failure for another replacement leaves the
                        // current retry's backup untouched.
                        let _ = take_retained_retry_backup_for(state, &job_id);
                        return Task::none();
                    }
                    if let Some(saved) = take_retained_retry_backup_for(state, &job_id) {
                        if saved.job_id == *old {
                            state.pending_operation = Some(*saved);
                            if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
                                job.state = JobState::Failed;
                                reset_job_speed(job);
                            }
                            #[cfg(windows)]
                            app_runtime().remove_retained_move_proposal(&job_id);
                            state.add_notification(
                                NotificationSeverity::Error,
                                tr("retained-move-replacement-not-saved-title"),
                                tr("retained-move-replacement-not-saved-body"),
                                vec![NotificationAction::Dismiss],
                            );
                            return Task::none();
                        }
                        // Stale backup (saved job_id mismatch): dropped with the
                        // take above, never resurrected. Fall through to the
                        // plain persist-failure behavior below.
                    }
                    // No (matching) backup: the old job was never in memory
                    // here, or the backup belongs to a newer replacement, so
                    // keep the previous behavior and still start the
                    // replacement, exactly as a plain persist failure does.
                }
            }
            return apply_persisted_job(state, &job_id);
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
                // A restored retained job must never resume as an ordinary
                // transfer: Retry routes to fresh consent instead.
                if state
                    .pending_operation
                    .as_ref()
                    .is_some_and(|pending| pending.job_id == job_id && pending.retained_move)
                {
                    return retry_retained_in_session(state, &job_id);
                }
                return resolve_failed_items(state, &job_id, true);
            }
            // A job interrupted in an earlier session: resume it from the job store.
            // Peek before mutating so a retained job reuses this restore for fresh
            // consent instead of a second lookup.
            let restored = app_runtime()
                .restore_pending_operation(&job_id)
                .unwrap_or_default();
            let Some((items, current_index, is_move, skipped, retained_move)) = restored else {
                dismiss_job_decisions(state, &job_id);
                app_runtime().resume_job(&job_id);
                return Task::none();
            };
            if retained_move {
                return retry_retained_restored(state, &job_id, items, current_index, skipped);
            }
            // Non-retained: install the peeked restore without a second lookup.
            dismiss_job_decisions(state, &job_id);
            app_runtime().resume_job(&job_id);
            if state.pending_operation.is_some() {
                return Task::none();
            }
            if install_restored_pending_operation(
                state,
                &job_id,
                items,
                current_index,
                is_move,
                skipped,
            ) {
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

/// Takes the stashed superseded operation only when it was stashed by `job_id`.
/// A foreign (stale or newer) backup is left untouched so a delayed callback
/// for another replacement cannot consume it.
fn take_retained_retry_backup_for(
    state: &mut AppState,
    job_id: &JobId,
) -> Option<Box<PendingFileOperation>> {
    if state
        .retained_retry_backup
        .as_ref()
        .is_some_and(|backup| backup.replacement_job_id == *job_id)
    {
        state
            .retained_retry_backup
            .take()
            .map(|backup| backup.saved)
    } else {
        None
    }
}

/// Marks a stored job's pending operation persisted and starts its transfers.
/// A cancellation that landed before the store write is re-recorded, or the
/// queued store entry would be offered for resuming after a restart.
fn apply_persisted_job(state: &mut AppState, job_id: &JobId) -> Task<Message> {
    if let Some(pending) = &mut state.pending_operation {
        if pending.job_id == *job_id {
            pending.persisted = true;
            return process_pending_operation(state);
        }
    }
    // Canceled before it was stored: storing it recorded it as queued, so record the
    // cancellation again or it would be offered for resuming after a restart.
    if state
        .jobs
        .iter()
        .any(|job| job.id == *job_id && job.state == JobState::Canceled)
    {
        app_runtime().cancel_job(job_id);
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
    let Ok(Some((items, current_index, is_move, skipped, retained_move))) =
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
    pending.retained_move = retained_move;
    // Restored from the job store, so it is already persisted.
    pending.persisted = true;
    state.pending_operation = Some(pending);
    true
}

/// Installs an already-restored earlier-session job without a second store lookup.
fn install_restored_pending_operation(
    state: &mut AppState,
    job_id: &JobId,
    items: Vec<crate::state::PendingFileItem>,
    current_index: usize,
    is_move: bool,
    skipped: std::collections::BTreeSet<usize>,
) -> bool {
    if state.pending_operation.is_some() {
        return false;
    }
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

/// Fresh-consent entry for a retained Retry: Windows re-prompts, other platforms
/// (or an ineligible item) fail closed with an unavailable notification and no
/// writes. Never starts an ordinary transfer for a retained job.
fn retry_retained_fresh_consent(
    state: &mut AppState,
    items: Vec<crate::state::PendingFileItem>,
    undo_action: Option<PendingUndoAction>,
    supersedes: Option<JobId>,
) -> Task<Message> {
    if items.is_empty() {
        state.add_notification(
            NotificationSeverity::Error,
            tr("retained-move-unavailable-title"),
            tr_with(
                "retained-move-unavailable-body",
                &[("error", tr("retained-move-expired").into())],
            ),
            vec![NotificationAction::Dismiss],
        );
        return Task::none();
    }
    #[cfg(windows)]
    {
        if let Some(task) =
            super::file_ops::try_start_retained_move(state, &items, true, &undo_action, supersedes)
        {
            return task;
        }
    }
    #[cfg(not(windows))]
    {
        let _ = undo_action;
        let _ = supersedes;
    }
    state.add_notification(
        NotificationSeverity::Error,
        tr("retained-move-unavailable-title"),
        tr_with(
            "retained-move-unavailable-body",
            &[("error", tr("retained-move-expired").into())],
        ),
        vec![NotificationAction::Dismiss],
    );
    Task::none()
}

/// A retained Retry must not disturb the retryable old job when the fresh
/// prompt cannot start: another operation owns the lifecycle (a different
/// pending job), a retained prompt is already preparing, or a retained dialog
/// is already open.
fn retained_retry_busy(state: &AppState, job_id: &JobId) -> bool {
    if state
        .pending_operation
        .as_ref()
        .is_some_and(|pending| pending.job_id != *job_id)
    {
        return true;
    }
    // Mirrors the retained guard in
    // `update/file_ops/pending_ops.rs::start_pending_file_operation_with_undo_action`:
    // one retained prompt owns the next job identity until it resolves.
    #[cfg(windows)]
    if state.retained_move_preparing.is_some()
        || matches!(
            &state.active_dialog,
            Some(crate::state::DialogState::RetainedMoveConfirm { .. })
        )
    {
        return true;
    }
    false
}

fn notify_operation_busy(state: &mut AppState) {
    state.add_notification(
        NotificationSeverity::Warning,
        tr("notification-operation-busy-title"),
        tr("notification-operation-busy-message"),
        vec![],
    );
}

/// UI-side remainder of superseding a retained job once its replacement is
/// durably stored: dismiss its decisions and mark the Jobs entry canceled so a
/// restart cannot resurrect it as an ordinary transfer. The persisted-job
/// cancellation itself runs earlier, inside the confirm path's blocking persist
/// task strictly after the replacement is stored, so a crash before the store
/// write cannot lose both jobs. Only the retained-replacement persist handler
/// calls this; Retry itself never cancels.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn supersede_retained_job(state: &mut AppState, old_job_id: &JobId) {
    dismiss_job_decisions(state, old_job_id);
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == *old_job_id) {
        job.state = JobState::Canceled;
        reset_job_speed(job);
    }
}

/// Retained Retry for a failed job from this session: ask for fresh consent
/// for the failed items. The old failed pending stays installed while the
/// fresh prompt is prepared and shown, so dismissing the prompt or a
/// preparation failure leaves the job retryable; confirming replaces it.
fn retry_retained_in_session(state: &mut AppState, job_id: &JobId) -> Task<Message> {
    if retained_retry_busy(state, job_id) {
        notify_operation_busy(state);
        return Task::none();
    }
    let (items, undo_action) = match state
        .pending_operation
        .as_ref()
        .filter(|pending| pending.job_id == *job_id)
    {
        Some(pending) => {
            let mut failed = pending.failed.clone();
            failed.sort_unstable();
            let items = failed
                .iter()
                .filter_map(|index| pending.items.get(*index).cloned())
                .collect::<Vec<_>>();
            (items, pending.undo_action.clone())
        }
        None => return Task::none(),
    };
    retry_retained_fresh_consent(state, items, undo_action, Some(job_id.clone()))
}

/// Retained Retry for a job from an earlier session: ask for fresh consent
/// for the remaining items. The old persisted job stays retryable until
/// consent confirms and supersedes it.
fn retry_retained_restored(
    state: &mut AppState,
    job_id: &JobId,
    items: Vec<crate::state::PendingFileItem>,
    current_index: usize,
    skipped: std::collections::BTreeSet<usize>,
) -> Task<Message> {
    if retained_retry_busy(state, job_id) {
        notify_operation_busy(state);
        return Task::none();
    }
    let remaining = items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| *index >= current_index && !skipped.contains(index))
        .map(|(_, item)| item)
        .collect::<Vec<_>>();
    let undo_action = Some(PendingUndoAction::RecordTransfer);
    // Earlier-session Retry never owns the live pending operation; a different
    // job may be running, and the fresh prompt refuses to start over it.
    retry_retained_fresh_consent(state, remaining, undo_action, Some(job_id.clone()))
}

#[test]
fn move_inspection_binds_checks_and_operations_to_one_selection_and_attempt() {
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
            has_next: true,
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
    use crate::messages::MoveOperation::{ClearRecord, DiscardRetained, Restore};
    let original = token(&state);
    reject(&mut state, original.clone(), Ask(Restore));
    reject(&mut state, original, Ask(DiscardRetained));
    send(&mut state, Ask(ClearRecord));
    let hidden_prompt = token(&state);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleVisibility);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleVisibility);
    load(&mut state);
    reject(&mut state, hidden_prompt, Confirm(ClearRecord));
    send(&mut state, Check);
    reject(&mut state, previous, Checked(Some(Retained)));
    let checking = token(&state);
    reject(&mut state, checking, Ask(DiscardRetained));
    send(&mut state, Checked(None));
    let unverified = token(&state);
    reject(&mut state, unverified.clone(), Ask(Restore));
    reject(&mut state, unverified.clone(), Ask(ClearRecord));
    // Discard stays offered when nothing verifies: the recovery copy may
    // already be gone, and discard re-verifies before removing the record.
    send(&mut state, Ask(DiscardRetained));
    assert!(matches!(
        state.move_inspection,
        MoveInspection::Record {
            check: MoveCheck::Confirming(DiscardRetained),
            ..
        }
    ));
    send(&mut state, CancelPrompt);
    assert!(matches!(
        state.move_inspection,
        MoveInspection::Record {
            check: MoveCheck::Checked(None),
            ..
        }
    ));
    send(&mut state, Check);
    send(&mut state, Checked(Some(Retained)));
    let retained = token(&state);
    reject(&mut state, retained, Ask(ClearRecord));
    send(&mut state, Ask(Restore));
    let stale = token(&state);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    load(&mut state);
    let unchecked = token(&state);
    reject(&mut state, unchecked.clone(), Ask(Restore));
    reject(&mut state, unchecked.clone(), Ask(ClearRecord));
    reject(&mut state, unchecked, Ask(DiscardRetained));
    for (op, other, at) in [
        (Restore, ClearRecord, Retained),
        (ClearRecord, Restore, Original),
        (DiscardRetained, ClearRecord, Retained),
        (ClearRecord, DiscardRetained, Original),
    ] {
        for success in [false, true] {
            send(&mut state, Check);
            send(&mut state, Checked(Some(at)));
            let checked = token(&state);
            reject(&mut state, checked, Ask(other));
            let asked = send(&mut state, Ask(op));
            let cancelled = send(&mut state, CancelPrompt);
            reject(&mut state, asked, Ask(op));
            send(&mut state, Ask(op));
            reject(&mut state, stale.clone(), Confirm(op));
            reject(&mut state, cancelled, Confirm(op));
            let prompt = token(&state);
            reject(&mut state, prompt.clone(), Confirm(other));
            // Restore and DiscardRetained share the Retained gate: neither may
            // confirm the other's attempt.
            let sibling = match op {
                Restore => Some(DiscardRetained),
                DiscardRetained => Some(Restore),
                ClearRecord => None,
            };
            if let Some(sib) = sibling {
                reject(&mut state, prompt, Confirm(sib));
            }
            let confirmed = send(&mut state, Confirm(op));
            reject(&mut state, confirmed, Confirm(op));
            let running = token(&state);
            for action in [
                Close,
                Refresh,
                Next,
                Check,
                Confirm(op),
                Finished(other, true),
            ] {
                reject(&mut state, running.clone(), action);
            }
            if let Some(sib) = sibling {
                reject(&mut state, running.clone(), Finished(sib, true));
            }
            let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
            send(&mut state, Finished(op, success));
            let hidden = token(&state);
            let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
            reject(&mut state, hidden, Refresh);
            reject(&mut state, running, Finished(op, !success));
            let outcome = token(&state);
            reject(&mut state, outcome.clone(), Ask(op));
            assert!(
                matches!(state.move_inspection, MoveInspection::Record { check: MoveCheck::Outcome(done, ok), .. } if done == op && ok == success)
            );
            assert_eq!(
                state.move_flush_required,
                (op == ClearRecord || op == DiscardRetained) && !success
            );
            if op == ClearRecord || op == DiscardRetained {
                if op == ClearRecord {
                    reject(&mut state, outcome.clone(), Check);
                    reject(&mut state, outcome, Next);
                }
                if !success {
                    let abandoned = start(&mut state);
                    let _ = handle(&mut state, CloseMoves);
                    let retry = start(&mut state);
                    let _ = handle(&mut state, MoveLoaded(abandoned, Ok(None)));
                    let _ = handle(&mut state, MoveLoaded(retry, Err(())));
                    assert!(state.move_flush_required);
                }
                let fresh = load(&mut state);
                assert!(!state.move_flush_required);
                reject(&mut state, fresh, Ask(op));
            }
        }
    }
}

#[test]
fn retained_retry_in_session_preserves_pending_and_notifies_unavailable() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_100);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    state.pending_operation = Some(pending);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    // The live failed operation stays installed while the fresh prompt is
    // prepared and shown, so a second Retry still finds failed retained items
    // instead of falling back to the unrestorable restored path.
    let pending = state
        .pending_operation
        .as_ref()
        .expect("retained Retry keeps the live failed operation");
    assert_eq!(pending.job_id, job_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    // Deferred supersede: Retry never cancels the old job; it stays Failed
    // and retryable until fresh consent confirms.
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "retained Retry without a live proposal notifies instead of writing"
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the Retry decision stays until fresh consent confirms"
    );
}

#[test]
fn retained_retry_restored_routes_to_unavailable_on_linux() {
    use crate::state::{JobDisplayInfo, PendingFileItem};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"retained payload").unwrap();
    let job_id = JobId(9_800_200);
    let item = PendingFileItem {
        source: crate::test_support::local_entry(source.to_str().unwrap(), false).object_ref,
        destination_path: destination.to_str().unwrap().to_owned(),
        installed_path: None,
        undoable: true,
    };
    // Seed the earlier-session persisted job as retained.
    app_runtime()
        .persist_pending_job(
            &job_id,
            "retained move",
            std::slice::from_ref(&item),
            true,
            true,
        )
        .unwrap();

    let mut state = AppState::default();
    assert!(state.pending_operation.is_none());
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state.pending_operation.is_none(),
        "retained restored Retry must not resume the ordinary transfer path"
    );
    // Deferred supersede: the old job is not canceled at Retry time; it stays
    // Failed and retryable (cancel_job is runtime-side and unobservable here).
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "Linux retained Retry notifies unavailable without writes"
    );
    // Cleanup the seeded persisted job; Retry left it untouched.
    app_runtime().cancel_job(&job_id);
}

#[test]
fn retained_retry_restored_busy_with_running_operation_preserves_job() {
    use crate::state::{JobDisplayInfo, PendingFileItem};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"retained payload").unwrap();
    let job_id = JobId(9_800_300);
    let running_id = JobId(9_800_301);
    let item = PendingFileItem {
        source: crate::test_support::local_entry(source.to_str().unwrap(), false).object_ref,
        destination_path: destination.to_str().unwrap().to_owned(),
        installed_path: None,
        undoable: true,
    };
    // Seed the earlier-session persisted job as retained.
    app_runtime()
        .persist_pending_job(
            &job_id,
            "retained move",
            std::slice::from_ref(&item),
            true,
            true,
        )
        .unwrap();

    let mut state = AppState::default();
    // Another operation owns the lifecycle.
    let mut running = crate::state::PendingFileOperation::new(
        running_id.clone(),
        vec![item],
        false,
        Some(crate::state::PendingUndoAction::RecordTransfer),
        1,
    );
    running.persisted = true;
    state.pending_operation = Some(running);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("notification-operation-busy-title")),
        "busy retained Retry warns instead of starting consent"
    );
    assert!(
        !state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "busy Retry returns before fresh consent"
    );
    // Everything untouched: the running operation, the old job state and its
    // Retry decision.
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.job_id == running_id),
        "the running operation is preserved"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the Retry decision is preserved while busy"
    );
    // Cleanup the seeded persisted job; Retry left it untouched.
    app_runtime().cancel_job(&job_id);
}

#[cfg(windows)]
#[test]
fn retained_retry_in_session_busy_while_preparing_preserves_pending() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_400);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    state.pending_operation = Some(pending);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    // A retained prompt is already preparing: the fresh prompt cannot start.
    state.retained_move_preparing = Some(JobId(9_800_401));

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("notification-operation-busy-title")),
        "busy retained Retry warns instead of clearing the operation"
    );
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.job_id == job_id),
        "the live operation is preserved while busy"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );
    state.retained_move_preparing = None;
}

#[test]
fn supersede_retained_job_marks_old_job_canceled_and_dismisses_decisions() {
    use crate::state::JobDisplayInfo;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_500);
    let mut speed_samples = std::collections::VecDeque::new();
    speed_samples.push_back((std::time::Instant::now(), 1024));
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples,
        speed_bps: Some(1.0),
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    // UI-side remainder only: the durable cancellation runs in the confirm
    // path's blocking persist task strictly after the replacement is stored,
    // which unit tests cannot observe, so only the Jobs entry, its speed and
    // the dismissed decisions are asserted here.
    supersede_retained_job(&mut state, &job_id);

    let entry = state
        .jobs
        .iter()
        .find(|job| job.id == job_id)
        .expect("superseded job entry");
    assert_eq!(entry.state, JobState::Canceled);
    assert!(
        entry.speed_samples.is_empty() && entry.speed_bps.is_none(),
        "the superseded entry stops reporting speed"
    );
    assert!(
        !state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the superseded decision is dismissed"
    );
}

#[test]
fn retained_replacement_persisted_supersedes_only_after_successful_persist() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    fn seed() -> (AppState, JobId, JobId) {
        let mut state = AppState::default();
        let old_id = JobId(9_800_600);
        let new_id = JobId(9_800_601);
        let item = PendingFileItem {
            source: local_entry("/src/retained.txt", false).object_ref,
            destination_path: "/dst/retained.txt".to_owned(),
            installed_path: None,
            undoable: true,
        };
        let mut pending = PendingFileOperation::new(
            new_id.clone(),
            vec![item],
            true,
            Some(PendingUndoAction::RecordTransfer),
            1,
        );
        pending.retained_move = true;
        state.pending_operation = Some(pending);
        for (id, job_state) in [
            (old_id.clone(), JobState::Failed),
            (new_id.clone(), JobState::Running),
        ] {
            state.jobs.push(JobDisplayInfo {
                id,
                description: String::new(),
                state: job_state,
                progress: ProgressInfo {
                    bytes_completed: 0,
                    bytes_total: None,
                    files_completed: 0,
                    files_total: Some(1),
                },
                speed_samples: std::collections::VecDeque::new(),
                speed_bps: None,
            });
        }
        state.add_notification(
            NotificationSeverity::Error,
            "failed".to_string(),
            "failed".to_string(),
            vec![NotificationAction::Retry(old_id.clone())],
        );
        (state, new_id, old_id)
    }

    fn job_state_of(state: &AppState, job_id: &JobId) -> Option<JobState> {
        state
            .jobs
            .iter()
            .find(|job| job.id == *job_id)
            .map(|job| job.state.clone())
    }

    fn has_decision_for(state: &AppState, job_id: &JobId) -> bool {
        state.notifications.iter().any(|notice| {
            notice
                .actions
                .iter()
                .any(|action| action.job_id() == Some(job_id))
        })
    }

    // Successful persist: the old job is superseded and the replacement's
    // pending operation is processed exactly as the plain Persisted arm does.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: true,
        },
    );
    assert_eq!(job_state_of(&state, &old_id), Some(JobState::Canceled));
    assert!(
        !has_decision_for(&state, &old_id),
        "the superseded decision is dismissed"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert!(pending.persisted, "the replacement is marked persisted");
    assert!(
        pending.conflict_check_pending,
        "the replacement's pending operation is processed as the Persisted arm does"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);

    // Failed persist without a backup (the old job was never in memory here):
    // the old job stays retryable, while the replacement's pending operation
    // is still processed as a plain persist failure does.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );
    assert_eq!(
        job_state_of(&state, &old_id),
        Some(JobState::Failed),
        "a failed persist must not supersede the old job"
    );
    assert!(
        has_decision_for(&state, &old_id),
        "the old job stays retryable after a failed persist"
    );
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.persisted),
        "the replacement still continues after a failed persist"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);

    // No superseded job: only the replacement's pending operation is processed.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: None,
            persisted_ok: true,
        },
    );
    assert_eq!(job_state_of(&state, &old_id), Some(JobState::Failed));
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.persisted),
        "the replacement is marked persisted without a superseded job"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[cfg(test)]
fn stash_retained_retry_backup(
    state: &mut AppState,
    replacement: &JobId,
    saved: PendingFileOperation,
) {
    state.retained_retry_backup = Some(crate::state::RetainedRetryBackup {
        replacement_job_id: replacement.clone(),
        saved: Box::new(saved),
    });
}

#[test]
fn retained_replacement_persist_success_clears_backup_and_starts_replacement() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_630);
    let new_id = JobId(9_800_631);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.persisted = true;
    old_pending.failed = vec![0];
    // Stashed by the confirm path before installing the replacement.
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    let mut replacement = PendingFileOperation::new(
        new_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    replacement.retained_move = true;
    state.pending_operation = Some(replacement);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(old_id.clone())],
    );

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: true,
        },
    );

    assert!(
        state.retained_retry_backup.is_none(),
        "a successful persist consumes the backup"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Canceled)
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert_eq!(pending.job_id, new_id);
    assert!(pending.persisted);
    assert!(
        pending.conflict_check_pending,
        "the replacement is processed as the Persisted arm does"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[test]
fn retained_replacement_persist_failure_restores_backup_and_retry_routes_to_fresh_consent() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_620);
    let new_id = JobId(9_800_621);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    // The live failed operation, in memory only: the confirm path stashes a
    // clone before installing the replacement pending operation.
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.persisted = true;
    old_pending.failed = vec![0];
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    let mut replacement = PendingFileOperation::new(
        new_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    replacement.retained_move = true;
    state.pending_operation = Some(replacement);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Running),
    ] {
        let mut speed_samples = std::collections::VecDeque::new();
        if id == new_id {
            speed_samples.push_back((std::time::Instant::now(), 1024));
        }
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples,
            speed_bps: Some(1.0),
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(old_id.clone())],
    );

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );

    // The backup is restored verbatim; the replacement never starts.
    assert!(
        state.retained_retry_backup.is_none(),
        "the failed persist consumes the backup"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("restored failed operation");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].destination_path, item.destination_path);
    assert_eq!(
        pending.items[0].source.display_path,
        item.source.display_path
    );
    let replacement_entry = state
        .jobs
        .iter()
        .find(|job| job.id == new_id)
        .expect("replacement job entry");
    assert_eq!(
        replacement_entry.state,
        JobState::Failed,
        "the unpersisted replacement must not stay Running"
    );
    assert!(
        replacement_entry.speed_samples.is_empty() && replacement_entry.speed_bps.is_none(),
        "the replacement entry stops reporting speed"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "the old job stays retryable"
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&old_id))),
        "the old Retry decision stays until fresh consent confirms"
    );
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-replacement-not-saved-title")),
        "a failed replacement persist notifies instead of starting"
    );

    // Retry(old) must route to the retained fresh-consent entry: the restored
    // pending stays installed and, on Linux, notifies unavailable without
    // writes (mirrors retained_retry_in_session_preserves_pending_and_notifies_unavailable).
    let _ = handle(&mut state, JobMessage::Retry(old_id.clone()));
    let pending = state
        .pending_operation
        .as_ref()
        .expect("retained Retry keeps the restored failed operation");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "retained Retry without a live proposal notifies instead of writing"
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&old_id))),
        "the Retry decision stays until fresh consent confirms"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[test]
fn retained_replacement_late_failure_does_not_overwrite_newer_operation() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_640);
    let new_id = JobId(9_800_641);
    let other_id = JobId(9_800_642);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.failed = vec![0];
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    // The replacement was canceled while its persist was pending, and a
    // different operation now owns the live slot.
    let other = PendingFileOperation::new(other_id.clone(), vec![item], false, None, 1);
    state.pending_operation = Some(other);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Canceled),
        (other_id.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );

    // The newer operation is untouched, the backup is dropped, and the
    // canceled replacement is not resurrected as Failed.
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(other_id.clone())
    );
    assert!(state.retained_retry_backup.is_none());
    let replacement = state.jobs.iter().find(|job| job.id == new_id).unwrap();
    assert_eq!(replacement.state, JobState::Canceled);
}

#[test]
fn retained_replacement_stale_success_leaves_newer_backup_untouched() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let a_old = JobId(9_800_660);
    let a_new = JobId(9_800_661);
    let b_old = JobId(9_800_662);
    let b_new = JobId(9_800_663);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut b_saved = PendingFileOperation::new(
        b_old.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_saved.retained_move = true;
    b_saved.persisted = true;
    b_saved.failed = vec![0];
    // Retry B stashed its backup and installed its replacement.
    stash_retained_retry_backup(&mut state, &b_new, b_saved);
    let mut b_pending = PendingFileOperation::new(
        b_new.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_pending.retained_move = true;
    state.pending_operation = Some(b_pending);
    for (id, job_state) in [
        (a_old.clone(), JobState::Failed),
        (a_new.clone(), JobState::Running),
        (b_old.clone(), JobState::Failed),
        (b_new.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }

    // A delayed success for the superseded retry A arrives after B stashed.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: a_new.clone(),
            supersedes: Some(a_old.clone()),
            persisted_ok: true,
        },
    );

    // B's backup survives with its tag and saved operation intact, and B's
    // replacement still owns the live slot.
    let backup = state
        .retained_retry_backup
        .as_ref()
        .expect("newer retry backup survives a stale success");
    assert_eq!(backup.replacement_job_id, b_new);
    assert_eq!(backup.saved.job_id, b_old);
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(b_new.clone())
    );
    app_runtime().cancel_job(&a_new);
    app_runtime().cancel_job(&a_old);
    app_runtime().cancel_job(&b_new);
    app_runtime().cancel_job(&b_old);
}

#[test]
fn retained_replacement_stale_failure_preserves_newer_backup_until_own_failure() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let a_old = JobId(9_800_670);
    let a_new = JobId(9_800_671);
    let b_old = JobId(9_800_672);
    let b_new = JobId(9_800_673);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut b_saved = PendingFileOperation::new(
        b_old.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_saved.retained_move = true;
    b_saved.persisted = true;
    b_saved.failed = vec![0];
    stash_retained_retry_backup(&mut state, &b_new, b_saved);
    let mut b_pending = PendingFileOperation::new(
        b_new.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_pending.retained_move = true;
    state.pending_operation = Some(b_pending);
    for (id, job_state) in [
        (b_old.clone(), JobState::Failed),
        (b_new.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(b_old.clone())],
    );

    // A delayed failure for the superseded retry A arrives while B owns the
    // live slot: B's backup must survive.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: a_new.clone(),
            supersedes: Some(a_old.clone()),
            persisted_ok: false,
        },
    );
    let backup = state
        .retained_retry_backup
        .as_ref()
        .expect("newer retry backup survives a stale failure");
    assert_eq!(backup.replacement_job_id, b_new);
    assert_eq!(backup.saved.job_id, b_old);
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(b_new.clone())
    );

    // B's own persist failure still restores B's superseded operation.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: b_new.clone(),
            supersedes: Some(b_old.clone()),
            persisted_ok: false,
        },
    );
    assert!(
        state.retained_retry_backup.is_none(),
        "the owning failure consumes the backup"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("restored failed operation");
    assert_eq!(pending.job_id, b_old);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == b_new)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "the unpersisted replacement must not stay Running"
    );
    app_runtime().cancel_job(&b_new);
    app_runtime().cancel_job(&b_old);
}

/// Windows-only retained-retry consent guards (seq905): `try_start_retained_move`
/// (pending_ops.rs), `handle_retained_move_ready` and `handle_retained_move_confirm`
/// (file_actions.rs) each let the live failed pending operation stay installed
/// exactly when its job is the superseded one. These tests drive the real message
/// handlers through `crate::update::update` with real pinned proposals built like
/// `iris-transfer::executor::tests::proposal_parts`, so reverting any guard to
/// reject-all-pending fails them. They only run on Windows (CI windows-minimal);
/// elsewhere they compile out.
#[cfg(all(windows, test))]
async fn retained_retry_consent_proposal_parts() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    crate::state::PendingFileItem,
    iris_transfer::executor::RetainedMoveProposal,
    (String, String, String),
) {
    use iris_backends::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let source_root = tempfile::tempdir().expect("create retained-retry source tempdir");
    let destination_root = tempfile::tempdir().expect("create retained-retry destination tempdir");
    std::fs::write(
        source_root.path().join("source.bin"),
        b"retained retry consent",
    )
    .expect("write retained-retry source");
    std::fs::create_dir(destination_root.path().join("parent"))
        .expect("create retained-retry destination parent");
    let src_id = BackendId("local-pin-src".to_string());
    let source = std::sync::Arc::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    // Listings carry the exact directory-entry key the pin binds to.
    let root = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: src_id.clone(),
            stable_id: StableId("root".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    };
    let page = source
        .list_names(&root, None)
        .await
        .expect("list retained-retry source entry");
    let unpinned = page
        .entries
        .iter()
        .find_map(|entry| {
            let named = entry.name();
            (named.name == "source.bin").then(|| named.object_ref.clone())
        })
        .expect("missing listed entry source.bin");
    let held = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-pin-dst".to_string()),
    )
    .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
    .expect("reserve retained-retry destination");
    let store = std::sync::Arc::new(
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite"))
            .expect("open retained-retry job store"),
    );
    let proposal =
        iris_transfer::executor::RetainedMoveProposal::propose(source, &unpinned, store, held)
            .await
            .expect("propose retained-retry move");
    let (source_physical, destination_physical, recovery_physical) = proposal.review();
    let review = (
        source_physical.to_string_lossy().into_owned(),
        destination_physical.to_string_lossy().into_owned(),
        recovery_physical.to_string_lossy().into_owned(),
    );
    let item = crate::state::PendingFileItem {
        source: unpinned,
        destination_path: destination_root
            .path()
            .join("parent")
            .join("moved.bin")
            .to_string_lossy()
            .into_owned(),
        installed_path: None,
        undoable: true,
    };
    (source_root, destination_root, item, proposal, review)
}

/// A live failed retained pending operation, as left by a failed retained Move.
#[cfg(all(windows, test))]
fn retained_retry_consent_failed_pending(
    job_id: &JobId,
    item: crate::state::PendingFileItem,
) -> crate::state::PendingFileOperation {
    let mut pending = crate::state::PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(crate::state::PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    pending
}

/// The failed Jobs entry for a superseded job, as left by a failed retained Move.
#[cfg(all(windows, test))]
fn retained_retry_consent_seed_failed_job(state: &mut AppState, job_id: &JobId) {
    use crate::state::JobDisplayInfo;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_ready_accepts_live_failed_pending() {
    use crate::messages::Message;
    use crate::state::DialogState;

    let old_id = JobId(9_801_101);
    let new_id = JobId(9_801_102);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.retained_move_preparing = Some(new_id.clone());
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(
        &mut state,
        Message::RetainedMoveReady(new_id.clone(), item, Ok(review), Some(old_id.clone())),
    );

    // Guard 2 accept: the live failed operation stays installed while the fresh
    // consent dialog opens for the superseding job.
    let dialog = state
        .active_dialog
        .as_ref()
        .expect("retained consent dialog for the superseding job");
    assert!(
        matches!(
            dialog,
            DialogState::RetainedMoveConfirm {
                job_id,
                supersedes: Some(superseded),
                ..
            } if *job_id == new_id && *superseded == old_id
        ),
        "dialog confirms the new job superseding the failed one, got {dialog:?}"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "the preparing marker resolves into the dialog"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("live failed operation stays installed");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    app_runtime().remove_retained_move_proposal(&new_id);
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_ready_rejects_different_pending() {
    use crate::messages::Message;

    let old_id = JobId(9_801_201);
    let other_id = JobId(9_801_202);
    let new_id = JobId(9_801_203);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);
    state.retained_move_preparing = Some(new_id.clone());
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(
        &mut state,
        Message::RetainedMoveReady(new_id.clone(), item, Ok(review), Some(old_id.clone())),
    );

    // Guard 2 reject: another job owns the lifecycle, so the prompt is stale.
    assert!(
        state.active_dialog.is_none(),
        "a stale retained prompt never opens a dialog"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "a stale prompt still resolves the preparing marker"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "a stale retained prompt notifies instead of consenting"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "the stale proposal is released"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_confirm_replaces_superseded_pending() {
    use crate::messages::Message;
    use crate::state::{DialogState, PendingFileItem};
    use crate::test_support::local_entry;
    use iris_core_domain::types::transfer::JobState;

    let old_id = JobId(9_801_301);
    let new_id = JobId(9_801_302);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    // The live operation still carries the old failed item; the dialog carries the
    // fresh consent item, so the test proves the replacement is installed.
    let stale_item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, stale_item));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item: item.clone(),
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    // The persist task is async; the handler only installs the replacement, so the
    // returned task is discarded without executing it.
    let _ = crate::update::update(&mut state, Message::ConfirmRetainedMove(new_id.clone()));

    // Guard 3 accept: fresh consent replaces the superseded pending operation.
    assert!(
        state.active_dialog.is_none(),
        "confirming fresh consent closes the dialog"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert_eq!(pending.job_id, new_id);
    assert!(pending.retained_move);
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].destination_path, item.destination_path);
    assert_eq!(
        pending.items[0].source.display_path,
        item.source.display_path
    );
    let entry = state
        .jobs
        .iter()
        .find(|job| job.id == new_id)
        .expect("replacement job entry");
    assert_eq!(entry.state, JobState::Running);
    app_runtime().remove_retained_move_proposal(&new_id);
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_confirm_rejects_different_pending() {
    use crate::messages::Message;
    use crate::state::DialogState;

    let old_id = JobId(9_801_401);
    let other_id = JobId(9_801_402);
    let new_id = JobId(9_801_403);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item,
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(&mut state, Message::ConfirmRetainedMove(new_id.clone()));

    // Guard 3 reject: another job owns the lifecycle, so nothing is replaced.
    assert!(
        state.active_dialog.is_none(),
        "the stale prompt is dismissed"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "a stale retained confirm notifies instead of replacing"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "the stale proposal is released"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_cancel_keeps_failed_pending_and_releases_proposal() {
    use crate::messages::{DialogMessage, Message};
    use crate::state::DialogState;
    use iris_core_domain::types::transfer::JobState;

    let old_id = JobId(9_801_501);
    let new_id = JobId(9_801_502);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item,
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    // The dialog Cancel button sends `DialogMessage::Close`; the update garbage
    // collector then releases the proposal keyed by the dismissed dialog.
    let _ = crate::update::update(&mut state, Message::Dialog(DialogMessage::Close));

    assert!(
        state.active_dialog.is_none(),
        "canceling consent closes the dialog"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "no prompt is left preparing after cancel"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the failed job stays retryable after cancel");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "cancel never supersedes the failed job"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "canceling consent releases the proposal"
    );
}

/// Serializes the parallel retained try-start guard tests sharing the `subst`
/// fixture: the guard is acquired before the free-letter probe and held in the
/// drive struct until unmap on drop, so two tests can never pick (or unmap)
/// the same letter concurrently.
#[cfg(all(windows, test))]
static SUBST_FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A second drive faked with `subst` for the cross-drive retained entry guard:
/// backend identity is derived per drive letter, so one drive letter can never
/// satisfy the distinct-backend gate. The mapping is removed on drop.
#[cfg(all(windows, test))]
struct RetainedRetryConsentSubstDrive {
    letter: char,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(all(windows, test))]
impl RetainedRetryConsentSubstDrive {
    fn map(target: &std::path::Path) -> Self {
        let guard = SUBST_FIXTURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // First free data letter, upper block first to avoid low-letter churn;
        // every `D..=Z` letter is probed via existence (`C` is skipped as the
        // system drive and never appears in the candidate list).
        for letter in [
            'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L',
            'M', 'N', 'O', 'P', 'Q', 'R',
        ] {
            if std::path::Path::new(&format!("{letter}:\\")).exists() {
                continue;
            }
            // Invoke subst.exe directly: wrapping in manually quoted
            // `cmd /C` arguments mangles the target path.
            let status = std::process::Command::new("subst")
                .arg(format!("{letter}:"))
                .arg(target)
                .status()
                .expect("run subst for retained-retry try-start");
            assert!(
                status.success(),
                "subst must map drive {letter}: for retained-retry try-start"
            );
            assert!(
                std::path::Path::new(&format!("{letter}:\\")).exists(),
                "the subst drive {letter}: is visible for retained-retry try-start"
            );
            return Self {
                letter,
                _guard: guard,
            };
        }
        panic!("no free drive letter for retained-retry try-start");
    }
}

#[cfg(all(windows, test))]
impl Drop for RetainedRetryConsentSubstDrive {
    fn drop(&mut self) {
        let spec = format!("{}:", self.letter);
        let _ = std::process::Command::new("subst")
            .args([spec.as_str(), "/D"])
            .status();
    }
}

/// Eligible cross-drive retained item shared by the try-start guard tests: an
/// existing regular source file with an absent destination on a subst-mapped
/// second drive, so `retained_move_applies` accepts it and only the guard under
/// test can reject the start.
#[cfg(all(windows, test))]
fn eligible_retained_fixture() -> (
    tempfile::TempDir,
    RetainedRetryConsentSubstDrive,
    crate::state::PendingFileItem,
) {
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let dir = tempfile::tempdir().expect("create retained-retry try-start tempdir");
    let source_path = dir.path().join("source.bin");
    std::fs::write(&source_path, b"retained retry try-start")
        .expect("write retained-retry try-start source");
    let drive = RetainedRetryConsentSubstDrive::map(dir.path());
    let destination = format!("{}:\\moved.bin", drive.letter);
    // Backend identity mirrors `local_backend_for_path`: one id per drive letter.
    let src_drive = match source_path.components().next() {
        Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
                char::from(letter)
            }
            _ => panic!("retained-retry try-start source has no drive letter"),
        },
        _ => panic!("retained-retry try-start source has no drive prefix"),
    };
    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId(format!("local:{src_drive}:\\")),
            stable_id: StableId(source_path.to_string_lossy().into_owned()),
        },
        parent_stable_id: None,
        display_path: source_path.to_string_lossy().into_owned(),
    };
    let item = crate::state::PendingFileItem {
        source,
        destination_path: destination,
        installed_path: None,
        undoable: true,
    };
    (dir, drive, item)
}

#[cfg(windows)]
#[test]
fn retained_retry_consent_try_start_accepts_pending_equal_to_supersedes() {
    use crate::state::PendingUndoAction;

    let (_dir, _drive, item) = eligible_retained_fixture();
    let old_id = JobId(9_801_601);
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);

    // Guard 1 accept: the live failed job is the superseded one, so the fresh
    // prompt starts preparing instead of being rejected as busy. The returned
    // task only prepares the proposal when polled; it is discarded here.
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(old_id.clone()),
    );
    assert!(
        task.is_some(),
        "fresh consent prepares while the superseded job stays installed"
    );
    let preparing = state
        .retained_move_preparing
        .clone()
        .expect("the preparing marker is set");
    assert_ne!(preparing, old_id);
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the superseded job stays installed");
    assert_eq!(pending.job_id, old_id);
    assert_eq!(pending.failed, vec![0]);
    drop(task);
}

#[cfg(windows)]
#[test]
fn retained_retry_consent_try_start_rejects_different_pending() {
    use crate::state::PendingUndoAction;

    let (_dir, _drive, item) = eligible_retained_fixture();
    let old_id = JobId(9_801_701);
    let other_id = JobId(9_801_702);
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);

    // Guard 1 reject: another job owns the lifecycle, so no fresh prompt starts.
    // The item is eligible, so only the pending guard can reject here.
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(old_id.clone()),
    );
    assert!(
        task.is_none(),
        "fresh consent never starts over a different pending job"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "a rejected start sets no preparing marker"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);

    // A prompt that is already preparing also refuses a second start. The
    // pending job matches `supersedes` and the item is eligible, so only the
    // preparing guard can reject here.
    state.retained_move_preparing = Some(JobId(9_801_703));
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(other_id.clone()),
    );
    assert!(
        task.is_none(),
        "fresh consent never starts while a prompt is preparing"
    );
    state.retained_move_preparing = None;
}

/// Windows-only Jobs-UI discard fixture: a real retained Move confirmed through
/// `RetainedMoveProposal::propose`/`confirm` (the same API the transfer crate's
/// `retained_proposal_*` tests use), journaled to `<source_root>/jobs.sqlite3`
/// so a fresh `AppRuntime::initialize_in` over the same store dir sees the row.
/// Returns the two roots, the previewed recovery sibling directory and the
/// moved payload for the end-state assertions.
#[cfg(all(windows, test))]
async fn retained_discard_jobs_lifecycle_parts() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    &'static [u8],
) {
    use iris_backends::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_transfer::executor::{RetainedMoveProposal, TransferControl};

    const PAYLOAD: &[u8] = b"jobs ui discard lifecycle";
    let source_root = tempfile::tempdir().expect("create discard-lifecycle source tempdir");
    let destination_root =
        tempfile::tempdir().expect("create discard-lifecycle destination tempdir");
    std::fs::write(source_root.path().join("source.bin"), PAYLOAD)
        .expect("write discard-lifecycle source");
    std::fs::create_dir(destination_root.path().join("parent"))
        .expect("create discard-lifecycle destination parent");
    let src_id = BackendId("local-pin-src".to_string());
    let source = std::sync::Arc::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    // Listings carry the exact directory-entry key the pin binds to.
    let root = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: src_id.clone(),
            stable_id: StableId("root".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    };
    let page = source
        .list_names(&root, None)
        .await
        .expect("list discard-lifecycle source entry");
    let unpinned = page
        .entries
        .iter()
        .find_map(|entry| {
            let named = entry.name();
            (named.name == "source.bin").then(|| named.object_ref.clone())
        })
        .expect("missing listed entry source.bin");
    let held = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-pin-dst".to_string()),
    )
    .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
    .expect("reserve discard-lifecycle destination");
    // The reopened runtime below opens `<dir>/jobs.sqlite3`, so journal here.
    let store = std::sync::Arc::new(
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite3"))
            .expect("open discard-lifecycle job store"),
    );
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .expect("propose discard-lifecycle move");
    let sibling = proposal.review().2.to_owned();
    let control = TransferControl::new();
    let (tx, _) = tokio::sync::watch::channel(ProgressInfo::single_file(0, None, false));
    let result = proposal
        .confirm(&control, &tx)
        .await
        .expect("confirm discard-lifecycle move");
    assert!(
        result.removed_pinned_source,
        "confirming the retained move removes the pinned source"
    );
    assert_eq!(
        std::fs::read(destination_root.path().join("parent/moved.bin"))
            .expect("read the moved destination"),
        PAYLOAD,
        "the destination carries the moved bytes"
    );
    drop(store);
    (source_root, destination_root, sibling, PAYLOAD)
}

/// Windows-only Jobs-UI discard path: a user discards a retained original
/// through the real Move-records message flow — `InspectMoves`/`MoveLoaded`
/// then `SelectedMove` with `Check`/`Checked`/`Ask`/`Confirm`/`Finished` —
/// instead of the backend `check_selected`/`discard_selected` functions
/// directly (those stay covered by
/// `retained_proposal_discard_lifecycle_removes_empty_sibling_after_restart`
/// in the transfer crate, which this test complements without duplicating).
/// Every state transition below goes through `handle`: the listing reply is
/// the reopened runtime's own `move_record_after` bridge call, while the Check
/// and Confirm replies are the messages their returned `Task`s emit when
/// polled to completion, so the test fails if `handle` returns `Task::none`,
/// addresses the wrong record, or maps a completion to the wrong message.
#[cfg(windows)]
#[tokio::test]
async fn retained_discard_jobs_lifecycle_discard_through_records() {
    use crate::messages::JobMessage::*;
    use crate::messages::MoveAction::*;
    use crate::messages::MoveOperation::DiscardRetained;
    use iced::futures::StreamExt;
    use iris_transfer::move_recovery::VerifiedLocation::Retained;

    let (source_root, destination_root, sibling, payload) =
        retained_discard_jobs_lifecycle_parts().await;
    // Reopen: a fresh runtime over the same store dir sees the journaled row.
    // The Check/Confirm dispatches below bind their Tasks to it.
    let runtime = crate::runtime::AppRuntime::initialize_in(source_root.path());
    let mut state = AppState::default();
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    let listed_token = |state: &AppState| {
        let MoveInspection::Record { token, .. } = &state.move_inspection else {
            panic!("expected a listed move record");
        };
        token.clone()
    };

    // A user opens the Move records: exactly the one confirmed retained row.
    let _ = handle(&mut state, InspectMoves);
    let MoveInspection::Loading(request) = &state.move_inspection else {
        panic!("opening the records starts a listing");
    };
    let request = request.clone();
    let listed = runtime
        .move_record_after(None, false)
        .expect("list move records through the Jobs bridge")
        .expect("exactly the confirmed retained row");
    assert!(!listed.has_next, "the journal holds a single move record");
    let selected = listed.selected.clone();
    let _ = handle(&mut state, MoveLoaded(request, Ok(Some(listed))));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Unchecked,
                ..
            }
        ),
        "the listed record starts unchecked"
    );

    // A user runs Check: the returned Task verifies the retained copy through
    // the bridge against the reopened runtime.
    let request = listed_token(&state);
    let check_task = crate::runtime::with_test_jobs_runtime(&runtime, || {
        handle(&mut state, SelectedMove(request, Check))
    });
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Checking,
                ..
            }
        ),
        "check starts verifying the selected record"
    );
    let Some(mut check_stream) = iced_runtime::task::into_stream(check_task) else {
        panic!("Check must return a runnable Task, not Task::none");
    };
    let mut check_messages = Vec::new();
    while let Some(action) = check_stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            check_messages.push(message);
        }
    }
    assert_eq!(
        check_messages.len(),
        1,
        "the Check Task emits exactly its completion"
    );
    let Some(crate::messages::Message::Job(SelectedMove(check_token, Checked(verified)))) =
        check_messages.pop()
    else {
        panic!("the Check Task must complete with SelectedMove(_, Checked(_))");
    };
    assert!(
        Arc::ptr_eq(&check_token, &listed_token(&state)),
        "the Check completion addresses the dispatched attempt"
    );
    assert_eq!(
        verified,
        Some(Retained),
        "the retained copy verifies through the Jobs bridge"
    );
    let _ = handle(&mut state, SelectedMove(check_token, Checked(verified)));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Checked(Some(Retained)),
                ..
            }
        ),
        "the checked record offers the retained recovery"
    );

    // A user confirms the discard prompt: the returned Task removes the row
    // through the bridge against the reopened runtime.
    let request = listed_token(&state);
    let _ = handle(&mut state, SelectedMove(request, Ask(DiscardRetained)));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Confirming(DiscardRetained),
                ..
            }
        ),
        "asking to discard prompts for confirmation"
    );
    let request = listed_token(&state);
    let confirm_task = crate::runtime::with_test_jobs_runtime(&runtime, || {
        handle(&mut state, SelectedMove(request, Confirm(DiscardRetained)))
    });
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Running(DiscardRetained),
                ..
            }
        ),
        "confirming the discard runs it"
    );
    let Some(mut confirm_stream) = iced_runtime::task::into_stream(confirm_task) else {
        panic!("Confirm must return a runnable Task, not Task::none");
    };
    let mut confirm_messages = Vec::new();
    while let Some(action) = confirm_stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            confirm_messages.push(message);
        }
    }
    assert_eq!(
        confirm_messages.len(),
        1,
        "the Confirm Task emits exactly its completion"
    );
    let Some(crate::messages::Message::Job(SelectedMove(confirm_token, Finished(op, discarded)))) =
        confirm_messages.pop()
    else {
        panic!("the Confirm Task must complete with SelectedMove(_, Finished(..))");
    };
    assert_eq!(
        op, DiscardRetained,
        "the Confirm Task completes the discard it was dispatched for"
    );
    assert!(
        discarded,
        "discarding through the Jobs bridge removes the row"
    );
    assert!(
        Arc::ptr_eq(&confirm_token, &listed_token(&state)),
        "the Confirm completion addresses the dispatched attempt"
    );
    let _ = handle(
        &mut state,
        SelectedMove(confirm_token, Finished(op, discarded)),
    );
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Outcome(DiscardRetained, true),
                ..
            }
        ),
        "the discard completes through the records flow"
    );

    // Restart view: the row, the retained copy and its now-empty sibling are
    // gone while the destination keeps the moved bytes.
    drop(runtime);
    let store =
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite3"))
            .expect("reopen the discard-lifecycle job store");
    assert!(
        store
            .move_recoveries(None, 2)
            .expect("list move records after discard")
            .is_empty(),
        "the discarded row is gone after reopening the store"
    );
    let (_, retained) = selected
        .paths()
        .expect("recovery paths of the discarded row");
    assert!(
        !retained.try_exists().expect("probe the retained copy"),
        "the retained original is discarded"
    );
    assert!(
        !sibling.try_exists().expect("probe the recovery sibling"),
        "the now-empty sibling is removed"
    );
    assert_eq!(
        std::fs::read(destination_root.path().join("parent/moved.bin"))
            .expect("read the moved destination"),
        payload,
        "the destination keeps the moved bytes"
    );
}
