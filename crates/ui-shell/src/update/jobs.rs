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

/// Runtime for job recovery and move-record checks. Production always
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
                            #[cfg(windows)]
                            if let Some((owner, _)) = &mut state.mapped_move_tail {
                                if *owner == job_id {
                                    *owner = old.clone();
                                }
                            }
                            state.pending_operation = Some(*saved);
                            if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
                                job.state = JobState::Failed;
                                job.speed_samples.clear();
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
            if let Some(job) = state
                .jobs
                .iter_mut()
                .find(|job| job.id == job_id && job.state == JobState::Running)
            {
                job.state = JobState::Paused;
                job.speed_samples.clear();
                // Recheck the destination on resume. A reply queued before
                // Pause must not authorize a dispatch even after Resume.
                if let Some(pending) = state
                    .pending_operation
                    .as_mut()
                    .filter(|p| p.job_id == job_id)
                {
                    pending.conflict_check = None;
                    if matches!(&state.active_dialog, Some(DialogState::Conflict { prompt, .. }) if prompt.job_id == job_id)
                    {
                        state.active_dialog = None;
                    }
                }
                app_runtime().pause_job(&job_id);
            }
        }
        JobMessage::Resume(ref job_id) | JobMessage::Retry(ref job_id)
            if state.file_operation_busy(Some(job_id)) =>
        {
            return operation_busy(state)
        }
        JobMessage::ResumeReady(job_id, operation) => {
            if state.resuming_job.as_ref() != Some(&job_id) {
                return Task::none();
            }
            state.resuming_job = None;
            return apply_restored_job(state, &job_id, operation.map(|op| *op));
        }
        JobMessage::Resume(job_id) => {
            if state.pending_operation.is_none() {
                return resume_restored_job(state, &job_id);
            }
            if let Some(job) = state
                .jobs
                .iter_mut()
                .find(|job| job.id == job_id && job.state == JobState::Paused)
            {
                job.state = JobState::Running;
                app_runtime().resume_job(&job_id);
                return process_pending_operation(state);
            }
        }
        JobMessage::Cancel(job_id) => return cancel_job_state(state, &job_id),
        JobMessage::Retry(job_id) => {
            let Some(pending) = &state.pending_operation else {
                return resume_restored_job(state, &job_id);
            };
            if pending.retained_move {
                return retry_retained_in_session(state, &job_id);
            }
            return resolve_failed_items(state, &job_id, true);
        }
        JobMessage::RuntimeProgress(job_id, progress) => {
            if let Some(job) = state.jobs.iter_mut().find(|j| {
                j.id == job_id && matches!(j.state, JobState::Running | JobState::WaitingRemote)
            }) {
                job.progress.bytes_completed = progress.bytes_completed;
                job.progress.bytes_total = progress.bytes_total;
                job.sample_speed();
            }
        }
        JobMessage::RuntimeState(job_id, phase) => {
            // Only the worker's live phase comes from the subscription. Queued
            // and control echoes may arrive after pause, cancel or completion.
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                match (&job.state, &phase) {
                    (JobState::Running, JobState::WaitingRemote) => job.speed_samples.clear(),
                    (JobState::WaitingRemote, JobState::Running) => (),
                    _ => return Task::none(),
                }
                job.state = phase;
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
            #[cfg(windows)]
            if let Some((_, connection)) = state.move_connection.take_if(|(id, _)| id == job_id) {
                app_runtime().resume_move_connection(job_id, connection);
            }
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

/// Read before resuming: a retained Move needs a new proposal after restart.
fn resume_restored_job(state: &mut AppState, job_id: &JobId) -> Task<Message> {
    if !state
        .jobs
        .iter()
        .any(|job| job.id == *job_id && matches!(job.state, JobState::Paused | JobState::Failed))
    {
        return Task::none();
    }
    state.resuming_job = Some(job_id.clone());
    let job = job_id.clone();
    let runtime = jobs_runtime();
    Task::future(async move {
        let id = job.clone();
        let result =
            tokio::task::spawn_blocking(move || runtime.restore_pending_operation(&id)).await;
        let operation = match result {
            Ok(Ok(Some(operation))) => Some(Box::new(operation)),
            _ => None,
        };
        JobMessage::ResumeReady(job, operation).into()
    })
}

fn apply_restored_job(
    state: &mut AppState,
    job_id: &JobId,
    operation: Option<crate::runtime::RestoredPendingOperation>,
) -> Task<Message> {
    let Some(job) = state
        .jobs
        .iter_mut()
        .find(|job| job.id == *job_id && matches!(job.state, JobState::Paused | JobState::Failed))
    else {
        return Task::none();
    };
    let Some((items, current_index, is_move, skipped, retained_move)) = operation else {
        state.add_notification(
            NotificationSeverity::Error,
            tr("file-operation-failed-title"),
            tr("job-resume-unavailable"),
            vec![NotificationAction::Dismiss],
        );
        return Task::none();
    };
    if retained_move && current_index < items.len() {
        return retry_retained_restored(state, job_id, items, current_index, skipped);
    }
    job.state = JobState::Running;
    dismiss_job_decisions(state, job_id);
    app_runtime().resume_job(job_id);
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
    pending.persisted = true;
    state.pending_operation = Some(pending);
    process_pending_operation(state)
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
        job.speed_samples.clear();
    }
}

/// Retained Retry for a failed job from this session: ask for fresh consent
/// for the failed items. The old failed pending stays installed while the
/// fresh prompt is prepared and shown, so dismissing the prompt or a
/// preparation failure leaves the job retryable; confirming replaces it.
fn retry_retained_in_session(state: &mut AppState, job_id: &JobId) -> Task<Message> {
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
