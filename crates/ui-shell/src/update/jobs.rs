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
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                app_runtime().execute_move_recovery(op, &record.selected)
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
            return apply_persisted_job(state, &job_id);
        }
        JobMessage::RetainedReplacementPersisted {
            job_id,
            supersedes,
            persisted_ok,
        } => {
            // The durable cancel already ran in the confirm path's blocking
            // persist task; only the UI-side remainder runs here, and only
            // when the replacement is actually stored. A failed persist keeps
            // the old job retryable and still starts the replacement's pending
            // operation, exactly as a plain persist failure does.
            if persisted_ok {
                if let Some(old) = supersedes.as_ref() {
                    if *old != job_id {
                        supersede_retained_job(state, old);
                    }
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

    // Failed persist: the old job stays retryable, while the replacement's
    // pending operation is still processed as a plain persist failure does.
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
