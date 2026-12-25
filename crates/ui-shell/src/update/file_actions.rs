mod batch_rename;
mod context_menu;
mod undo;
use super::file_ops;
use super::file_ops::*;
use super::undo_ops::*;
use super::update;
use crate::i18n::{capture_locale, tr, tr_with, tr_with_locale, LocaleSnapshot};
use crate::messages::Message;
use crate::runtime::{
    app_runtime, BackendErrorGuidance, CreatedFolder, DeleteModes, TransferFailure,
    TransferWriteOutcome, STALE_TRANSFER_DISPATCH,
};
use crate::state::{
    AppState, BatchRenameDialogState, BatchRenameEntry, BatchRenameMode, BatchRenamePreviewItem,
    ClipboardContent, ContextMenuKind, ContextMenuState, DialogState, NotificationAction,
    NotificationSeverity,
};
use crate::undo::{UndoItem, UndoOpKind, UndoableOp};
use batch_rename::{
    active_batch_rename_dialog, batch_rename_operations, begin_batch_rename, run_batch_rename,
    update_batch_rename_dialog,
};
use chrono::{DateTime, Local};
use fluent_bundle::FluentValue;
use iced::Task;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::transfer::JobState;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

fn create_folder_completion_task(
    operation: impl Future<Output = Result<CreatedFolder, String>> + Send + 'static,
) -> Task<Message> {
    let failure_title = tr("notification-create-folder-failed-title");
    Task::perform(operation, move |result| Message::CreateFolderCompleted {
        failure_title,
        result,
    })
}

fn refresh_created_folder_parent(state: &mut AppState, path: &Path) -> Task<Message> {
    let Some(parent) = path.parent() else {
        return Task::none();
    };
    let panes = if state.dual_pane_enabled { 0..2 } else { 0..1 };
    let mut tasks = Vec::new();
    for pane in panes {
        if Path::new(&state.pane(pane).current_path) == parent {
            tasks.push(super::interactions::refresh_pane(state, pane));
        }
    }
    Task::batch(tasks)
}

pub(super) fn refresh_after_replay(state: &mut AppState, op: &UndoableOp) -> Task<Message> {
    if let (UndoOpKind::CreateDriveFolder { .. }, [item]) = (&op.kind, op.items.as_slice()) {
        return refresh_created_folder_parent(state, &item.destination_path);
    }
    update(state, Message::Refresh)
}

pub(super) fn handle(state: &mut AppState, message: Message) -> Task<Message> {
    match message {
        Message::CopySelected => {
            let pi = state.active_pane;
            let refs = state.pane(pi).selected_object_refs();
            if !refs.is_empty() {
                state.clipboard = Some(ClipboardContent::Copy(refs));
            }
        }
        Message::CutSelected => {
            let pi = state.active_pane;
            let refs = state.pane(pi).selected_object_refs();
            if !refs.is_empty() {
                state.clipboard = Some(ClipboardContent::Cut(refs));
            }
        }
        Message::Paste => {
            if let Some(ref clipboard) = state.clipboard {
                let (refs, is_move) = match clipboard {
                    ClipboardContent::Copy(refs) => (refs.clone(), false),
                    ClipboardContent::Cut(refs) => (refs.clone(), true),
                };
                if !refs.is_empty() {
                    let directory = Path::new(&state.active_pane().current_path);
                    let items = match pending_transfer_items(refs, directory) {
                        Ok(items) => items,
                        Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
                    };
                    let task = start_pending_file_operation(state, items, is_move);

                    if is_move {
                        state.clipboard = None;
                    }
                    return task;
                }
            }
        }
        Message::DeleteSelected => {
            let pi = state.active_pane;
            let refs = state.pane(pi).selected_object_refs();
            let names = state.pane(pi).selected_names();
            if !refs.is_empty() {
                let modes = match app_runtime().delete_modes(&refs) {
                    Ok(modes) => modes,
                    Err(error) => {
                        state.add_notification(
                            NotificationSeverity::Error,
                            tr("notification-delete-failed-title"),
                            error,
                            vec![NotificationAction::Dismiss],
                        );
                        return Task::none();
                    }
                };
                let (use_trash, can_choose_mode) = delete_dialog_modes(modes);
                state.active_dialog = Some(DialogState::DeleteConfirmation {
                    targets: refs,
                    target_names: names,
                    use_trash,
                    can_choose_mode,
                });
            }
        }
        m @ (Message::Undo
        | Message::ConfirmRemoteUndo
        | Message::Redo
        | Message::RecordUndoOp { .. }
        | Message::UndoCompleted { .. }
        | Message::RedoCompleted { .. }) => return undo::handle(state, m),
        Message::OpenSelected => {
            let pi = state.active_pane;
            let refs = state.pane(pi).selected_object_refs();
            if !refs.is_empty() {
                return Task::batch(refs.into_iter().map(open_object_task));
            }
        }
        Message::CreateFolder => {
            state.active_dialog = Some(DialogState::CreateFolder {
                input_value: String::new(),
            });
        }
        Message::Rename(index) => {
            let pi = state.active_pane;
            state.active_dialog = None;
            if let Some(target) = state.pane_mut(pi).begin_inline_rename(index) {
                let input_id = crate::app::ids::inline_rename_input_id(pi, &target.display_path);
                return Task::batch([
                    iced::widget::operation::focus(input_id.clone()),
                    iced::widget::operation::select_all(input_id),
                ]);
            }
        }
        Message::BatchRenameSelected => {
            begin_batch_rename(state);
        }
        Message::BatchRenameModeChanged(mode) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.mode = mode;
            });
        }
        Message::BatchRenamePatternChanged(value) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.pattern_input = value;
            });
        }
        Message::BatchRenameReplacementChanged(value) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.replacement_input = value;
            });
        }
        Message::BatchRenameStartChanged(value) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.start_input = value;
            });
        }
        Message::BatchRenameNumberFirstChanged(value) => {
            update_batch_rename_dialog(state, |dialog| dialog.number_first = value);
        }
        Message::BatchRenameSeparatorChanged(value) => {
            update_batch_rename_dialog(state, |dialog| dialog.separator_input = value);
        }
        Message::BatchRenamePaddingChanged(value) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.padding_input = value;
            });
        }
        Message::BatchRenameDateFormatChanged(value) => {
            update_batch_rename_dialog(state, |dialog| {
                dialog.date_format_input = value;
            });
        }
        Message::PerformBatchRename => {
            let Some(dialog) = active_batch_rename_dialog(state).cloned() else {
                return Task::none();
            };
            if !dialog.can_apply() {
                return Task::none();
            }
            let operations = batch_rename_operations(&dialog);
            if operations.is_empty() {
                return Task::none();
            }
            state.active_dialog = None;
            let locale = capture_locale();
            let guidance = app_runtime().backend_error_guidance();
            return Task::perform(run_batch_rename(operations, guidance, locale), |result| {
                Message::BatchRenameCompleted {
                    items: result.items,
                    failures: result.failures,
                    failure_title: result.failure_title,
                    failure_message: result.failure_message,
                }
            });
        }
        Message::RenameCompleted {
            original_path,
            renamed_path,
            failure_title,
            result,
        } => {
            match result {
                Err(e) => state.add_notification(
                    NotificationSeverity::Error,
                    failure_title,
                    e,
                    vec![NotificationAction::Dismiss],
                ),
                Ok(receipt) => {
                    return Task::batch([
                        record_undo_op_task(
                            UndoOpKind::Rename,
                            vec![UndoItem::installed(original_path, renamed_path, receipt)],
                        ),
                        update(state, Message::Refresh),
                    ])
                }
            }
            return update(state, Message::Refresh);
        }
        Message::BatchRenameCompleted {
            items,
            failures,
            failure_title,
            failure_message,
        } => {
            if !failures.is_empty() {
                state.add_notification(
                    if items.is_empty() {
                        NotificationSeverity::Error
                    } else {
                        NotificationSeverity::Warning
                    },
                    failure_title,
                    failure_message,
                    vec![NotificationAction::Dismiss],
                );
            }
            let mut tasks = vec![update(state, Message::Refresh)];
            if !items.is_empty() {
                tasks.push(record_undo_op_task(UndoOpKind::Rename, items));
            }
            return Task::batch(tasks);
        }
        Message::PerformCreateFolder(name) => {
            let current_path = state.active_pane().current_path.clone();
            if app_runtime()
                .create_folder_name_error(&current_path, &name)
                .is_some()
            {
                // The dialog shows the problem and keeps Create disabled.
                return Task::none();
            }
            state.active_dialog = None;
            let guidance = app_runtime().backend_error_guidance();
            return create_folder_completion_task(async move {
                app_runtime()
                    .create_folder(&current_path, &name, &guidance)
                    .await
            });
        }
        Message::CreateFolderCompleted {
            failure_title,
            result,
        } => match result {
            Ok(created) => {
                let (kind, item) = created_folder_undo(created);
                let refresh = refresh_created_folder_parent(state, &item.destination_path);
                return Task::batch([record_undo_op_task(kind, vec![item]), refresh]);
            }
            Err(error) => {
                state.add_notification(
                    NotificationSeverity::Error,
                    failure_title,
                    error,
                    vec![NotificationAction::Dismiss],
                );
                return update(state, Message::Refresh);
            }
        },
        m @ Message::PerformDelete => {
            return handle_perform_delete(state, m);
        }
        Message::OpenObjectCompleted(Err(error)) => {
            state.add_notification(
                NotificationSeverity::Error,
                tr("notification-open-default-app-failed-title"),
                error,
                vec![NotificationAction::Dismiss],
            );
        }
        Message::DeleteCompleted {
            trashed_items,
            failure_title,
            result,
        } => {
            if let Err(error) = result {
                state.add_notification(
                    NotificationSeverity::Error,
                    failure_title,
                    error,
                    vec![NotificationAction::Dismiss],
                );
            }
            record_undo_op(state, UndoOpKind::TrashDelete, trashed_items);
            return update(state, Message::Refresh);
        }
        m @ Message::RsyncBatchCompleted(..) => {
            return handle_rsync_batch_completed(state, m);
        }
        m @ Message::DriveTransferReceiptsCompleted(..) => {
            return handle_drive_transfer_receipts_completed(state, m);
        }
        m @ Message::PendingItemCompleted(..) => {
            return handle_pending_item_completed(state, m);
        }
        m @ Message::ConflictCheckCompleted(..) => {
            return handle_conflict_check_completed(state, m);
        }
        Message::SetDeleteUseTrash(use_trash) => {
            if let Some(DialogState::DeleteConfirmation {
                use_trash: current,
                can_choose_mode,
                ..
            }) = &mut state.active_dialog
            {
                if *can_choose_mode {
                    *current = use_trash;
                }
            }
        }
        m @ (Message::OpenItemContextMenu { .. }
        | Message::OpenSidebarContextMenu { .. }
        | Message::OpenTabContextMenu { .. }
        | Message::CloseContextMenu
        | Message::ItemActionOpen
        | Message::ItemActionCopy
        | Message::ItemActionCut
        | Message::ItemActionRename
        | Message::ItemActionDelete
        | Message::SidebarContextOpen
        | Message::SidebarContextOpenInNewWindow) => return context_menu::handle(state, m),
        #[cfg(windows)]
        Message::RetainedMoveReady(job_id, item, result, supersedes) => {
            return handle_retained_move_ready(state, job_id, item, result, supersedes);
        }
        #[cfg(windows)]
        Message::ConfirmRetainedMove(job_id) => {
            return handle_retained_move_confirm(state, job_id);
        }
        _ => {}
    };
    Task::none()
}

fn delete_dialog_modes(modes: DeleteModes) -> (bool, bool) {
    (
        modes.can_trash,
        modes.can_trash && modes.can_permanently_delete,
    )
}

fn can_record_local_trash_undo(targets: &[ObjectRef]) -> bool {
    !targets.is_empty()
        && targets.iter().all(|target| {
            let id = target.key.backend_id.0.as_str();
            id == "local" || id.starts_with("local:")
        })
}

#[cfg(test)]
mod delete_policy_tests {
    use super::*;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    fn target(backend_id: &str) -> ObjectRef {
        ObjectRef {
            key: ObjectKey {
                backend_id: BackendId(backend_id.into()),
                stable_id: StableId("item".into()),
            },
            parent_stable_id: Some(StableId("parent".into())),
            display_path: "/item".into(),
            context: None,
            local_path_is_lossy: false,
        }
    }

    #[test]
    fn delete_dialog_uses_trash_capability_and_local_undo_stays_local() {
        assert_eq!(
            delete_dialog_modes(DeleteModes {
                can_trash: true,
                can_permanently_delete: true,
            }),
            (true, true),
        );
        assert_eq!(
            delete_dialog_modes(DeleteModes {
                can_trash: true,
                can_permanently_delete: false,
            }),
            (true, false),
        );
        assert_eq!(
            delete_dialog_modes(DeleteModes {
                can_trash: false,
                can_permanently_delete: true,
            }),
            (false, false),
        );
        assert!(can_record_local_trash_undo(&[target("local")]));
        assert!(can_record_local_trash_undo(&[target("local:C:")]));
        assert!(!can_record_local_trash_undo(&[target("onedrive:account")]));
    }
}

fn handle_perform_delete(state: &mut AppState, message: Message) -> Task<Message> {
    let Message::PerformDelete = message else {
        return Task::none();
    };
    let delete_info = if let Some(DialogState::DeleteConfirmation {
        targets, use_trash, ..
    }) = &state.active_dialog
    {
        Some((targets.clone(), *use_trash))
    } else {
        None
    };

    state.active_dialog = None;
    if let Some((targets, use_trash)) = delete_info {
        let failure_title = tr("notification-delete-failed-title");
        state.active_pane_mut().clear_selection();
        // Trash bypasses the adapter and flattens refs into paths for undo.
        if let Some(error) = targets
            .iter()
            .find_map(|target| target.ensure_operable().err())
        {
            return Task::done(Message::DeleteCompleted {
                trashed_items: Vec::new(),
                failure_title,
                result: Err(error.to_string()),
            });
        }
        if use_trash && can_record_local_trash_undo(&targets) {
            let paths = targets
                .iter()
                .map(|target| PathBuf::from(&target.display_path))
                .collect();
            return Task::perform(trash_paths_for_undo(paths), move |result| match result {
                Ok(outcome) => {
                    let result = outcome.failure_message().map_or(Ok(()), Err);
                    Message::DeleteCompleted {
                        trashed_items: outcome.items,
                        failure_title,
                        result,
                    }
                }
                Err(error) => Message::DeleteCompleted {
                    trashed_items: Vec::new(),
                    failure_title,
                    result: Err(error),
                },
            });
        }
        let guidance = app_runtime().backend_error_guidance();
        return Task::perform(
            async move {
                app_runtime()
                    .delete_objects(&targets, use_trash, &guidance)
                    .await
            },
            move |result| Message::DeleteCompleted {
                trashed_items: Vec::new(),
                failure_title,
                result,
            },
        );
    }
    state.active_pane_mut().clear_selection();
    update(state, Message::Refresh)
}

fn handle_rsync_batch_completed(state: &mut AppState, message: Message) -> Task<Message> {
    let Message::RsyncBatchCompleted(job_id, item_count, dispatch_generation, result) = message
    else {
        return Task::none();
    };
    // A batch task dispatched before cancellation must not update the resumed job.
    if app_runtime().cancel_generation(&job_id) != dispatch_generation {
        return Task::none();
    }
    match result {
        Ok(item_result) if item_result.files_completed > 0 => {
            // rsync transferred everything.
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                job.progress.files_completed += item_result.files_completed;
                job.progress.bytes_completed += item_result.bytes_completed;
                update_job_speed(job);
            }
            if let Some(pending) = &mut state.pending_operation {
                if pending.job_id == job_id {
                    pending.in_flight = pending.in_flight.saturating_sub(1);
                    // The batch branch of `process_pending_operation` excludes Rename
                    // and Skip, so every item it sent is installed at exactly its requested
                    // destination. Local copies can be undone by path; mapped remote copies
                    // need per-object revision guards and must remain in place.
                    if let Some(first) = pending.current_index.checked_sub(item_count) {
                        let range = first..pending.current_index;
                        let is_move = pending.is_move;
                        // An overwrite batch reports only aggregate success and retains no
                        // previous destination contents, so its Copy entries cannot be undone.
                        let copy_overwrite_batch = !is_move
                            && matches!(
                                pending.remember_resolution.as_ref(),
                                Some(&ConflictResolution::Overwrite)
                            );
                        let remote_copy_destinations = pending
                            .items
                            .get(range.clone())
                            .map(|batch| {
                                batch
                                    .iter()
                                    .map(|item| {
                                        !is_move
                                            && app_runtime()
                                                .has_remote_destination_transport_mapping(
                                                    Path::new(&item.destination_path),
                                                )
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if let Some(batch) = pending.items.get_mut(range) {
                            for (item, remote_destination) in
                                batch.iter_mut().zip(&remote_copy_destinations)
                            {
                                item.installed_path = Some(item.destination_path.clone());
                                item.undoable =
                                    is_move || (!remote_destination && !copy_overwrite_batch);
                            }
                        }
                        pending.copy_undo_unavailable |= copy_overwrite_batch
                            || remote_copy_destinations.iter().any(|remote| *remote);
                    }
                }
            }
            process_pending_operation(state)
        }
        _ => {
            // rsync unavailable or failed: rewind current_index and fall back to the normal path.
            if let Some(pending) = &mut state.pending_operation {
                if pending.job_id == job_id {
                    pending.current_index -= item_count;
                    pending.in_flight = pending.in_flight.saturating_sub(1);
                    pending.rsync_failed = true; // do not retry rsync
                }
            }
            process_pending_operation(state)
        }
    }
}

fn handle_drive_transfer_receipts_completed(
    state: &mut AppState,
    message: Message,
) -> Task<Message> {
    let Message::DriveTransferReceiptsCompleted(items, completion) = message else {
        return Task::none();
    };
    // Record even when a later directory child failed or the enclosing job was canceled.
    for item in items {
        let kind = if let Some(receipt) = &item.drive_transfer_move {
            if let Message::PendingItemCompleted(job_id, index, generation, Err(_)) =
                completion.as_ref()
            {
                if let Some(pending) = state.pending_operation.as_mut().filter(|pending| {
                    pending.job_id == *job_id
                        && app_runtime().cancel_generation(job_id) == *generation
                }) {
                    pending.drive_move_retries.insert(*index, receipt.clone());
                }
            }
            UndoOpKind::DriveTransferMove
        } else if item
            .drive_overwrite
            .as_ref()
            .is_some_and(crate::runtime::drive_overwrite::DriveOverwrite::is_move)
        {
            UndoOpKind::DriveMoveOverwrite
        } else {
            UndoOpKind::DriveOverwrite
        };
        record_undo_op(state, kind, vec![item]);
    }
    handle(state, *completion)
}

fn handle_pending_item_completed(state: &mut AppState, message: Message) -> Task<Message> {
    let Message::PendingItemCompleted(job_id, index, dispatch_generation, result) = message else {
        return Task::none();
    };
    // A completion can be queued before Cancel/Resume but applied after it.
    let superseded = app_runtime().cancel_generation(&job_id) != dispatch_generation;
    let currently_canceled = state
        .jobs
        .iter()
        .any(|job| job.id == job_id && job.state == JobState::Canceled);
    if superseded && !currently_canceled {
        return Task::none();
    }

    let is_current_job = state
        .pending_operation
        .as_ref()
        .is_some_and(|pending| pending.job_id == job_id);
    match result {
        Ok(item_result) => {
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                // Skipped files are done too, so progress still reaches the total.
                job.progress.files_completed += 1;
                job.progress.bytes_completed += item_result.bytes_completed;
                // Estimate bytes_total from the average of the completed files.
                if job.progress.bytes_total.is_none() && job.progress.files_completed > 0 {
                    if let Some(files_total) = job.progress.files_total {
                        let avg_per_file =
                            job.progress.bytes_completed / job.progress.files_completed;
                        job.progress.bytes_total = Some(avg_per_file * files_total);
                    }
                }
                update_job_speed(job);
            }
            if !is_current_job {
                return Task::none();
            }
            let drive_overwrite_undo_recorded = item_result.drive_overwrite_undo_recorded;
            let remote_copy_without_guard = item_result.applied
                && item_result.copy_undo_guard.is_none()
                && state
                    .pending_operation
                    .as_ref()
                    .filter(|pending| pending.job_id == job_id && !pending.is_move)
                    .and_then(|pending| pending.items.get(index))
                    .is_some_and(|item| {
                        is_remote_undo_path(Path::new(&item.destination_path))
                            || app_runtime().has_remote_destination_transport_mapping(Path::new(
                                &item.destination_path,
                            ))
                    });
            if let Some(pending) = &mut state.pending_operation {
                if drive_overwrite_undo_recorded {
                    pending.drive_overwrite_receipts.insert(index);
                } else {
                    pending.drive_overwrite_receipts.remove(&index);
                }
                pending.copy_undo_unavailable |= !drive_overwrite_undo_recorded
                    && (remote_copy_without_guard
                        || (item_result.applied && !item_result.undoable && !pending.is_move));
                pending.failure_titles.remove(&index);
                pending.drive_move_retries.remove(&index);
                if !item_result.applied {
                    pending.mark_skipped(index);
                } else if let Some(item) = pending.items.get_mut(index) {
                    item.installed_path = item_result.installed_path.clone();
                    item.undoable = item_result.undoable && !remote_copy_without_guard;
                    if let Some(receipt) = item_result.exact_move {
                        pending.exact_moves.insert(index, receipt);
                    }
                    if let Some(guard) = item_result.copy_undo_guard {
                        pending.copy_undo_guards.insert(index, guard);
                    }
                }
                pending.in_flight = pending.in_flight.saturating_sub(1);
            }
            return process_pending_operation(state);
        }
        Err(failure) if failure.is_cancellation() => {
            if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
                job.state = JobState::Canceled;
                reset_job_speed(job);
            }
            if is_current_job {
                // A cancellation reported by the runtime bypasses cancel_job_state.
                // This item's outcome is settled; siblings may still be outstanding.
                if let Some(pending) = &mut state.pending_operation {
                    pending.in_flight = pending.in_flight.saturating_sub(1);
                }
                // Settling a cancelled item says nothing about its destination. Only an
                // explicit no-write proof may restore a popped replay entry; a write or
                // an ambiguous destination leaves the journal untouched.
                if matches!(
                    &failure,
                    TransferFailure::Canceled(TransferWriteOutcome::NoWrite)
                ) {
                    let replay = state
                        .pending_operation
                        .as_ref()
                        .map(replay_entry_to_restore)
                        .unwrap_or_default();
                    restore_replay_entry(state, replay);
                }
                state.pending_operation = None;
            }
            return Task::none();
        }
        Err(failure) if failure.message() == STALE_TRANSFER_DISPATCH => {
            // This dispatch was never admitted to the resumed operation.
            return Task::none();
        }
        Err(failure) => {
            let Some(pending) = state
                .pending_operation
                .as_mut()
                .filter(|pending| pending.job_id == job_id)
            else {
                return Task::none();
            };
            let failure_title = pending
                .failure_titles
                .remove(&index)
                .unwrap_or_else(|| tr("file-operation-failed-title"));
            pending.in_flight = pending.in_flight.saturating_sub(1);
            pending.failed.push(index);
            // Transfers already running finish; nothing new starts until the user
            // decides. One notification covers every failure of the job.
            if pending.failed.len() == 1 {
                fail_pending_job(state, &job_id, failure_title, failure.message());
            }
        }
    }
    Task::none()
}

fn handle_conflict_check_completed(state: &mut AppState, message: Message) -> Task<Message> {
    let Message::ConflictCheckCompleted(job_id, task_index, result) = message else {
        return Task::none();
    };
    let Some(pending) = &mut state.pending_operation else {
        return Task::none();
    };
    if pending.job_id != job_id || pending.next_index() != Some(task_index) {
        return Task::none();
    }
    let failure_title = pending
        .failure_titles
        .remove(&task_index)
        .unwrap_or_else(|| tr("file-operation-failed-title"));
    if result.is_err() {
        // The file cannot even be checked: it fails like a transfer, so Retry checks it
        // again and Skip moves past it.
        let _ = pending.take_next_index();
        pending.failed.push(task_index);
        pending.conflict_check_pending = false;
    }
    match result {
        Ok(Some(conflict)) => {
            if let Some(target) = conflict.drive_target {
                pending.drive_targets.entry(task_index).or_insert(target);
            }
            state.active_dialog = Some(DialogState::Conflict {
                source: conflict.source,
                destination_path: conflict.destination_path,
                source_size: conflict.source_size,
                destination_size: conflict.destination_size,
                source_mtime: conflict.source_mtime,
                destination_mtime: conflict.destination_mtime,
                remember_choice: false,
            });
        }
        Ok(None) => {
            return file_ops::apply_conflict_resolution(state, ConflictResolution::Overwrite);
        }
        Err(error) => {
            fail_pending_job(state, &job_id, failure_title, &error);
        }
    }
    Task::none()
}

/// Windows-only retained Move consent resolution.
#[cfg(windows)]
fn handle_retained_move_ready(
    state: &mut AppState,
    job_id: iris_core_domain::types::transfer::JobId,
    item: crate::state::PendingFileItem,
    result: Result<(String, String, String), String>,
    supersedes: Option<iris_core_domain::types::transfer::JobId>,
) -> iced::Task<crate::messages::Message> {
    use crate::state::DialogState;

    if state.retained_move_preparing != Some(job_id.clone()) {
        // Stale prompt: drop any captured proposal, releasing pins/reservation.
        if result.is_ok() {
            app_runtime().remove_retained_move_proposal(&job_id);
        }
        return iced::Task::none();
    }
    state.retained_move_preparing = None;
    match result {
        Ok((source, destination, recovery)) => {
            // The live failed operation stays installed while the fresh prompt
            // resolves; only a different job's pending (or any open dialog)
            // makes this proposal stale.
            let own_pending = match (&state.pending_operation, &supersedes) {
                (None, _) => true,
                (Some(pending), Some(superseded)) => pending.job_id == *superseded,
                (Some(_), None) => false,
            };
            if !own_pending || state.active_dialog.is_some() {
                app_runtime().remove_retained_move_proposal(&job_id);
                state.add_notification(
                    NotificationSeverity::Error,
                    tr("retained-move-unavailable-title"),
                    tr("retained-move-superseded-body"),
                    vec![NotificationAction::Dismiss],
                );
                return iced::Task::none();
            }
            state.active_dialog = Some(DialogState::RetainedMoveConfirm {
                job_id,
                source,
                destination,
                recovery,
                item,
                supersedes,
            });
            iced::Task::none()
        }
        Err(error) => {
            // Reservation or pinning failed closed. A retained Move must never
            // silently degrade to ordinary copy-delete, so fail without writes.
            app_runtime().remove_retained_move_proposal(&job_id);
            state.add_notification(
                NotificationSeverity::Error,
                tr("retained-move-unavailable-title"),
                tr_with("retained-move-unavailable-body", &[("error", error.into())]),
                vec![NotificationAction::Dismiss],
            );
            iced::Task::none()
        }
    }
}

/// Windows-only retained Move confirmation: hand the stored proposal into the
/// existing job lifecycle with `Fail` semantics and the job's own
/// `TransferControl`/progress.
#[cfg(windows)]
fn handle_retained_move_confirm(
    state: &mut AppState,
    job_id: iris_core_domain::types::transfer::JobId,
) -> iced::Task<crate::messages::Message> {
    use crate::messages::{JobMessage, Message};
    use crate::state::{
        DialogState, JobDisplayInfo, PendingFileOperation, PendingUndoAction, RetainedRetryBackup,
    };
    use iris_core_domain::types::options::ConflictResolution;
    use iris_core_domain::types::transfer::JobState;

    let (item, supersedes) = match &state.active_dialog {
        Some(DialogState::RetainedMoveConfirm {
            job_id: dialog_job,
            item,
            supersedes,
            ..
        }) if dialog_job == &job_id => (item.clone(), supersedes.clone()),
        _ => return iced::Task::none(),
    };
    // The live failed operation stays installed until fresh consent confirms;
    // accepting replaces it only when nothing is pending or the pending is the
    // superseded job this prompt retries. Any other pending stays stale.
    let own_pending = match (&state.pending_operation, &supersedes) {
        (None, _) => true,
        (Some(pending), Some(superseded)) => pending.job_id == *superseded,
        (Some(_), None) => false,
    };
    if !own_pending {
        // Stale confirm: a newer operation owns the lifecycle; drop the prompt.
        app_runtime().remove_retained_move_proposal(&job_id);
        state.active_dialog = None;
        state.add_notification(
            NotificationSeverity::Error,
            tr("retained-move-unavailable-title"),
            tr("retained-move-superseded-body"),
            vec![NotificationAction::Dismiss],
        );
        return iced::Task::none();
    }
    state.active_dialog = None;
    // Fresh consent confirmed: the replacement owns the lifecycle now. The
    // superseded retained job is left untouched here; it is superseded only
    // after the replacement is durably stored (see the blocking persist task
    // below and the `RetainedReplacementPersisted` handler).
    let description = crate::i18n::tr_with("file-operation-move-items", &[("count", 1.into())]);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: description.clone(),
        state: JobState::Running,
        progress: iris_core_domain::types::progress::ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    let max_in_flight =
        crate::update::file_ops::max_concurrent_transfers_for_items(std::slice::from_ref(&item));
    let persisted_items = vec![item.clone()];
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        max_in_flight,
    );
    // The retained relay is always no-replace; the existing lifecycle still
    // provides cancellation, progress and failure handling.
    pending.remember_resolution = Some(ConflictResolution::Fail);
    pending.retained_move = true;
    // Stash the superseded live failed operation before overwriting it, so a
    // later persist failure can restore Retry. Only in the supersede-own-pending
    // case; a stale backup is overwritten here, never resurrected elsewhere.
    if let Some(old) = supersedes.as_ref() {
        if state
            .pending_operation
            .as_ref()
            .is_some_and(|current| current.job_id == *old)
        {
            if let Some(current) = state.pending_operation.as_ref() {
                state.retained_retry_backup = Some(RetainedRetryBackup {
                    replacement_job_id: job_id.clone(),
                    saved: Box::new(current.clone()),
                });
            }
        }
    }
    state.pending_operation = Some(pending);
    // Durable ordering: the superseded retained job is canceled strictly after
    // the replacement is persisted, inside the same blocking task. Canceling
    // first would lose both jobs on a crash or persist failure in between. A
    // crash between persist-success and cancel is safe by design: both jobs
    // remain in the store, both retained-flagged fail closed in the driver,
    // and fresh consent's destination-absent gate prevents double moves.
    iced::Task::perform(
        async move {
            let task_job_id = job_id.clone();
            let task_supersedes = supersedes.clone();
            let result = tokio::task::spawn_blocking(move || {
                let persisted_ok = app_runtime().persist_retained_replacement(
                    &task_job_id,
                    &description,
                    &persisted_items,
                    &task_supersedes,
                );
                (task_job_id, task_supersedes, persisted_ok)
            })
            .await;
            match result {
                Ok(output) => output,
                Err(error) => {
                    tracing::warn!(
                        "failed to persist transfer job; it cannot resume after restart: {error}"
                    );
                    (job_id, supersedes, false)
                }
            }
        },
        |(job_id, supersedes, persisted_ok)| {
            Message::Job(JobMessage::RetainedReplacementPersisted {
                job_id,
                supersedes,
                persisted_ok,
            })
        },
    )
}

pub(super) fn sidebar_context_target_path(state: &AppState) -> Option<String> {
    match state.context_menu.as_ref() {
        Some(ContextMenuState {
            kind: ContextMenuKind::SidebarItem { group, item, .. },
            ..
        }) => state
            .sidebar_groups
            .get(*group)
            .and_then(|sidebar_group| sidebar_group.items.get(*item))
            .map(|sidebar_item| sidebar_item.path.clone()),
        _ => None,
    }
}

pub(super) fn tab_context_target_name(state: &AppState, pane: usize, tab: usize) -> String {
    let Some(path) = state
        .pane_tabs(pane)
        .tabs()
        .get(tab)
        .map(|tab| tab.current_path.as_str())
    else {
        return tr("tab-untitled");
    };
    if path.is_empty() {
        return tr("tab-untitled");
    }
    let display_path = app_runtime().format_display_path(path);
    Path::new(&display_path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(display_path.as_str())
        .to_string()
}

#[cfg(test)]
mod tests;
