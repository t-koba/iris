use super::*;
use crate::i18n::{tr, tr_with};
use crate::state::PendingUndoAction;
use crate::undo::UndoableOp;
use crate::update::undo_ops::is_remote_undo_path;

pub fn start_pending_file_operation(
    state: &mut AppState,
    items: Vec<PendingFileItem>,
    is_move: bool,
) -> Task<Message> {
    start_pending_file_operation_with_undo_action(
        state,
        items,
        is_move,
        Some(PendingUndoAction::RecordTransfer),
    )
}

pub fn start_pending_file_operation_with_undo_action(
    state: &mut AppState,
    items: Vec<PendingFileItem>,
    is_move: bool,
    undo_action: Option<PendingUndoAction>,
) -> Task<Message> {
    // A retained move reserves the next job identity until its prompt resolves.
    let busy = state.pending_operation.is_some();
    #[cfg(windows)]
    let busy = busy
        || state.retained_move_preparing.is_some()
        || matches!(
            state.active_dialog,
            Some(crate::state::DialogState::RetainedMoveConfirm { .. })
        );
    if busy || items.is_empty() {
        // Replay already popped its entry. No job will own it or report completion.
        match undo_action {
            Some(PendingUndoAction::RecordOp(op)) => state.undo_journal.push_redo(op),
            Some(PendingUndoAction::PushRedo(op)) => state.undo_journal.push_undo_from_redo(op),
            Some(PendingUndoAction::RecordTransfer) | None => {}
        }
        if busy {
            state.add_notification(
                NotificationSeverity::Warning,
                tr("notification-operation-busy-title"),
                tr("notification-operation-busy-message"),
                vec![],
            );
        }
        return Task::none();
    }
    #[cfg(windows)]
    if let Some(task) = try_start_retained_move(state, &items, is_move, &undo_action, None) {
        return task;
    }
    start_pending_file_operation_normal(state, items, is_move, undo_action)
}

pub(crate) fn start_pending_file_operation_normal(
    state: &mut AppState,
    items: Vec<PendingFileItem>,
    is_move: bool,
    undo_action: Option<PendingUndoAction>,
) -> Task<Message> {
    if items.is_empty() {
        return Task::none();
    }

    let description = if is_move {
        tr_with(
            "file-operation-move-items",
            &[("count", items.len().into())],
        )
    } else {
        tr_with(
            "file-operation-copy-items",
            &[("count", items.len().into())],
        )
    };

    let job_id = next_job_id(state);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: description.clone(),
        state: JobState::Running,
        progress: iris_core_domain::types::progress::ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(items.len() as u64),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });

    let max_in_flight = max_concurrent_transfers_for_items(&items);
    let persisted_items = items.clone();
    state.pending_operation = Some(PendingFileOperation::new(
        job_id.clone(),
        items,
        is_move,
        undo_action,
        max_in_flight,
    ));

    // Persisting walks the sources to record their sizes, which can take long for big folders
    // or network shares; do it off the UI thread and start the transfers when it is stored.
    Task::perform(
        async move {
            let persisted_job_id = job_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                app_runtime().persist_pending_job(
                    &persisted_job_id,
                    &description,
                    &persisted_items,
                    is_move,
                    false,
                )
            })
            .await;
            match result {
                Ok(Ok(())) => JobMessage::Persisted(job_id),
                Ok(Err(error)) => {
                    tracing::warn!("failed to persist transfer job: {error}");
                    JobMessage::PersistenceFailed(job_id)
                }
                Err(error) => {
                    tracing::warn!("failed to persist transfer job: {error}");
                    JobMessage::PersistenceFailed(job_id)
                }
            }
        },
        Message::Job,
    )
}

/// Files transferred concurrently, so one file's I/O wait overlaps another's reads and writes.
const DEFAULT_MAX_CONCURRENT_TRANSFERS: usize = 4;
/// SMB transfers run one at a time on macOS.
const MAX_CONCURRENT_SMB_TRANSFERS: usize = 1;

pub(crate) fn max_concurrent_transfers_for_items(items: &[PendingFileItem]) -> usize {
    if cfg!(target_os = "macos") {
        let runtime = app_runtime();
        let uses_smb = items.iter().any(|item| {
            let src_backend = runtime.backend_id_for_path(Path::new(&item.source.display_path));
            let dst_backend = runtime.backend_id_for_path(Path::new(&item.destination_path));
            src_backend.0.starts_with("smb:") || dst_backend.0.starts_with("smb:")
        });
        if uses_smb {
            return MAX_CONCURRENT_SMB_TRANSFERS;
        }
    }

    DEFAULT_MAX_CONCURRENT_TRANSFERS
}

pub fn process_pending_operation(state: &mut AppState) -> Task<Message> {
    let Some(pending) = &state.pending_operation else {
        return Task::none();
    };
    let job_state = state
        .jobs
        .iter()
        .find(|job| job.id == pending.job_id)
        .map(|job| job.state.clone());
    // Paused and canceled jobs start nothing; a failed one waits for Retry, Skip or Abort.
    if !pending.persisted
        || !pending.failed.is_empty()
        || matches!(
            job_state,
            Some(JobState::Paused | JobState::Canceled | JobState::Failed)
        )
    {
        return Task::none();
    }

    if pending.conflict_check_pending {
        return Task::none();
    }

    if pending.all_started() {
        return if pending.in_flight == 0 {
            finish_pending_operation(state)
        } else {
            Task::none()
        };
    }

    // No conflict policy yet: check conflicts one file at a time.
    if pending.remember_resolution.is_none() {
        let Some(index) = pending.next_index() else {
            return Task::none();
        };
        // A retry owns an already verified install, not an ordinary name conflict.
        if pending.drive_move_retries.contains_key(&index) {
            let base_bytes = state
                .jobs
                .iter()
                .find(|job| job.id == pending.job_id)
                .map_or(0, |job| job.progress.bytes_completed);
            let pending = state.pending_operation.as_mut().expect("current operation");
            let _ = pending.take_next_index();
            return dispatch_pending_item(pending, index, ConflictResolution::Fail, base_bytes);
        }
        let item = pending.items[index].clone();
        let job_id = pending.job_id.clone();
        let failure_title = tr("file-operation-failed-title");
        if let Some(pending) = &mut state.pending_operation {
            pending.conflict_check_pending = true;
            pending.failure_titles.insert(index, failure_title);
        }
        let guidance = app_runtime().backend_error_guidance();
        return Task::perform(
            async move {
                app_runtime()
                    .conflict_metadata(&item.source, &item.destination_path, &guidance)
                    .await
            },
            move |result| Message::ConflictCheckCompleted(job_id.clone(), index, result),
        );
    }

    let resolution = pending
        .remember_resolution
        .clone()
        .unwrap_or(ConflictResolution::Overwrite);
    let base_bytes = state
        .jobs
        .iter()
        .find(|job| job.id == pending.job_id)
        .map(|job| job.progress.bytes_completed)
        .unwrap_or(0);

    // rsync fast path for all remaining files: only for a fresh start (nothing in flight or to
    // retry), when both ends are local-mount paths, rsync is available, and the policy is not
    // Rename (rsync cannot rename). Aggregate success cannot prove per-item installations
    // for Copy Undo or tell us which Move items were skipped.
    let remaining = pending.items.len() - pending.current_index;
    if remaining >= 2
        && pending.remaining_are_runnable()
        && pending.in_flight == 0
        && pending.retry.is_empty()
        && !matches!(resolution, ConflictResolution::Rename)
        && !(pending.undo_action.is_some()
            && (!pending.is_move || matches!(resolution, ConflictResolution::Skip)))
        && !pending.rsync_failed
    {
        let items = pending.items[pending.current_index..].to_vec();
        let job_id = pending.job_id.clone();
        let batch_job_id = job_id.clone();
        let is_move = pending.is_move;
        let item_count = items.len();
        let dispatch_generation = app_runtime().cancel_generation(&job_id);
        // Advance current_index past every file; the single rsync task is the one in flight.
        if let Some(pending) = &mut state.pending_operation {
            pending.current_index = pending.items.len();
            pending.in_flight = 1;
        }
        return Task::perform(
            async move {
                let runtime = app_runtime();
                match runtime
                    .try_rsync_batch_admitted(
                        &batch_job_id,
                        dispatch_generation,
                        &items,
                        is_move,
                        &resolution,
                    )
                    .await
                {
                    Ok(Some(total_bytes)) => Ok(PendingItemResult {
                        bytes_completed: total_bytes,
                        files_completed: item_count as u64,
                        applied: true,
                        installed_path: None,
                        // The aggregate carries no path. On success the handler fills each
                        // batch item's installed path from the proven branch state, where
                        // neither Rename nor Skip can change the requested destination.
                        undoable: false,
                        exact_move: None,
                        copy_undo_guard: None,
                        drive_overwrite_undo_recorded: false,
                    }),
                    // Sentinel meaning "fall back to the normal path".
                    _ => Ok(PendingItemResult {
                        bytes_completed: 0,
                        files_completed: 0,
                        applied: true,
                        installed_path: None,
                        undoable: false,
                        exact_move: None,
                        copy_undo_guard: None,
                        drive_overwrite_undo_recorded: false,
                    }),
                }
            },
            move |result| {
                Message::RsyncBatchCompleted(
                    job_id.clone(),
                    item_count,
                    dispatch_generation,
                    result,
                )
            },
        );
    }

    // Keep up to `max_in_flight` transfers running: each completion starts the next file, so a
    // slow file does not hold back the others.
    let Some(pending) = &mut state.pending_operation else {
        return Task::none();
    };
    let mut tasks = Vec::new();
    while pending.in_flight < pending.max_in_flight {
        let Some(index) = pending.take_next_index() else {
            break;
        };
        tasks.push(dispatch_pending_item(
            pending,
            index,
            resolution.clone(),
            base_bytes,
        ));
    }
    Task::batch(tasks)
}

/// An undo or redo op is replayed as one pending item per op entry, so skipped indices
/// refer to the same entries even when some of them were left untouched. When a conflict
/// installed a numbered sibling, the opposite journal must record that path instead of the
/// requested one: the destination of a redo replay, the source of an undo replay. A partial
/// replay needs an authoritative installed path to tell a confirmed write from an unknown
/// outcome; a settled replay uses every undoable item.
fn replayed_op_after_replay(
    op: &UndoableOp,
    pending: &PendingFileOperation,
    rewrite_source: bool,
    installed_only: bool,
) -> UndoableOp {
    let items = op
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            if pending.skipped.contains(&index)
                || pending.items.get(index).is_some_and(|item| !item.undoable)
            {
                return None;
            }
            let installed = pending
                .items
                .get(index)
                .and_then(|item| item.installed_path.as_deref());
            if installed_only && installed.is_none() {
                return None;
            }
            let mut item = item.clone();
            if let Some(installed) = installed {
                if rewrite_source {
                    item.source_path = PathBuf::from(installed);
                } else {
                    item.destination_path = PathBuf::from(installed);
                }
            }
            item.copy_undo_guard = pending.copy_undo_guards.get(&index).cloned();
            Some(item)
        })
        .collect();
    UndoableOp {
        items,
        ..op.clone()
    }
}

/// The part of an undo/redo replay that left its destination untouched. It must remain in the
/// journal entry it came from, otherwise a skipped item cannot be retried later. An applied item
/// that is deliberately not undoable (for example a merged folder) belongs in neither stack.
fn unreplayed_op(op: &UndoableOp, pending: &PendingFileOperation) -> UndoableOp {
    let items = op
        .items
        .iter()
        .enumerate()
        .filter(|(index, _)| pending.skipped.contains(index))
        .map(|(_, item)| item.clone())
        .collect();
    UndoableOp {
        items,
        ..op.clone()
    }
}

fn finish_pending_operation(state: &mut AppState) -> Task<Message> {
    let Some(pending) = state.pending_operation.take() else {
        return Task::none();
    };
    let copy_undo_unavailable = !pending.is_move
        && (pending.copy_undo_unavailable
            || pending.applied_items().any(|(index, item)| {
                !pending.drive_overwrite_receipts.contains(&index)
                    && !item.undoable
                    && item
                        .installed_path
                        .as_deref()
                        .is_some_and(|path| is_remote_undo_path(Path::new(path)))
            }));
    let mut completion_tasks = vec![Task::done(Message::Refresh)];
    match &pending.undo_action {
        Some(PendingUndoAction::RecordTransfer) => {
            let undo_kind = if pending.is_move {
                UndoOpKind::Move
            } else {
                UndoOpKind::Copy
            };
            let mut undo_items = Vec::new();
            let mut drive_items = Vec::new();
            for (index, item) in pending.applied_items().filter(|(_, item)| item.undoable) {
                if let Some(installed) = item.installed_path.as_deref() {
                    let receipt = pending.exact_moves.get(&index).cloned();
                    let items = if receipt.is_some() {
                        &mut drive_items
                    } else {
                        &mut undo_items
                    };
                    let mut undo_item = UndoItem::installed(
                        PathBuf::from(&item.source.display_path),
                        PathBuf::from(installed),
                        receipt,
                    );
                    undo_item.copy_undo_guard = pending.copy_undo_guards.get(&index).cloned();
                    // A restart recovers completed paths, not their in-memory install receipts.
                    if pending.is_move
                        || undo_item.copy_undo_guard.is_some()
                        || undo_item.exact_move.is_some()
                    {
                        items.push(undo_item);
                    }
                }
            }
            completion_tasks.push(record_undo_op_task(undo_kind, undo_items));
            completion_tasks.push(record_undo_op_task(UndoOpKind::DriveMove, drive_items));
        }
        Some(PendingUndoAction::RecordOp(op)) => {
            // Redo installed the file at its (possibly numbered) destination.
            let replayed = replayed_op_after_replay(op, &pending, false, false);
            if !replayed.items.is_empty() {
                state.undo_journal.push_undo_from_redo(replayed);
            }
            // A skipped replay item was never redone, so it stays available in redo.
            let remaining = unreplayed_op(op, &pending);
            if !remaining.items.is_empty() {
                state.undo_journal.push_redo(remaining);
            }
        }
        Some(PendingUndoAction::PushRedo(op)) => {
            // Undo moved the file to its (possibly numbered) destination.
            let replayed = replayed_op_after_replay(op, &pending, true, false);
            if !replayed.items.is_empty() {
                state.undo_journal.push_redo(replayed);
            }
            // A skipped replay item was never undone, so it stays available in undo.
            let remaining = unreplayed_op(op, &pending);
            if !remaining.items.is_empty() {
                state.undo_journal.push_undo_from_redo(remaining);
            }
        }
        None => {}
    }
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == pending.job_id) {
        job.state = JobState::Completed;
        reset_job_speed(job);
    }
    app_runtime().complete_job(&pending.job_id);
    let completion_body = if copy_undo_unavailable {
        tr("file-operation-completed-copy-undo-unavailable-body")
    } else {
        tr("file-operation-completed-body")
    };
    state.add_notification(
        NotificationSeverity::Info,
        tr("file-operation-completed-title"),
        completion_body,
        vec![NotificationAction::Dismiss],
    );
    Task::batch(completion_tasks)
}

pub fn apply_conflict_resolution(
    state: &mut AppState,
    resolution: ConflictResolution,
) -> Task<Message> {
    let base_bytes = state
        .pending_operation
        .as_ref()
        .and_then(|pending| state.jobs.iter().find(|job| job.id == pending.job_id))
        .map(|job| job.progress.bytes_completed)
        .unwrap_or(0);
    let Some(pending) = &mut state.pending_operation else {
        return Task::none();
    };
    let Some(index) = pending.take_next_index() else {
        return Task::none();
    };
    pending.conflict_check_pending = false;
    dispatch_pending_item(pending, index, resolution, base_bytes)
}

/// Retry: the failed items start again (before new ones); Skip: they are recorded as skipped.
pub fn resolve_failed_items(state: &mut AppState, job_id: &JobId, retry: bool) -> Task<Message> {
    dismiss_job_decisions(state, job_id);
    let Some(pending) = state
        .pending_operation
        .as_mut()
        .filter(|pending| pending.job_id == *job_id)
    else {
        return Task::none();
    };
    let failed = std::mem::take(&mut pending.failed);
    if retry {
        // `retry` is used as a stack; keep the original order.
        pending.retry.extend(failed.into_iter().rev());
    } else {
        for index in failed {
            pending.mark_skipped(index);
            pending.drive_move_retries.remove(&index);
            app_runtime().skip_task(job_id, index);
        }
    }
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == *job_id) {
        job.state = JobState::Running;
    }
    app_runtime().resume_job(job_id);
    process_pending_operation(state)
}

/// Removes the Retry / Skip / Abort notification of a job once one of them was chosen.
pub fn dismiss_job_decisions(state: &mut AppState, job_id: &JobId) {
    state.notifications.retain(|notification| {
        !notification
            .actions
            .iter()
            .any(|action| action.job_id() == Some(job_id))
    });
}

/// A replay entry is popped from its journal before the transfer starts. On a partial replay,
/// confirmed installs move to the opposite journal so the applied part stays undoable, skipped
/// items stay retryable in their original journal, and items with an unknown outcome are left
/// out. Only a settled replay with no installed path and no other part is restored whole; an
/// outstanding transfer leaves both stacks untouched.
pub(crate) enum ReplayRestore {
    Undo(UndoableOp),
    Redo(UndoableOp),
}

pub(crate) fn replay_entry_to_restore(pending: &PendingFileOperation) -> Vec<ReplayRestore> {
    // Redo replay popped the entry from the redo stack; undo replay popped it from undo.
    let (op, redo_replay) = match &pending.undo_action {
        Some(PendingUndoAction::RecordOp(op)) => (op, true),
        Some(PendingUndoAction::PushRedo(op)) => (op, false),
        _ => return Vec::new(),
    };
    let confirmed = replayed_op_after_replay(op, pending, !redo_replay, true);
    let remaining = unreplayed_op(op, pending);

    // No destination was written and no transfer is still outstanding: every item, skipped or
    // failed, stays retryable, so the whole entry returns to its original journal. Whether a
    // sibling was skipped does not change this; only write evidence decides the whole restore.
    if pending.in_flight == 0
        && pending
            .items
            .iter()
            .all(|item| item.installed_path.is_none())
    {
        return vec![if redo_replay {
            ReplayRestore::Redo(op.clone())
        } else {
            ReplayRestore::Undo(op.clone())
        }];
    }

    let mut restore = Vec::new();
    if !confirmed.items.is_empty() {
        restore.push(if redo_replay {
            ReplayRestore::Undo(confirmed)
        } else {
            ReplayRestore::Redo(confirmed)
        });
    }
    if !remaining.items.is_empty() {
        restore.push(if redo_replay {
            ReplayRestore::Redo(remaining)
        } else {
            ReplayRestore::Undo(remaining)
        });
    }
    restore
}

pub(crate) fn restore_replay_entry(state: &mut AppState, replay: Vec<ReplayRestore>) {
    for entry in replay {
        match entry {
            ReplayRestore::Undo(op) => state.undo_journal.push_undo_from_redo(op),
            ReplayRestore::Redo(op) => state.undo_journal.push_redo(op),
        }
    }
}

/// Cancels a job in the runtime and marks it canceled in the UI state.
pub fn cancel_job_state(state: &mut AppState, job_id: &JobId) {
    dismiss_job_decisions(state, job_id);
    app_runtime().cancel_job(job_id);
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == *job_id) {
        job.state = JobState::Canceled;
    }
    let replay = state
        .pending_operation
        .as_ref()
        .filter(|pending| pending.job_id == *job_id)
        .map(replay_entry_to_restore)
        .unwrap_or_default();
    restore_replay_entry(state, replay);
    if state
        .pending_operation
        .as_ref()
        .is_some_and(|pending| pending.job_id == *job_id)
    {
        state.pending_operation = None;
        state.active_dialog = None;
    }
}

fn dispatch_pending_item(
    pending: &mut PendingFileOperation,
    task_index: usize,
    resolution: ConflictResolution,
    base_bytes_completed: u64,
) -> Task<Message> {
    pending.in_flight += 1;
    // Capture the notice title on the UI thread alongside the runtime's error guidance.
    pending
        .failure_titles
        .insert(task_index, tr("file-operation-failed-title"));
    let runtime = app_runtime();
    let callback_job_id = pending.job_id.clone();
    let dispatch_generation = runtime.cancel_generation(&pending.job_id);
    let transfer = Arc::clone(runtime).apply_pending_item_recording(
        pending.job_id.clone(),
        task_index,
        (
            pending.items[task_index].clone(),
            pending.drive_targets.get(&task_index).cloned(),
            pending.drive_move_retries.get(&task_index).cloned(),
        ),
        pending.is_move,
        pending.retained_move,
        resolution,
        base_bytes_completed,
    );

    Task::perform(
        async move {
            let (result, overwrites) = transfer.await;
            let drive_overwrite_undo_recorded =
                match &result {
                    Ok(outcome) if outcome.applied => outcome
                        .installed_path
                        .as_deref()
                        .is_some_and(|installed_path| {
                            overwrites.iter().any(|item| {
                                item.drive_overwrite.is_some()
                                    && item.destination_path == Path::new(installed_path)
                            })
                        }),
                    _ => false,
                };
            let result = result.map(|outcome| PendingItemResult {
                bytes_completed: outcome.bytes_completed,
                files_completed: 1,
                applied: outcome.applied,
                installed_path: outcome.installed_path,
                undoable: outcome.undoable,
                exact_move: outcome.exact_move,
                copy_undo_guard: outcome.copy_undo_guard,
                drive_overwrite_undo_recorded,
            });
            (result, overwrites)
        },
        move |(result, overwrites)| {
            let completion = Message::PendingItemCompleted(
                callback_job_id,
                task_index,
                dispatch_generation,
                result,
            );
            if overwrites.is_empty() {
                completion
            } else {
                Message::DriveTransferReceiptsCompleted(overwrites, Box::new(completion))
            }
        },
    )
}

/// Windows-only retained Move entry: exactly one regular local file between concrete
/// `LocalFsAdapter`s with an NTFS-reservable destination. Captures the proposal
/// before the prompt; the non-Clone proposal stays in `AppRuntime` keyed by job
/// identity while the dialog only holds Clone review strings.
#[cfg(windows)]
pub(crate) fn try_start_retained_move(
    state: &mut AppState,
    items: &[PendingFileItem],
    is_move: bool,
    undo_action: &Option<PendingUndoAction>,
    supersedes: Option<JobId>,
) -> Option<Task<Message>> {
    // Resume, replay and ordinary Undo never use a fresh RecordTransfer Move.
    if !matches!(undo_action, Some(PendingUndoAction::RecordTransfer)) {
        return None;
    }
    if items.len() != 1 {
        return None;
    }
    if state.retained_move_preparing.is_some() || state.active_dialog.is_some() {
        return None;
    }
    // The live failed operation stays installed while the fresh prompt is
    // prepared and shown; only a different job's pending blocks the start.
    if let Some(pending) = state.pending_operation.as_ref() {
        if supersedes.as_ref() != Some(&pending.job_id) {
            return None;
        }
    }
    let item = items.first().expect("single retained item").clone();
    if iris_backends::localfs::move_pin::local_move_pin(&item.source).is_some() {
        return None;
    }
    if !app_runtime().retained_move_applies(&item.source, &item.destination_path, is_move) {
        return None;
    }
    let job_id = next_job_id(state);
    state.retained_move_preparing = Some(job_id.clone());
    Some(Task::perform(
        crate::runtime::prepare_retained_proposal(job_id.clone(), item.clone()),
        move |(job_id, item, result)| {
            Message::RetainedMoveReady(
                job_id,
                item,
                result.map(|review| (review.source, review.destination, review.recovery)),
                supersedes.clone(),
            )
        },
    ))
}

pub fn fail_pending_job(state: &mut AppState, job_id: &JobId, failure_title: String, reason: &str) {
    app_runtime().fail_job(job_id);
    if let Some(job) = state.jobs.iter_mut().find(|j| j.id == *job_id) {
        job.state = JobState::Failed;
        reset_job_speed(job);
    }
    state.add_notification(
        NotificationSeverity::Error,
        failure_title,
        reason.to_string(),
        vec![
            NotificationAction::Retry(job_id.clone()),
            NotificationAction::SkipAndContinue(job_id.clone()),
            NotificationAction::AbortAll(job_id.clone()),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PendingUndoAction;
    use crate::test_support::local_entry;
    use iris_core_domain::types::transfer::JobId;

    #[test]
    fn applied_item_without_installed_path_is_not_journaled() {
        let mut state = AppState::default();
        let job_id = JobId(9_700_000);
        let mut pending = PendingFileOperation::new(
            job_id.clone(),
            vec![PendingFileItem {
                source: local_entry("/src/file.txt", false).object_ref,
                destination_path: "/dst/file.txt".to_owned(),
                installed_path: None,
                undoable: true,
            }],
            false,
            Some(PendingUndoAction::RecordTransfer),
            1,
        );
        pending.current_index = 1;
        state.pending_operation = Some(pending);

        let _ = finish_pending_operation(&mut state);

        assert!(
            !state.undo_journal.can_undo(),
            "the requested destination is not proof of an installed path"
        );
    }
}
