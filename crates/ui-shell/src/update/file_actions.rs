use super::file_ops;
use super::file_ops::*;
use super::undo_ops::*;
use super::update;
use crate::i18n::{capture_locale, tr, tr_with, tr_with_locale, LocaleSnapshot};
use crate::messages::{Message, PaneMessage, SidebarMessage};
use crate::runtime::{
    app_runtime, is_google_drive_backend_id, BackendErrorGuidance, CreatedFolder, TransferFailure,
    TransferWriteOutcome, STALE_TRANSFER_DISPATCH,
};
use crate::state::{
    AppState, BatchRenameDialogState, BatchRenameEntry, BatchRenameMode, BatchRenamePreviewItem,
    ClipboardContent, ContextMenuKind, ContextMenuState, DialogState, NotificationAction,
    NotificationSeverity,
};
use crate::undo::{UndoItem, UndoOpKind, UndoableOp};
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

#[derive(Clone, Debug)]
struct BatchRenameOperation {
    target: ObjectRef,
    new_name: String,
    original_path: PathBuf,
    renamed_path: PathBuf,
}

#[derive(Clone, Debug)]
struct BatchRenameRunResult {
    items: Vec<UndoItem>,
    failures: Vec<String>,
    failure_title: String,
    failure_message: String,
}

fn begin_batch_rename(state: &mut AppState) {
    let pane_idx = state.active_pane;
    let pane = state.pane(pane_idx);
    let mut indices = pane.selected_indices.iter().copied().collect::<Vec<_>>();
    indices.sort_by_key(|index| pane.visible_position(*index).unwrap_or(*index as usize));

    let items = indices
        .into_iter()
        .filter_map(|index| pane.entry(index))
        .map(|entry| BatchRenameEntry {
            target: entry.object_ref.clone(),
            original_name: entry.name.clone(),
            original_path: PathBuf::from(&entry.object_ref.display_path),
            mtime: entry.mtime,
        })
        .collect::<Vec<_>>();
    if items.len() < 2 {
        return;
    }

    let existing_paths = pane
        .entries
        .iter()
        .map(|entry| PathBuf::from(&entry.object_ref.display_path))
        .collect::<Vec<_>>();
    let mut dialog = BatchRenameDialogState {
        pane: pane_idx,
        items,
        existing_paths,
        mode: BatchRenameMode::NumberSequence,
        pattern_input: String::new(),
        replacement_input: String::new(),
        start_input: "1".to_string(),
        number_first: false,
        separator_input: String::new(),
        padding_input: "2".to_string(),
        max_padding: state.batch_rename_max_padding,
        date_format_input: "%Y%m%d".to_string(),
        preview: Vec::new(),
        error_message: None,
    };
    refresh_batch_rename_preview(&mut dialog);
    state.active_dialog = Some(DialogState::BatchRename { state: dialog });
}

fn active_batch_rename_dialog(state: &AppState) -> Option<&BatchRenameDialogState> {
    match &state.active_dialog {
        Some(DialogState::BatchRename { state }) => Some(state),
        _ => None,
    }
}

fn active_batch_rename_dialog_mut(state: &mut AppState) -> Option<&mut BatchRenameDialogState> {
    match &mut state.active_dialog {
        Some(DialogState::BatchRename { state }) => Some(state),
        _ => None,
    }
}

fn update_batch_rename_dialog(
    state: &mut AppState,
    update: impl FnOnce(&mut BatchRenameDialogState),
) {
    let Some(dialog) = active_batch_rename_dialog_mut(state) else {
        return;
    };
    update(dialog);
    refresh_batch_rename_preview(dialog);
}

fn refresh_batch_rename_preview(dialog: &mut BatchRenameDialogState) {
    let (preview, error_message) = build_batch_rename_preview(dialog);
    dialog.preview = preview;
    dialog.error_message = error_message;
}

fn build_batch_rename_preview(
    dialog: &BatchRenameDialogState,
) -> (Vec<BatchRenamePreviewItem>, Option<String>) {
    match try_batch_rename_preview(dialog) {
        Ok(preview) => (preview, None),
        Err(error) => (
            dialog
                .items
                .iter()
                .map(|item| BatchRenamePreviewItem {
                    original_name: item.original_name.clone(),
                    new_name: item.original_name.clone(),
                    status: Some(error.clone()),
                    blocking: true,
                })
                .collect(),
            Some(error),
        ),
    }
}

fn try_batch_rename_preview(
    dialog: &BatchRenameDialogState,
) -> Result<Vec<BatchRenamePreviewItem>, String> {
    let generator = BatchRenameGenerator::new(dialog)?;
    let existing_paths = dialog
        .existing_paths
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    let mut preview = dialog
        .items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            let new_name = generator.new_name(item, position)?;
            let mut status = None;
            let mut blocking = false;
            if let Some(error) = crate::format::file_name_error(&new_name) {
                status = Some(error);
                blocking = true;
            } else if new_name == item.original_name {
                status = Some(tr("batch-rename-status-unchanged"));
            }
            Ok(BatchRenamePreviewItem {
                original_name: item.original_name.clone(),
                new_name,
                status,
                blocking,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let mut destinations: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (index, (item, preview_item)) in dialog.items.iter().zip(preview.iter()).enumerate() {
        if preview_item.blocking {
            continue;
        }
        destinations
            .entry(item.original_path.with_file_name(&preview_item.new_name))
            .or_default()
            .push(index);
    }

    for (path, indices) in &destinations {
        if indices.len() > 1 {
            for index in indices {
                preview[*index].status = Some(tr("batch-rename-status-duplicate"));
                preview[*index].blocking = true;
            }
            continue;
        }

        let index = indices[0];
        if existing_paths.contains(path) && path != &dialog.items[index].original_path {
            preview[index].status = Some(tr("batch-rename-status-conflict"));
            preview[index].blocking = true;
        }
    }

    Ok(preview)
}

enum BatchRenameGenerator {
    NumberSequence {
        base: String,
        start: i64,
        number_first: bool,
        separator: String,
        padding: usize,
    },
    Replace {
        find: String,
        replacement: String,
    },
    Regex {
        regex: Regex,
        replacement: String,
    },
    Date {
        base: String,
        format: String,
    },
}

impl BatchRenameGenerator {
    fn new(dialog: &BatchRenameDialogState) -> Result<Self, String> {
        match dialog.mode {
            BatchRenameMode::NumberSequence => Ok(Self::NumberSequence {
                base: dialog.replacement_input.clone(),
                start: parse_batch_rename_i64(
                    &dialog.start_input,
                    "batch-rename-error-invalid-start",
                )?,
                number_first: dialog.number_first,
                separator: dialog.separator_input.clone(),
                padding: parse_batch_rename_padding(&dialog.padding_input, dialog.max_padding)?,
            }),
            BatchRenameMode::Replace => {
                if dialog.pattern_input.is_empty() {
                    return Err(tr("batch-rename-error-empty-find"));
                }
                Ok(Self::Replace {
                    find: dialog.pattern_input.clone(),
                    replacement: dialog.replacement_input.clone(),
                })
            }
            BatchRenameMode::Regex => {
                if dialog.pattern_input.is_empty() {
                    return Err(tr("batch-rename-error-empty-regex"));
                }
                let regex = Regex::new(&dialog.pattern_input)
                    .map_err(|error| format!("{}: {error}", tr("batch-rename-error-regex")))?;
                Ok(Self::Regex {
                    regex,
                    replacement: dialog.replacement_input.clone(),
                })
            }
            BatchRenameMode::Date => {
                if dialog.date_format_input.trim().is_empty() {
                    return Err(tr("batch-rename-error-empty-date-format"));
                }
                Ok(Self::Date {
                    base: dialog.replacement_input.clone(),
                    format: dialog.date_format_input.clone(),
                })
            }
        }
    }

    fn new_name(&self, item: &BatchRenameEntry, position: usize) -> Result<String, String> {
        Ok(match self {
            Self::NumberSequence {
                base,
                start,
                padding,
                number_first,
                separator,
            } => {
                let (stem, ext) = split_file_name(&item.original_name);
                let name = if base.is_empty() { &stem } else { base };
                let value = start
                    .checked_add_unsigned(position as u64)
                    .ok_or_else(|| tr("batch-rename-error-invalid-start"))?;
                let number = format_padded_number(value, *padding);
                if *number_first {
                    format!("{number}{separator}{name}{ext}")
                } else {
                    format!("{name}{separator}{number}{ext}")
                }
            }
            Self::Replace { find, replacement } => item.original_name.replace(find, replacement),
            Self::Regex { regex, replacement } => regex
                .replace_all(&item.original_name, replacement.as_str())
                .to_string(),
            Self::Date { base, format } => {
                let (stem, ext) = split_file_name(&item.original_name);
                let mut name = if base.is_empty() { stem } else { base.clone() };
                let timestamp = item.mtime.unwrap_or_else(SystemTime::now);
                let date: DateTime<Local> = DateTime::from(timestamp);
                date.format(format)
                    .write_to(&mut name)
                    .map_err(|_| tr("batch-rename-error-invalid-date-format"))?;
                name.push_str(&ext);
                name
            }
        })
    }
}

fn parse_batch_rename_i64(value: &str, error_key: &str) -> Result<i64, String> {
    value.trim().parse::<i64>().map_err(|_| tr(error_key))
}

fn parse_batch_rename_padding(value: &str, max: u16) -> Result<usize, String> {
    value
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|&width| width <= max)
        .map(usize::from)
        .ok_or_else(|| {
            tr_with(
                "batch-rename-error-invalid-padding",
                &[("max", max.to_string().into())],
            )
        })
}

fn split_file_name(name: &str) -> (String, String) {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let ext = path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    (stem, ext)
}

fn format_padded_number(number: i64, padding: usize) -> String {
    if padding == 0 {
        number.to_string()
    } else if number < 0 {
        format!("-{:0width$}", number.unsigned_abs(), width = padding)
    } else {
        format!("{number:0width$}", width = padding)
    }
}

fn batch_rename_operations(dialog: &BatchRenameDialogState) -> Vec<BatchRenameOperation> {
    dialog
        .items
        .iter()
        .zip(&dialog.preview)
        .filter(|(item, preview)| !preview.blocking && preview.new_name != item.original_name)
        .map(|(item, preview)| BatchRenameOperation {
            target: item.target.clone(),
            new_name: preview.new_name.clone(),
            original_path: item.original_path.clone(),
            renamed_path: item.original_path.with_file_name(&preview.new_name),
        })
        .collect()
}

async fn run_batch_rename(
    operations: Vec<BatchRenameOperation>,
    guidance: Arc<BackendErrorGuidance>,
    locale: LocaleSnapshot,
) -> BatchRenameRunResult {
    let mut items = Vec::new();
    let mut failures = Vec::new();
    for operation in operations {
        match app_runtime()
            .rename_object(&operation.target, &operation.new_name, &guidance)
            .await
        {
            Ok(receipt) => items.push(UndoItem::installed(
                operation.original_path,
                operation.renamed_path,
                receipt,
            )),
            Err(error) => failures.push(format!(
                "{}: {error}",
                operation
                    .original_path
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_else(|| operation.original_path.display().to_string())
            )),
        }
    }
    let failure_title = tr_with_locale(locale, "notification-batch-rename-failed-title", &[]);
    let failure_message = if failures.is_empty() {
        String::new()
    } else {
        batch_rename_failure_message(failures.len(), failures.first(), locale)
    };
    BatchRenameRunResult {
        items,
        failures,
        failure_title,
        failure_message,
    }
}

fn batch_rename_failure_message(
    count: usize,
    first_failure: Option<&String>,
    locale: LocaleSnapshot,
) -> String {
    if count == 1 {
        first_failure
            .cloned()
            .unwrap_or_else(|| tr_with_locale(locale, "notification-batch-rename-failed-body", &[]))
    } else {
        tr_with_locale(
            locale,
            "notification-batch-rename-failed-many",
            &[("count", FluentValue::from(count as i64))],
        )
    }
}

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

fn refresh_after_replay(state: &mut AppState, op: &UndoableOp) -> Task<Message> {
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
                let can_use_trash = refs.iter().all(|r| r.key.backend_id.0.starts_with("local"));
                let drive_trash = refs
                    .iter()
                    .all(|r| is_google_drive_backend_id(&r.key.backend_id));
                state.active_dialog = Some(DialogState::DeleteConfirmation {
                    targets: refs,
                    target_names: names,
                    use_trash: can_use_trash || drive_trash,
                    can_use_trash,
                });
            }
        }
        Message::Undo => {
            let Some(op) = state.undo_journal.peek_undo().cloned() else {
                return Task::none();
            };
            if undo_requires_remote_confirmation(&op) {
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
                    op,
                });
                return Task::none();
            }
            let Some(op) = state.undo_journal.pop_undo() else {
                return Task::none();
            };
            return perform_undo(state, op);
        }
        Message::ConfirmRemoteUndo => {
            let expected_op = match &state.active_dialog {
                Some(DialogState::RemoteUndoConfirmation { op, .. }) => Some(op.clone()),
                _ => None,
            };
            state.active_dialog = None;
            let Some(expected_op) = expected_op else {
                return Task::none();
            };
            let Some(op) = state.undo_journal.pop_undo() else {
                return Task::none();
            };
            if op != expected_op {
                state.undo_journal.push_undo_from_redo(op);
                return Task::none();
            }
            return perform_undo(state, expected_op);
        }
        Message::Redo => {
            let Some(op) = state.undo_journal.pop_redo() else {
                return Task::none();
            };
            return perform_redo(state, op);
        }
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
        Message::PerformDelete => {
            let delete_info = if let Some(DialogState::DeleteConfirmation {
                targets,
                use_trash,
                can_use_trash,
                ..
            }) = &state.active_dialog
            {
                Some((targets.clone(), *use_trash, *can_use_trash))
            } else {
                None
            };

            state.active_dialog = None;
            if let Some((targets, use_trash, can_use_trash)) = delete_info {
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
                if use_trash && can_use_trash {
                    let paths = targets
                        .iter()
                        .map(|target| PathBuf::from(&target.display_path))
                        .collect();
                    return Task::perform(trash_paths_for_undo(paths), move |result| {
                        let trashed_items = result.clone().unwrap_or_default();
                        Message::DeleteCompleted {
                            trashed_items,
                            failure_title,
                            result: result.map(|_| ()),
                        }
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
            return update(state, Message::Refresh);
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
            if let Err(e) = result {
                state.add_notification(
                    NotificationSeverity::Error,
                    failure_title,
                    e,
                    vec![NotificationAction::Dismiss],
                );
            } else if !trashed_items.is_empty() {
                return Task::batch([
                    record_undo_op_task(UndoOpKind::TrashDelete, trashed_items),
                    update(state, Message::Refresh),
                ]);
            }
            return update(state, Message::Refresh);
        }
        Message::RecordUndoOp { kind, items } => {
            record_undo_op(state, kind, items);
        }
        Message::UndoCompleted {
            op,
            redo_op,
            failure_title,
            result,
        } => {
            let refresh = refresh_after_replay(state, &op);
            match result {
                Ok(()) => {
                    if let Some(redo_op) = redo_op {
                        state.undo_journal.push_redo(redo_op);
                    }
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-undo-completed-title"),
                        undo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    // A partial Rename replay reports the moved items in the
                    // opposite slot and keeps failed/unattempted items in `op`.
                    if op.kind == UndoOpKind::Rename {
                        if let Some(moved) = redo_op {
                            if !moved.items.is_empty() {
                                state.undo_journal.push_redo(moved);
                            }
                            state.undo_journal.push_undo_from_redo(op);
                        }
                    } else {
                        // The failed undo did not happen; keep it available for a retry.
                        state.undo_journal.push_undo_from_redo(op);
                    }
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
            let refresh = refresh_after_replay(state, undo_op.as_ref().unwrap_or(&op));
            match result {
                Ok(()) => {
                    if let Some(undo_op) = undo_op {
                        state.undo_journal.push_undo_from_redo(undo_op);
                    }
                    state.add_notification(
                        NotificationSeverity::Info,
                        tr("notification-redo-completed-title"),
                        redo_success_message(&op),
                        vec![NotificationAction::Dismiss],
                    );
                }
                Err(error) => {
                    // A partial Rename replay reports the moved items in the
                    // opposite slot and keeps failed/unattempted items in `op`.
                    if op.kind == UndoOpKind::Rename {
                        if let Some(moved) = undo_op {
                            if !moved.items.is_empty() {
                                state.undo_journal.push_undo_from_redo(moved);
                            }
                            state.undo_journal.push_redo(op);
                        }
                    } else {
                        // The failed redo did not happen; keep it available for a retry.
                        state.undo_journal.push_redo(op);
                    }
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
        Message::RsyncBatchCompleted(job_id, item_count, dispatch_generation, result) => {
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
                            // and Skip for undoable jobs, so every item it sent is installed
                            // at exactly its requested destination. Per-item results and
                            // restored completions still need an authoritative installed path.
                            if let Some(first) = pending.current_index.checked_sub(item_count) {
                                if let Some(batch) =
                                    pending.items.get_mut(first..pending.current_index)
                                {
                                    for item in batch {
                                        item.installed_path = Some(item.destination_path.clone());
                                        item.undoable = true;
                                    }
                                }
                            }
                        }
                    }
                    return process_pending_operation(state);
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
                    return process_pending_operation(state);
                }
            }
        }
        Message::DriveTransferReceiptsCompleted(items, completion) => {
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
            return handle(state, *completion);
        }
        Message::PendingItemCompleted(job_id, index, dispatch_generation, result) => {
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
                    if let Some(pending) = &mut state.pending_operation {
                        pending.failure_titles.remove(&index);
                        pending.drive_move_retries.remove(&index);
                        if !item_result.applied {
                            pending.mark_skipped(index);
                        } else if let Some(item) = pending.items.get_mut(index) {
                            item.installed_path = item_result.installed_path.clone();
                            item.undoable = item_result.undoable;
                            if let Some(receipt) = item_result.exact_move {
                                pending.exact_moves.insert(index, receipt);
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
        }
        Message::ConflictCheckCompleted(job_id, task_index, result) => {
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
                    return file_ops::apply_conflict_resolution(
                        state,
                        ConflictResolution::Overwrite,
                    );
                }
                Err(error) => {
                    fail_pending_job(state, &job_id, failure_title, &error);
                }
            }
        }
        Message::SetDeleteUseTrash(use_trash) => {
            if let Some(DialogState::DeleteConfirmation {
                use_trash: current,
                can_use_trash,
                ..
            }) = &mut state.active_dialog
            {
                if *can_use_trash {
                    *current = use_trash;
                }
            }
        }
        Message::OpenItemContextMenu { pane: pi, index } => {
            if let Some(entry) = state.pane(pi).entry(index) {
                let target_name = entry.name.clone();
                let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                state.active_pane = pi;
                state.pane_mut(pi).select_single(index);
                state.active_dialog = None;
                state.context_menu = Some(ContextMenuState {
                    kind: ContextMenuKind::Item { pane: pi, index },
                    target_name,
                    position,
                });
            }
        }
        Message::OpenSidebarContextMenu { group, item } => {
            if let Some(sidebar_group) = state.sidebar_groups.get(group) {
                if let Some(sidebar_item) = sidebar_group.items.get(item) {
                    let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                    state.active_dialog = None;
                    state.context_menu = Some(ContextMenuState {
                        kind: ContextMenuKind::SidebarItem {
                            group,
                            item,
                            removable: !sidebar_group.is_system(),
                        },
                        target_name: sidebar_item.name.clone(),
                        position,
                    });
                }
            }
        }
        Message::OpenTabContextMenu { pane, tab } => {
            if state.pane_checked(pane).is_some() && tab < state.pane_tabs(pane).tabs().len() {
                let tab_count = state.pane_tabs(pane).tabs().len();
                let target_name = tab_context_target_name(state, pane, tab);
                let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                state.active_dialog = None;
                state.context_menu = Some(ContextMenuState {
                    kind: ContextMenuKind::Tab {
                        pane,
                        tab,
                        can_close: tab_count > 1,
                        can_move_left: tab > 0,
                        can_move_right: tab + 1 < tab_count,
                    },
                    target_name,
                    position,
                });
            }
        }
        Message::CloseContextMenu => {
            state.context_menu = None;
        }
        Message::ItemActionOpen => {
            state.context_menu = None;
            return update(state, Message::OpenSelected);
        }
        Message::ItemActionCopy => {
            state.context_menu = None;
            return update(state, Message::CopySelected);
        }
        Message::ItemActionCut => {
            state.context_menu = None;
            return update(state, Message::CutSelected);
        }
        Message::ItemActionRename => {
            let target_index = match &state.context_menu {
                Some(ContextMenuState {
                    kind: ContextMenuKind::Item { index, .. },
                    ..
                }) => Some(*index),
                _ => state.active_pane().selected_indices.iter().copied().next(),
            };
            state.context_menu = None;
            if let Some(index) = target_index {
                return update(state, Message::Rename(index));
            }
        }
        Message::ItemActionDelete => {
            state.context_menu = None;
            return update(state, Message::DeleteSelected);
        }
        Message::SidebarContextOpen => {
            let target = sidebar_context_target_path(state);
            state.context_menu = None;
            if let Some(path) = target {
                return update(
                    state,
                    Message::Pane(state.active_pane, PaneMessage::NavigateToPath(path)),
                );
            }
        }
        Message::SidebarContextOpenInNewWindow => {
            let target = sidebar_context_target_path(state);
            state.context_menu = None;
            if let Some(path) = target {
                return update(state, SidebarMessage::OpenInNewWindow(path).into());
            }
        }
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

fn sidebar_context_target_path(state: &AppState) -> Option<String> {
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

fn tab_context_target_name(state: &AppState, pane: usize, tab: usize) -> String {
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
mod tests {
    use super::*;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    fn object_ref(path: &str) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("local:test".to_string()),
                stable_id: StableId(path.to_string()),
            },
            parent_stable_id: None,
            display_path: path.to_string(),
        }
    }

    fn batch_item(path: &str, name: &str) -> BatchRenameEntry {
        BatchRenameEntry {
            target: object_ref(path),
            original_name: name.to_string(),
            original_path: PathBuf::from(path),
            mtime: None,
        }
    }

    fn dialog_with_items(items: Vec<BatchRenameEntry>) -> BatchRenameDialogState {
        let existing_paths = items
            .iter()
            .map(|item| item.original_path.clone())
            .collect::<Vec<_>>();
        BatchRenameDialogState {
            pane: 0,
            items,
            existing_paths,
            mode: BatchRenameMode::NumberSequence,
            pattern_input: String::new(),
            replacement_input: String::new(),
            start_input: "1".to_string(),
            number_first: false,
            separator_input: String::new(),
            padding_input: "2".to_string(),
            max_padding: crate::config::default_batch_rename_max_padding(),
            date_format_input: "%Y%m%d".to_string(),
            preview: Vec::new(),
            error_message: None,
        }
    }

    #[tokio::test]
    async fn delayed_backend_failure_keeps_notification_in_launch_locale() {
        use iced::futures::StreamExt;

        crate::i18n::initialize(Some("ja-JP"));
        let expected_title = tr("notification-create-folder-failed-title");
        // The backend error guidance supplies this localized backend failure text.
        let expected_body = tr("backend-error-not-found");
        let failure_body = expected_body.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = create_folder_completion_task(async move {
            started_tx.send(()).expect("test receiver remains alive");
            release_rx.await.expect("test releases delayed backend");
            Err(failure_body)
        });
        let mut messages = Box::pin(async move {
            let Some(mut stream) = iced_runtime::task::into_stream(task) else {
                return Vec::new();
            };
            let mut messages = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action {
                    messages.push(message);
                }
            }
            messages
        });

        tokio::select! {
            _ = &mut messages => panic!("injected backend operation completed before release"),
            started = started_rx => started.expect("backend operation reached delay"),
        }
        crate::i18n::initialize(Some("en-US"));
        release_tx
            .send(())
            .expect("backend operation is still waiting");
        let completion = messages
            .await
            .into_iter()
            .find(|message| matches!(message, Message::CreateFolderCompleted { .. }))
            .expect("create-folder completion");

        let mut state = AppState::default();
        let _ = handle(&mut state, completion);
        assert_eq!(state.notifications.len(), 1);
        let notification = &state.notifications[0];
        assert_eq!(notification.title, expected_title);
        assert_eq!(notification.message, expected_body);
        assert_eq!(notification.severity, NotificationSeverity::Error);
        assert!(matches!(
            notification.actions.as_slice(),
            [NotificationAction::Dismiss]
        ));
        crate::i18n::initialize(None);
    }

    #[tokio::test]
    async fn create_folder_completion_records_encoded_path_and_exact_drive_identity() {
        use iced::futures::StreamExt;
        use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

        let path = "/__iris_remote__/google-drive:fixture/Sales%2FEMEA";
        let key = ObjectKey {
            backend_id: BackendId("google-drive:fixture".into()),
            stable_id: StableId("created-id".into()),
        };
        let parent = Some(StableId("root".into()));
        let created = CreatedFolder::Drive(ObjectRef {
            key: key.clone(),
            parent_stable_id: parent.clone(),
            display_path: path.into(),
            context: None,
            local_path_is_lossy: false,
        });
        // The user may have navigated away while mkdir was running; journal the completed path.
        let mut state = AppState::default();
        let task = handle(
            &mut state,
            Message::CreateFolderCompleted {
                failure_title: String::new(),
                result: Ok(created),
            },
        );
        let mut stream = iced_runtime::task::into_stream(task).unwrap();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                let _ = handle(&mut state, message);
            }
        }
        let op = state.undo_journal.peek_undo().unwrap();
        assert_eq!(op.kind, UndoOpKind::CreateDriveFolder { key, parent });
        assert_eq!(op.items[0].destination_path, Path::new(path));
    }

    #[test]
    fn batch_rename_number_preview_preserves_extensions_and_builds_operations() {
        let mut dialog = dialog_with_items(vec![
            batch_item("/tmp/a.txt", "a.txt"),
            batch_item("/tmp/b.txt", "b.txt"),
        ]);
        dialog.replacement_input = "Photo ".to_string();
        dialog.start_input = "7".to_string();
        dialog.padding_input = "3".to_string();
        refresh_batch_rename_preview(&mut dialog);

        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, "Photo 007.txt");
        assert_eq!(dialog.preview[1].new_name, "Photo 008.txt");
        let operations = batch_rename_operations(&dialog);
        assert_eq!(operations.len(), 2);
        assert_eq!(
            operations[0].renamed_path,
            PathBuf::from("/tmp/Photo 007.txt")
        );
    }

    #[test]
    fn batch_rename_numbers_follow_item_order_and_use_literal_separator() {
        let mut dialog = dialog_with_items(vec![
            batch_item("/tmp/IMG_9321.jpg", "IMG_9321.jpg"),
            batch_item("/tmp/A.png", "A.png"),
        ]);
        refresh_batch_rename_preview(&mut dialog);
        assert_eq!(dialog.preview[0].new_name, "IMG_932101.jpg");

        dialog.number_first = true;
        dialog.separator_input = "-".into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, "01-IMG_9321.jpg");
        assert_eq!(dialog.preview[1].new_name, "02-A.png");

        dialog.replacement_input = "Trip".into();
        dialog.separator_input = " $1 ".into();
        refresh_batch_rename_preview(&mut dialog);
        assert_eq!(dialog.preview[0].new_name, "01 $1 Trip.jpg");
        dialog.number_first = false;
        refresh_batch_rename_preview(&mut dialog);
        assert_eq!(dialog.preview[1].new_name, "Trip $1 02.png");
    }

    #[test]
    fn batch_rename_padding_respects_limit_and_recovers() {
        let mut dialog = dialog_with_items(vec![batch_item("/tmp/a", "a")]);
        dialog.start_input = "-7".into();
        dialog.max_padding = 14;
        for width in ["15", "18446744073709551616"] {
            dialog.padding_input = width.into();
            refresh_batch_rename_preview(&mut dialog);
            assert!(!dialog.can_apply());
            assert!(dialog.error_message.as_ref().unwrap().contains("14"));
        }
        for (width, expected) in [("14", "a-00000000000007"), ("0", "a-7")] {
            dialog.padding_input = width.into();
            refresh_batch_rename_preview(&mut dialog);
            assert!(dialog.can_apply());
            assert_eq!(dialog.preview[0].new_name, expected);
        }
    }

    #[test]
    fn batch_rename_checks_sequence_bounds() {
        let mut dialog =
            dialog_with_items(vec![batch_item("/tmp/a", "a"), batch_item("/tmp/b", "b")]);
        dialog.start_input = i64::MAX.to_string();
        refresh_batch_rename_preview(&mut dialog);
        assert!(!dialog.can_apply());
        dialog.start_input = i64::MIN.to_string();
        refresh_batch_rename_preview(&mut dialog);
        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, "a-9223372036854775808");
    }

    #[test]
    fn batch_rename_blocks_unsafe_separator() {
        let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
        dialog.separator_input = "/".into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(dialog.preview[0].blocking);
        assert!(!dialog.can_apply());
    }

    #[test]
    fn batch_rename_regex_preview_uses_capture_replacements() {
        let mut dialog = dialog_with_items(vec![
            batch_item("/tmp/IMG_0001.jpg", "IMG_0001.jpg"),
            batch_item("/tmp/IMG_0002.jpg", "IMG_0002.jpg"),
        ]);
        dialog.mode = BatchRenameMode::Regex;
        dialog.pattern_input = r"IMG_(\d+)".to_string();
        dialog.replacement_input = "Photo_$1".to_string();
        refresh_batch_rename_preview(&mut dialog);

        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, "Photo_0001.jpg");
        assert_eq!(dialog.preview[1].new_name, "Photo_0002.jpg");
    }

    #[test]
    fn batch_rename_invalid_regex_is_reported_without_panicking() {
        let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
        dialog.mode = BatchRenameMode::Regex;
        dialog.pattern_input = r"([".to_string();

        refresh_batch_rename_preview(&mut dialog);

        assert!(!dialog.can_apply());
        let error = dialog.error_message.as_deref().unwrap();
        assert!(error.starts_with(&tr("batch-rename-error-regex")));
        assert_eq!(dialog.preview[0].new_name, "a.txt");
    }

    #[test]
    fn batch_rename_date_preview_recovers_from_invalid_edits() {
        let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
        dialog.mode = BatchRenameMode::Date;
        dialog.items[0].mtime = Some(SystemTime::UNIX_EPOCH);
        for pattern in ["%", "%Y%", "%#z"] {
            dialog.date_format_input = pattern.into();
            refresh_batch_rename_preview(&mut dialog);
            assert!(!dialog.can_apply());
            assert_eq!(
                dialog.error_message,
                Some(tr("batch-rename-error-invalid-date-format"))
            );
            assert_eq!(dialog.preview[0].new_name, "a.txt");
        }
        dialog.date_format_input = "-%%-%s".into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, "a-%-0.txt");
    }

    #[test]
    fn batch_rename_preview_blocks_existing_destination() {
        let mut dialog = dialog_with_items(vec![
            batch_item("/tmp/a.txt", "a.txt"),
            batch_item("/tmp/c.txt", "c.txt"),
        ]);
        dialog.existing_paths.push(PathBuf::from("/tmp/b.txt"));
        dialog.mode = BatchRenameMode::Replace;
        dialog.pattern_input = "a".to_string();
        dialog.replacement_input = "b".to_string();
        refresh_batch_rename_preview(&mut dialog);

        assert!(!dialog.can_apply());
        assert!(dialog.preview[0].blocking);
        assert_eq!(
            dialog.preview[0].status,
            Some(tr("batch-rename-status-conflict"))
        );
    }
}
