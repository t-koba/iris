use super::*;
use crate::i18n::{tr, tr_with};
use crate::messages::JobMessage;
use iris_core_domain::types::transfer::JobId;

use crate::state::{MoveCheck, MoveInspection, NotificationAction, NotificationSeverity};
use std::sync::Arc;

/// Applies one move-inspector action to the selected recovery record.
fn handle_selected_move(
    state: &mut AppState,
    request: Arc<()>,
    action: crate::messages::MoveAction,
) -> Task<Message> {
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
                    tokio::task::spawn_blocking(move || runtime.check_move(&record.selected))
                        .await
                        .unwrap_or(None)
                },
                move |result| JobMessage::SelectedMove(next.clone(), Checked(result)).into(),
            );
        }
        _ => return Task::none(),
    }
    *token = next;
    reset_move_scroll()
}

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
            return handle_selected_move(state, request, action);
        }
        JobMessage::Persisted(job_id) => {
            return apply_persisted_job(state, &job_id);
        }
        JobMessage::PersistenceFailed(job_id) => {
            let replay = state
                .pending_operation
                .as_ref()
                .filter(|pending| pending.job_id == job_id)
                .map(super::file_ops::replay_entry_to_restore);
            if let Some(replay) = replay {
                super::file_ops::restore_replay_entry(state, replay);
                state.pending_operation = None;
            }
            state.jobs.retain(|job| job.id != job_id);
            state.add_notification(
                NotificationSeverity::Error,
                tr("job-operation-not-started-title"),
                tr("job-operation-not-started-body"),
                vec![NotificationAction::Dismiss],
            );
            return Task::none();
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
        .filter(|(index, item)| {
            *index >= current_index && !skipped.contains(index) && item.installed_path.is_none()
        })
        .map(|(_, item)| item)
        .collect::<Vec<_>>();
    let undo_action = Some(PendingUndoAction::RecordTransfer);
    // Earlier-session Retry never owns the live pending operation; a different
    // job may be running, and the fresh prompt refuses to start over it.
    retry_retained_fresh_consent(state, remaining, undo_action, Some(job_id.clone()))
}

#[cfg(test)]
mod tests;
