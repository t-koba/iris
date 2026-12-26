use super::file_ops::start_pending_file_operation_with_undo_action;

mod replay;

use crate::i18n::tr;
use crate::messages::Message;
use crate::runtime::{app_runtime, BackendErrorGuidance, CreatedFolder};
use crate::state::{AppState, PendingFileItem, PendingUndoAction};
use crate::undo::{CopyReceipt, UndoItem, UndoOpKind, UndoableOp};
use fluent_bundle::FluentArgs;
use iced::Task;
use iris_core_domain::types::object::ObjectRef;
pub(crate) use replay::{perform_redo, perform_undo};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(crate) fn record_undo_op(state: &mut AppState, kind: UndoOpKind, items: Vec<UndoItem>) {
    if items.is_empty() {
        return;
    }
    state.undo_journal.record(UndoableOp {
        kind,
        items,
        performed_at: std::time::SystemTime::now(),
    });
}

pub(crate) fn record_undo_op_task(kind: UndoOpKind, items: Vec<UndoItem>) -> Task<Message> {
    if items.is_empty() {
        return Task::none();
    }
    Task::perform(enrich_undo_items(kind.clone(), items), move |items| {
        Message::RecordUndoOp { kind, items }
    })
}

pub(super) fn created_folder_undo(created: CreatedFolder) -> (UndoOpKind, UndoItem) {
    let (kind, path) = match created {
        CreatedFolder::Path(path) => (UndoOpKind::CreateFolder, path),
        CreatedFolder::Drive(folder) => (
            UndoOpKind::CreateDriveFolder {
                key: folder.key,
                parent: folder.parent_stable_id,
            },
            PathBuf::from(folder.display_path),
        ),
    };
    (
        kind,
        UndoItem {
            source_path: path.clone(),
            destination_path: path,
            size: None,
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        },
    )
}

#[derive(Clone, Copy)]
enum UndoValidationTarget {
    Source,
    Destination,
}

async fn enrich_undo_items(kind: UndoOpKind, items: Vec<UndoItem>) -> Vec<UndoItem> {
    let mut enriched = Vec::with_capacity(items.len());
    for item in items {
        enriched.push(enrich_undo_item_async(kind.clone(), item).await);
    }
    enriched
}

async fn enrich_undo_item_async(kind: UndoOpKind, mut item: UndoItem) -> UndoItem {
    if item.exact_move.is_some() {
        return item;
    }
    let path = match &kind {
        UndoOpKind::DriveOverwrite
        | UndoOpKind::DriveMoveOverwrite
        | UndoOpKind::DriveMove
        | UndoOpKind::DriveTransferMove
        | UndoOpKind::CreateDriveFolder { .. } => return item,
        UndoOpKind::Copy | UndoOpKind::Move | UndoOpKind::Rename | UndoOpKind::CreateFolder => {
            &item.destination_path
        }
        UndoOpKind::TrashDelete => &item.source_path,
    };
    if kind == UndoOpKind::Copy {
        if let Ok(metadata) = tokio::fs::metadata(&item.source_path).await {
            item.source_size = Some(metadata.len());
            item.source_mtime = metadata.modified().ok();
        }
        return item;
    }
    if let Ok(metadata) = tokio::fs::metadata(path).await {
        item.size = Some(metadata.len());
        item.mtime = metadata.modified().ok();
    }
    item
}

pub(crate) fn is_remote_undo_path(path: &Path) -> bool {
    let runtime = app_runtime();
    let display_path = path.to_string_lossy();
    runtime.is_virtual_display_path(&display_path)
        || !runtime.backend_id_for_path(path).0.starts_with("local")
}

pub(crate) fn remote_copy_undo_unavailable(op: &UndoableOp) -> bool {
    matches!(op.kind, UndoOpKind::Copy)
        && op.items.iter().any(|item| {
            is_remote_undo_path(&item.destination_path) && item.copy_undo_guard.is_none()
        })
}

pub(crate) fn undo_requires_remote_confirmation(op: &UndoableOp) -> bool {
    matches!(op.kind, UndoOpKind::Copy)
        && op
            .items
            .iter()
            .any(|item| is_remote_undo_path(&item.destination_path))
}

fn validate_undo_op(op: &UndoableOp, target: UndoValidationTarget) -> Result<(), String> {
    for item in &op.items {
        if item.exact_move.is_some() && op.kind != UndoOpKind::Copy {
            continue;
        }
        if op.kind == UndoOpKind::DriveMove {
            return Err("Google Drive move has no exact receipt".into());
        }
        let path = match target {
            UndoValidationTarget::Source => &item.source_path,
            UndoValidationTarget::Destination => &item.destination_path,
        };
        if op.kind == UndoOpKind::Copy {
            if matches!(target, UndoValidationTarget::Destination) {
                match &item.copy_undo_guard {
                    Some(CopyReceipt::Remote(_)) if is_remote_undo_path(path) => continue,
                    Some(CopyReceipt::Local { link, .. })
                        if !is_remote_undo_path(path)
                            && CopyReceipt::local(path, *link) == item.copy_undo_guard =>
                    {
                        continue
                    }
                    _ => {
                        return Err(format!(
                            "{} changed since the operation or lacks a copy receipt",
                            path.display()
                        ))
                    }
                }
            }
            // Copy source and installed-destination snapshots are independent. A remote
            // source cannot be checked with local filesystem metadata during Redo; the backend
            // validates it.
            if matches!(target, UndoValidationTarget::Source) && is_remote_undo_path(path) {
                continue;
            }
        }
        let (size, mtime) =
            if op.kind == UndoOpKind::Copy && matches!(target, UndoValidationTarget::Source) {
                (item.source_size, item.source_mtime)
            } else {
                (item.size, item.mtime)
            };
        validate_undo_item_path(path, size, mtime)?;
    }
    Ok(())
}

fn validate_undo_item_path(
    path: &Path,
    expected_size: Option<u64>,
    expected_mtime: Option<std::time::SystemTime>,
) -> Result<(), String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        // Nothing was recorded about an entry the local filesystem cannot see
        // (a virtual backend path), so there is nothing to compare here; the
        // backend reports a missing object when the operation runs.
        Err(_) if expected_size.is_none() && expected_mtime.is_none() => return Ok(()),
        Err(error) => return Err(format!("{} is no longer valid: {error}", path.display())),
    };
    validate_undo_item_metadata(path, &metadata, expected_size, expected_mtime)
}

fn validate_undo_item_metadata(
    path: &Path,
    metadata: &std::fs::Metadata,
    expected_size: Option<u64>,
    expected_mtime: Option<std::time::SystemTime>,
) -> Result<(), String> {
    if let Some(expected_size) = expected_size {
        if metadata.len() != expected_size {
            return Err(format!("{} changed since the operation", path.display()));
        }
    }
    if let Some(expected_mtime) = expected_mtime {
        if metadata.modified().ok() != Some(expected_mtime) {
            return Err(format!("{} changed since the operation", path.display()));
        }
    }
    Ok(())
}

fn undo_transfer_items(op: &UndoableOp) -> Vec<PendingFileItem> {
    op.items
        .iter()
        .map(|item| PendingFileItem {
            source: pending_object_ref(&item.destination_path),
            destination_path: item.source_path.to_string_lossy().to_string(),
            installed_path: None,
            undoable: true,
        })
        .collect()
}

fn redo_transfer_items(op: &UndoableOp) -> Vec<PendingFileItem> {
    op.items
        .iter()
        .map(|item| PendingFileItem {
            source: pending_object_ref(&item.source_path),
            destination_path: item.destination_path.to_string_lossy().to_string(),
            installed_path: None,
            undoable: true,
        })
        .collect()
}

fn pending_object_ref(path: &Path) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: path.to_str().is_none(),
        key: iris_core_domain::types::object::ObjectKey {
            backend_id: app_runtime().backend_id_for_path(path),
            stable_id: iris_core_domain::types::object::StableId(format!(
                "pending:{}",
                path.to_string_lossy()
            )),
        },
        parent_stable_id: None,
        display_path: path.to_string_lossy().to_string(),
    }
}

fn undo_failure_task(op: UndoableOp, error: String) -> Task<Message> {
    Task::done(Message::UndoCompleted {
        op,
        redo_op: None,
        failure_title: tr("notification-undo-failed-title"),
        result: Err(error),
    })
}

fn redo_failure_task(op: UndoableOp, error: String) -> Task<Message> {
    Task::done(Message::RedoCompleted {
        op,
        undo_op: None,
        failure_title: tr("notification-redo-failed-title"),
        result: Err(error),
    })
}

async fn rename_path(
    from: PathBuf,
    to: PathBuf,
    guidance: &BackendErrorGuidance,
) -> Result<(), String> {
    let target = pending_object_ref(&from);
    let Some(new_name) = to.file_name().and_then(|name| name.to_str()) else {
        return Err(format!("{} has no file name", to.display()));
    };
    app_runtime()
        .rename_object(&target, new_name, guidance)
        .await
        .map(|_| ())
}

#[derive(Clone, Copy)]
enum RenameDirection {
    Undo,
    Redo,
}

// Rename batches are non-atomic: replay stops at the first failure and splits
// the items into what moved and what still needs to be retried.
async fn replay_rename(
    op: UndoableOp,
    direction: RenameDirection,
    guidance: &BackendErrorGuidance,
    failure_title: String,
) -> Message {
    let mut indices = (0..op.items.len()).collect::<Vec<_>>();
    if matches!(direction, RenameDirection::Undo) {
        indices.reverse();
    }
    let mut completed = vec![false; op.items.len()];
    let mut error = None;
    for index in indices {
        let item = &op.items[index];
        let (from, to) = match direction {
            RenameDirection::Undo => (&item.destination_path, &item.source_path),
            RenameDirection::Redo => (&item.source_path, &item.destination_path),
        };
        let result = if let Some(receipt) = &item.exact_move {
            let (from, to) = match direction {
                RenameDirection::Undo => (&receipt.after, &receipt.before),
                RenameDirection::Redo => (&receipt.before, &receipt.after),
            };
            app_runtime()
                .replay_exact_drive_move(from, to, guidance)
                .await
        } else {
            rename_path(from.clone(), to.clone(), guidance).await
        };
        if let Err(failure) = result {
            error = Some(failure);
            break;
        }
        completed[index] = true;
    }
    let mut moved = Vec::new();
    let mut remaining = Vec::new();
    for (index, item) in op.items.iter().cloned().enumerate() {
        if completed[index] {
            moved.push(item);
        } else {
            remaining.push(item);
        }
    }
    rename_completion(direction, op, moved, remaining, error, failure_title)
}

fn rename_completion(
    direction: RenameDirection,
    op: UndoableOp,
    moved: Vec<UndoItem>,
    remaining: Vec<UndoItem>,
    error: Option<String>,
    failure_title: String,
) -> Message {
    match error {
        None => {
            let completed = op.clone();
            match direction {
                RenameDirection::Undo => Message::UndoCompleted {
                    op,
                    redo_op: Some(completed),
                    failure_title,
                    result: Ok(()),
                },
                RenameDirection::Redo => Message::RedoCompleted {
                    op,
                    undo_op: Some(completed),
                    failure_title,
                    result: Ok(()),
                },
            }
        }
        Some(error) => {
            // The opposite slot holds only entries that moved (possibly none),
            // while `op` keeps the failed and unattempted entries for retry.
            let moved = Some(UndoableOp {
                items: moved,
                ..op.clone()
            });
            let retry = UndoableOp {
                items: remaining,
                ..op
            };
            match direction {
                RenameDirection::Undo => Message::UndoCompleted {
                    op: retry,
                    redo_op: moved,
                    failure_title,
                    result: Err(error),
                },
                RenameDirection::Redo => Message::RedoCompleted {
                    op: retry,
                    undo_op: moved,
                    failure_title,
                    result: Err(error),
                },
            }
        }
    }
}

async fn create_folder_path(path: PathBuf, guidance: &BackendErrorGuidance) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err(format!("{} has no parent", path.display()));
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(format!("{} has no file name", path.display()));
    };
    app_runtime()
        .create_folder(&parent.to_string_lossy(), name, guidance)
        .await
        .map(|_| ())
}

async fn delete_paths(
    paths: Vec<PathBuf>,
    prefer_trash: bool,
    guidance: &BackendErrorGuidance,
) -> Result<(), String> {
    let mut refs = Vec::with_capacity(paths.len());
    for path in paths {
        refs.push(pending_object_ref(&path));
    }
    app_runtime()
        .delete_objects(&refs, prefer_trash, guidance)
        .await
}

async fn delete_empty_directories(
    paths: Vec<PathBuf>,
    guidance: &BackendErrorGuidance,
) -> Result<(), String> {
    for path in paths {
        let path_str = path.to_string_lossy().to_string();
        if app_runtime().is_virtual_display_path(&path_str) {
            if !app_runtime()
                .read_directory_entries(&path_str, true, Some(1), guidance)
                .await?
                .is_empty()
            {
                return Err(format!("{} is not empty", path.display()));
            }
            delete_paths(vec![path], false, guidance).await?;
        } else {
            let mut entries = tokio::fs::read_dir(&path)
                .await
                .map_err(|error| error.to_string())?;
            if entries
                .next_entry()
                .await
                .map_err(|error| error.to_string())?
                .is_some()
            {
                return Err(format!("{} is not empty", path.display()));
            }
            tokio::fs::remove_dir(&path)
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn trash_receipts_for_undo(
    items: &[UndoItem],
) -> Vec<iris_platform_integration::trash::TrashReceipt> {
    items
        .iter()
        .map(|item| iris_platform_integration::trash::TrashReceipt {
            original_path: item.source_path.clone(),
            trashed_path: item.trashed_path.clone(),
            trash_id: item.trash_id.clone(),
            normalized_path: item.normalized_path.clone(),
            deletion_instance: item.deletion_instance.clone(),
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct TrashPathsOutcome {
    pub(crate) items: Vec<UndoItem>,
    pub(crate) failures: Vec<iris_platform_integration::trash::TrashFailure>,
}

impl TrashPathsOutcome {
    pub(crate) fn failure_message(&self) -> Option<String> {
        let first = self.failures.first()?;
        let succeeded = self.items.len();
        let prefix = if succeeded == 0 {
            String::new()
        } else {
            format!(
                "{succeeded} item{} succeeded; ",
                if succeeded == 1 { "" } else { "s" }
            )
        };
        let additional = self.failures.len() - 1;
        Some(if additional == 0 {
            format!("{prefix}{}", first.message)
        } else {
            format!(
                "{prefix}{} (and {additional} more item{} failed)",
                first.message,
                if additional == 1 { "" } else { "s" }
            )
        })
    }
}

pub(crate) async fn restore_trash_receipts(
    receipts: Vec<iris_platform_integration::trash::TrashReceipt>,
) -> Result<(), String> {
    let restored = tokio::task::spawn_blocking(move || {
        iris_platform_integration::trash::restore_files_with_receipts(&receipts)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    if let Some(failure) = restored.failures.first() {
        return Err(failure.message.clone());
    }
    Ok(())
}

pub(crate) async fn restore_trash_undo_items(
    items: Vec<UndoItem>,
) -> Result<TrashPathsOutcome, String> {
    let receipts = trash_receipts_for_undo(&items);
    let restored = tokio::task::spawn_blocking(move || {
        iris_platform_integration::trash::restore_files_with_receipts(&receipts)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    let restored_paths = restored.restored_paths.into_iter().collect::<HashSet<_>>();
    Ok(TrashPathsOutcome {
        items: items
            .into_iter()
            .filter(|item| restored_paths.contains(&item.source_path))
            .collect(),
        failures: restored.failures,
    })
}

type TrashExpectedSnapshot = Option<(Option<u64>, Option<std::time::SystemTime>)>;

async fn preflight_trash_paths(
    paths: Vec<(PathBuf, TrashExpectedSnapshot)>,
) -> (
    Vec<PathBuf>,
    HashMap<PathBuf, std::fs::Metadata>,
    Vec<iris_platform_integration::trash::TrashFailure>,
) {
    let mut valid_paths = Vec::with_capacity(paths.len());
    let mut metadata = HashMap::with_capacity(paths.len());
    let mut failures = Vec::new();
    for (path, expected) in paths {
        match tokio::fs::metadata(&path).await {
            Ok(file_metadata) => {
                if let Some((size, mtime)) = expected {
                    if let Err(message) =
                        validate_undo_item_metadata(&path, &file_metadata, size, mtime)
                    {
                        failures
                            .push(iris_platform_integration::trash::TrashFailure { path, message });
                        continue;
                    }
                }
                metadata.insert(path.clone(), file_metadata);
                valid_paths.push(path);
            }
            Err(error) => failures.push(iris_platform_integration::trash::TrashFailure {
                message: format!("{} is no longer valid: {error}", path.display()),
                path,
            }),
        }
    }
    (valid_paths, metadata, failures)
}

async fn trash_paths_for_undo_with_expected(
    paths: Vec<(PathBuf, TrashExpectedSnapshot)>,
) -> Result<TrashPathsOutcome, String> {
    let (paths, metadata, mut failures) = preflight_trash_paths(paths).await;
    let batch = if paths.is_empty() {
        iris_platform_integration::trash::TrashBatchResult::default()
    } else {
        tokio::task::spawn_blocking(move || {
            iris_platform_integration::trash::trash_files_with_receipts(&paths)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?
    };
    let mut items = Vec::with_capacity(batch.receipts.len());
    for receipt in batch.receipts {
        let Some(file_metadata) = metadata.get(&receipt.original_path) else {
            failures.push(iris_platform_integration::trash::TrashFailure {
                message: format!(
                    "{} has no pre-delete metadata for undo",
                    receipt.original_path.display()
                ),
                path: receipt.original_path,
            });
            continue;
        };
        items.push(UndoItem {
            destination_path: receipt.original_path.clone(),
            source_path: receipt.original_path,
            size: Some(file_metadata.len()),
            mtime: file_metadata.modified().ok(),
            source_size: None,
            source_mtime: None,
            trashed_path: receipt.trashed_path,
            trash_id: receipt.trash_id,
            normalized_path: receipt.normalized_path,
            deletion_instance: receipt.deletion_instance,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        });
    }
    failures.extend(batch.failures);
    Ok(TrashPathsOutcome { items, failures })
}

pub(crate) async fn trash_paths_for_undo(paths: Vec<PathBuf>) -> Result<TrashPathsOutcome, String> {
    trash_paths_for_undo_with_expected(paths.into_iter().map(|path| (path, None)).collect()).await
}

pub(crate) async fn trash_items_for_redo(
    items: Vec<UndoItem>,
) -> Result<TrashPathsOutcome, String> {
    trash_paths_for_undo_with_expected(
        items
            .into_iter()
            .map(|item| (item.source_path, Some((item.size, item.mtime))))
            .collect(),
    )
    .await
}

pub(crate) fn undo_success_message(op: &UndoableOp) -> String {
    undo_redo_success_message("notification-undo-completed-body", op)
}

pub(crate) fn redo_success_message(op: &UndoableOp) -> String {
    undo_redo_success_message("notification-redo-completed-body", op)
}

fn undo_redo_success_message(key: &str, op: &UndoableOp) -> String {
    let mut args = FluentArgs::new();
    args.set("count", op.items.len() as i64);
    args.set("operation", tr(undo_operation_key(&op.kind)));
    crate::i18n::tr_args(key, Some(&args))
}

fn undo_operation_key(kind: &UndoOpKind) -> &'static str {
    match kind {
        UndoOpKind::Copy | UndoOpKind::DriveOverwrite => "undo-operation-copy",
        UndoOpKind::DriveMove
        | UndoOpKind::DriveTransferMove
        | UndoOpKind::DriveMoveOverwrite
        | UndoOpKind::Move => "undo-operation-move",
        UndoOpKind::Rename => "undo-operation-rename",
        UndoOpKind::CreateFolder | UndoOpKind::CreateDriveFolder { .. } => {
            "undo-operation-create-folder"
        }
        UndoOpKind::TrashDelete => "undo-operation-trash-delete",
    }
}

#[cfg(test)]
mod tests;
