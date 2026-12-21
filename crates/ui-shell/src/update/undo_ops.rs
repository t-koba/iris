use super::file_ops::start_pending_file_operation_with_undo_action;
use crate::i18n::tr;
use crate::messages::Message;
use crate::runtime::{app_runtime, BackendErrorGuidance, CreatedFolder};
use crate::state::{AppState, PendingFileItem, PendingUndoAction};
use crate::undo::{UndoItem, UndoOpKind, UndoableOp};
use fluent_bundle::FluentArgs;
use iced::Task;
use iris_core_domain::types::object::ObjectRef;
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
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
        },
    )
}

fn replay_drive_folder(op: UndoableOp, undo: bool) -> Task<Message> {
    let (UndoOpKind::CreateDriveFolder { key, parent }, [item]) = (&op.kind, op.items.as_slice())
    else {
        let error = "Missing created Drive folder".into();
        return if undo {
            undo_failure_task(op, error)
        } else {
            redo_failure_task(op, error)
        };
    };
    let folder = ObjectRef {
        key: key.clone(),
        parent_stable_id: parent.clone(),
        display_path: item.destination_path.to_string_lossy().into_owned(),
        context: None,
        local_path_is_lossy: false,
    };
    let guidance = app_runtime().backend_error_guidance();
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    Task::perform(
        async move {
            if undo {
                let result = app_runtime()
                    .undo_created_drive_folder(&folder, &guidance)
                    .await;
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                let result = app_runtime()
                    .recreate_drive_folder(&folder, &guidance)
                    .await;
                match result {
                    Ok(created) => {
                        let (kind, item) = created_folder_undo(created);
                        let next = UndoableOp {
                            kind,
                            items: vec![item],
                            ..op.clone()
                        };
                        Message::RedoCompleted {
                            op,
                            undo_op: Some(next),
                            failure_title,
                            result: Ok(()),
                        }
                    }
                    Err(error) => Message::RedoCompleted {
                        op,
                        undo_op: None,
                        failure_title,
                        result: Err(error),
                    },
                }
            }
        },
        |message| message,
    )
}

fn replay_drive_transfer_move(op: UndoableOp, undo: bool) -> Task<Message> {
    let receipt = match op.items.as_slice() {
        [item] => item.drive_transfer_move.clone(),
        _ => None,
    };
    let Some(receipt) = receipt else {
        let error = "Missing exact Google Drive transfer Move receipt".into();
        return if undo {
            undo_failure_task(op, error)
        } else {
            redo_failure_task(op, error)
        };
    };
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    let guidance = app_runtime().backend_error_guidance();
    Task::perform(
        async move {
            let result = app_runtime()
                .replay_drive_transfer_move(&receipt, undo, &guidance)
                .await;
            if undo {
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                Message::RedoCompleted {
                    undo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            }
        },
        |message| message,
    )
}

pub(crate) fn perform_undo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, true)
        }
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, true),
        UndoOpKind::Move => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let items = undo_transfer_items(&op);
            if items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            start_pending_file_operation_with_undo_action(
                state,
                items,
                true,
                Some(PendingUndoAction::PushRedo(op)),
            )
        }
        UndoOpKind::Copy => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let op_for_task = op.clone();
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move {
                    delete_paths(
                        op_for_task
                            .items
                            .iter()
                            .map(|item| item.destination_path.clone())
                            .collect(),
                        true,
                        &guidance,
                    )
                    .await
                },
                move |result| Message::UndoCompleted {
                    op: op.clone(),
                    redo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::DriveMove | UndoOpKind::Rename => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            if op.items.is_empty() {
                return undo_failure_task(op, "nothing to undo".to_string());
            }
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, RenameDirection::Undo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, true),
        UndoOpKind::CreateFolder => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Destination) {
                return undo_failure_task(op, error);
            }
            let paths = op
                .items
                .iter()
                .map(|item| item.destination_path.clone())
                .collect();
            let failure_title = tr("notification-undo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { delete_empty_directories(paths, &guidance).await },
                move |result| Message::UndoCompleted {
                    op: op.clone(),
                    redo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::TrashDelete => {
            if let Some(existing) = op.items.iter().find(|item| item.source_path.exists()) {
                let error = format!("{} already exists", existing.source_path.display());
                return undo_failure_task(op, error);
            }
            let receipts = trash_receipts_for_undo(&op.items);
            let failure_title = tr("notification-undo-failed-title");
            Task::perform(
                async move { restore_trash_receipts(receipts).await },
                move |result| Message::UndoCompleted {
                    op: op.clone(),
                    redo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
    }
}

pub(crate) fn perform_redo(state: &mut AppState, op: UndoableOp) -> Task<Message> {
    match op.kind {
        UndoOpKind::DriveTransferMove => replay_drive_transfer_move(op, false),
        UndoOpKind::DriveOverwrite | UndoOpKind::DriveMoveOverwrite => {
            replay_drive_overwrite(op, false)
        }
        UndoOpKind::Copy | UndoOpKind::Move => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            let items = redo_transfer_items(&op);
            if items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let is_move = matches!(op.kind, UndoOpKind::Move);
            start_pending_file_operation_with_undo_action(
                state,
                items,
                is_move,
                Some(PendingUndoAction::RecordOp(op)),
            )
        }
        UndoOpKind::DriveMove | UndoOpKind::Rename => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            if op.items.is_empty() {
                return redo_failure_task(op, "nothing to redo".to_string());
            }
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { replay_rename(op, RenameDirection::Redo, &guidance, failure_title).await },
                |message| message,
            )
        }
        UndoOpKind::CreateDriveFolder { .. } => replay_drive_folder(op, false),
        UndoOpKind::CreateFolder => {
            let Some(item) = op.items.first().cloned() else {
                return redo_failure_task(op, "nothing to redo".to_string());
            };
            if item.destination_path.exists() {
                return redo_failure_task(
                    op,
                    format!("{} already exists", item.destination_path.display()),
                );
            }
            let failure_title = tr("notification-redo-failed-title");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move { create_folder_path(item.destination_path, &guidance).await },
                move |result| Message::RedoCompleted {
                    op: op.clone(),
                    undo_op: Some(op),
                    failure_title,
                    result,
                },
            )
        }
        UndoOpKind::TrashDelete => {
            if let Err(error) = validate_undo_op(&op, UndoValidationTarget::Source) {
                return redo_failure_task(op, error);
            }
            let paths = op
                .items
                .iter()
                .map(|item| item.source_path.clone())
                .collect();
            let failure_title = tr("notification-redo-failed-title");
            Task::perform(trash_paths_for_undo(paths), move |result| {
                trash_redo_completed(op, result, failure_title)
            })
        }
    }
}

fn replay_drive_overwrite(op: UndoableOp, undo: bool) -> Task<Message> {
    let failure_title = tr(if undo {
        "notification-undo-failed-title"
    } else {
        "notification-redo-failed-title"
    });
    Task::perform(
        async move {
            let result = match op.items.as_slice() {
                [item] => app_runtime().replay_drive_overwrite(item, undo).await,
                _ => Err("Expected one exact Drive overwrite target".into()),
            };
            if undo {
                Message::UndoCompleted {
                    redo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            } else {
                Message::RedoCompleted {
                    undo_op: result.is_ok().then(|| op.clone()),
                    op,
                    failure_title,
                    result,
                }
            }
        },
        |message| message,
    )
}

fn trash_redo_completed(
    op: UndoableOp,
    result: Result<Vec<UndoItem>, String>,
    failure_title: String,
) -> Message {
    match result {
        Ok(items) => Message::RedoCompleted {
            undo_op: Some(UndoableOp {
                items,
                ..op.clone()
            }),
            op,
            failure_title,
            result: Ok(()),
        },
        Err(error) => Message::RedoCompleted {
            op,
            undo_op: None,
            failure_title,
            result: Err(error),
        },
    }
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
    let path = match kind {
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
    if let Ok(metadata) = tokio::fs::metadata(path).await {
        item.size = Some(metadata.len());
        item.mtime = metadata.modified().ok();
    }
    item
}

pub(crate) fn undo_requires_remote_confirmation(op: &UndoableOp) -> bool {
    matches!(op.kind, UndoOpKind::Copy)
        && op.items.iter().any(|item| {
            let destination = item.destination_path.to_string_lossy();
            app_runtime().is_virtual_display_path(&destination)
                || !app_runtime()
                    .backend_id_for_path(&item.destination_path)
                    .0
                    .starts_with("local")
        })
}

fn validate_undo_op(op: &UndoableOp, target: UndoValidationTarget) -> Result<(), String> {
    for item in &op.items {
        if item.exact_move.is_some() {
            continue;
        }
        if op.kind == UndoOpKind::DriveMove {
            return Err("Google Drive move has no exact receipt".into());
        }
        let path = match target {
            UndoValidationTarget::Source => &item.source_path,
            UndoValidationTarget::Destination => &item.destination_path,
        };
        validate_undo_item_path(path, item)?;
    }
    Ok(())
}

fn validate_undo_item_path(path: &Path, item: &UndoItem) -> Result<(), String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        // Nothing was recorded about an entry the local filesystem cannot see
        // (a virtual backend path), so there is nothing to compare here; the
        // backend reports a missing object when the operation runs.
        Err(_) if item.size.is_none() && item.mtime.is_none() => return Ok(()),
        Err(error) => return Err(format!("{} is no longer valid: {error}", path.display())),
    };
    if let Some(expected_size) = item.size {
        if metadata.len() != expected_size {
            return Err(format!("{} changed since the operation", path.display()));
        }
    }
    if let Some(expected_mtime) = item.mtime {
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

pub(crate) async fn restore_trash_receipts(
    receipts: Vec<iris_platform_integration::trash::TrashReceipt>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        iris_platform_integration::trash::restore_files_with_receipts(&receipts)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

pub(crate) async fn trash_paths_for_undo(paths: Vec<PathBuf>) -> Result<Vec<UndoItem>, String> {
    let mut metadata = Vec::with_capacity(paths.len());
    for path in &paths {
        metadata.push(
            tokio::fs::metadata(path)
                .await
                .map_err(|error| format!("{} is no longer valid: {error}", path.display()))?,
        );
    }
    let receipts = tokio::task::spawn_blocking(move || {
        iris_platform_integration::trash::trash_files_with_receipts(&paths)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let items = receipts
        .into_iter()
        .zip(metadata)
        .map(|(receipt, metadata)| UndoItem {
            destination_path: receipt.original_path.clone(),
            source_path: receipt.original_path,
            size: Some(metadata.len()),
            mtime: metadata.modified().ok(),
            trashed_path: receipt.trashed_path,
            trash_id: receipt.trash_id,
            normalized_path: receipt.normalized_path,
            deletion_instance: receipt.deletion_instance,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
        })
        .collect();
    Ok(items)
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
mod tests {
    use super::*;
    use crate::state::NotificationSeverity;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn drive_move_overwrite_uses_move_undo_label() {
        assert_eq!(
            undo_operation_key(&UndoOpKind::DriveMoveOverwrite),
            "undo-operation-move"
        );
        assert_eq!(
            undo_operation_key(&UndoOpKind::DriveOverwrite),
            "undo-operation-copy"
        );
    }

    fn rename_item(original: &Path, renamed: &Path) -> UndoItem {
        let metadata = fs::metadata(renamed).unwrap();
        UndoItem {
            source_path: original.to_path_buf(),
            destination_path: renamed.to_path_buf(),
            size: Some(metadata.len()),
            mtime: metadata.modified().ok(),
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
        }
    }

    // Receipt injection keeps this regression deterministic and avoids mutating OS/user Trash.
    #[test]
    fn trash_redo_passes_fresh_receipts_to_next_undo() {
        let old_items: Vec<_> = ["first.txt", "second.txt"]
            .into_iter()
            .map(|name| UndoItem {
                source_path: PathBuf::from(name),
                destination_path: PathBuf::from(name),
                size: Some(7),
                mtime: Some(std::time::SystemTime::UNIX_EPOCH),
                trashed_path: Some(PathBuf::from("trash").join(name)),
                trash_id: Some(name.into()),
                normalized_path: Some(PathBuf::from("backend").join(name)),
                deletion_instance: Some(format!("instance-{name}")),
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            })
            .collect();
        let op = UndoableOp {
            kind: UndoOpKind::TrashDelete,
            items: old_items.clone(),
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut journal = crate::undo::UndoJournal::default();
        journal.record(op.clone());
        // Model the first undo, then a redo whose old IDs are now occupied by other items.
        let undone_op = journal.pop_undo().unwrap();
        journal.push_redo(undone_op);
        let fresh_items: Vec<_> = old_items
            .iter()
            .cloned()
            .map(|mut item| {
                let name = format!("{}.2", item.source_path.display());
                item.trashed_path = Some(PathBuf::from("trash").join(&name));
                item.normalized_path = Some(PathBuf::from("backend-after-redo").join(&name));
                let instance = format!("instance-{name}");
                item.trash_id = Some(name.into());
                item.deletion_instance = Some(instance);
                item
            })
            .collect();
        let message = trash_redo_completed(
            journal.pop_redo().unwrap(),
            Ok(fresh_items.clone()),
            tr("notification-redo-failed-title"),
        );
        let Message::RedoCompleted {
            op: completed_op,
            undo_op,
            result,
            ..
        } = message
        else {
            panic!("expected redo completion");
        };
        assert_eq!(completed_op, op);
        assert_eq!(result, Ok(()));
        // This is the operation the RedoCompleted handler pushes, not the original operation.
        journal.push_undo_from_redo(undo_op.unwrap());
        let next_undo = journal.pop_undo().unwrap();
        assert_eq!(next_undo.items, fresh_items);
        assert_ne!(next_undo.items, old_items);
        for (receipt, item) in trash_receipts_for_undo(&next_undo.items)
            .iter()
            .zip(&fresh_items)
        {
            assert_eq!(receipt.original_path, item.source_path);
            assert_eq!(receipt.normalized_path, item.normalized_path);
            assert_ne!(
                receipt.normalized_path.as_ref(),
                Some(&receipt.original_path)
            );
            assert_eq!(receipt.trash_id, item.trash_id);
            assert_eq!(receipt.trashed_path, item.trashed_path);
            assert_eq!(receipt.deletion_instance, item.deletion_instance);
        }
        assert_eq!(next_undo.kind, op.kind);
        assert_eq!(next_undo.performed_at, op.performed_at);

        let Message::RedoCompleted {
            op: failed_op,
            undo_op,
            result,
            ..
        } = trash_redo_completed(
            next_undo.clone(),
            Err("delete failed".into()),
            tr("notification-redo-failed-title"),
        )
        else {
            panic!("expected redo completion");
        };
        assert_eq!(failed_op, next_undo);
        assert!(undo_op.is_none());
        assert_eq!(result, Err("delete failed".into()));
    }

    #[tokio::test]
    async fn undo_metadata_enrichment_and_validation_rejects_changes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("target.txt");
        fs::write(&path, "before").unwrap();

        let mut state = AppState::default();
        let items = enrich_undo_items(
            UndoOpKind::Copy,
            vec![UndoItem {
                source_path: dir.path().join("source.txt"),
                destination_path: path.clone(),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
        )
        .await;
        record_undo_op(&mut state, UndoOpKind::Copy, items);

        let op = state.undo_journal.pop_undo().unwrap();
        assert_eq!(op.items[0].size, Some(6));
        assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());

        fs::write(&path, "after-change").unwrap();

        assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_err());
    }

    #[tokio::test]
    async fn undo_validation_accepts_a_path_without_local_metadata() {
        // A copy to a virtual backend records no size or mtime (the path is not
        // on the local filesystem), so validation must not demand local metadata.
        let dir = TempDir::new().unwrap();
        let op = UndoableOp {
            kind: UndoOpKind::Copy,
            items: vec![UndoItem {
                source_path: dir.path().join("source.txt"),
                destination_path: dir.path().join("remote-only.txt"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::now(),
        };

        assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
    }

    #[tokio::test]
    async fn rename_path_round_trips_local_file() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let original = dir.path().join("old.txt");
        let renamed = dir.path().join("new.txt");
        fs::write(&original, "content").unwrap();

        rename_path(original.clone(), renamed.clone(), &guidance)
            .await
            .unwrap();
        assert!(!original.exists());
        assert_eq!(fs::read_to_string(&renamed).unwrap(), "content");

        rename_path(renamed.clone(), original.clone(), &guidance)
            .await
            .unwrap();
        assert!(original.exists());
        assert!(!renamed.exists());
    }

    #[tokio::test]
    async fn batch_rename_undo_redo_replays_every_item() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let first_renamed = dir.path().join("one.txt");
        let second_renamed = dir.path().join("two.txt");
        fs::write(&first, "first bytes").unwrap();
        fs::write(&second, "second bytes").unwrap();
        rename_path(first.clone(), first_renamed.clone(), &guidance)
            .await
            .unwrap();
        rename_path(second.clone(), second_renamed.clone(), &guidance)
            .await
            .unwrap();

        let op = UndoableOp {
            kind: UndoOpKind::Rename,
            items: vec![
                rename_item(&first, &first_renamed),
                rename_item(&second, &second_renamed),
            ],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
        let mut state = AppState::default();
        state.undo_journal.record(op.clone());

        let undo = state.undo_journal.pop_undo().unwrap();
        let message = replay_rename(
            undo,
            RenameDirection::Undo,
            &guidance,
            tr("notification-undo-failed-title"),
        )
        .await;
        let _ = super::super::file_actions::handle(&mut state, message);

        assert_eq!(fs::read_to_string(&first).unwrap(), "first bytes");
        assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
        assert!(!first_renamed.exists());
        assert!(!second_renamed.exists());
        assert!(!state.undo_journal.can_undo());
        let redo = state.undo_journal.pop_redo().unwrap();
        assert_eq!(redo.items, op.items);
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].severity, NotificationSeverity::Info);

        assert!(validate_undo_op(&redo, UndoValidationTarget::Source).is_ok());
        let message = replay_rename(
            redo,
            RenameDirection::Redo,
            &guidance,
            tr("notification-redo-failed-title"),
        )
        .await;
        let _ = super::super::file_actions::handle(&mut state, message);

        assert!(!first.exists());
        assert!(!second.exists());
        assert_eq!(fs::read_to_string(&first_renamed).unwrap(), "first bytes");
        assert_eq!(fs::read_to_string(&second_renamed).unwrap(), "second bytes");
        assert!(!state.undo_journal.can_redo());
        assert_eq!(state.undo_journal.pop_undo().unwrap().items, op.items);
        assert_eq!(state.notifications.len(), 2);
        assert!(state
            .notifications
            .iter()
            .all(|note| note.severity == NotificationSeverity::Info));
    }

    #[tokio::test]
    async fn batch_rename_undo_partial_keeps_failed_item_for_retry() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let first_renamed = dir.path().join("one.txt");
        let second_renamed = dir.path().join("two.txt");
        fs::write(&first, "first bytes").unwrap();
        fs::write(&second, "second bytes").unwrap();
        rename_path(first.clone(), first_renamed.clone(), &guidance)
            .await
            .unwrap();
        rename_path(second.clone(), second_renamed.clone(), &guidance)
            .await
            .unwrap();
        fs::write(&first, "sentinel bytes").unwrap();

        let op = UndoableOp {
            kind: UndoOpKind::Rename,
            items: vec![
                rename_item(&first, &first_renamed),
                rename_item(&second, &second_renamed),
            ],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
        let mut state = AppState::default();
        state.undo_journal.record(op.clone());

        let undo = state.undo_journal.pop_undo().unwrap();
        let message = replay_rename(
            undo,
            RenameDirection::Undo,
            &guidance,
            tr("notification-undo-failed-title"),
        )
        .await;
        let _ = super::super::file_actions::handle(&mut state, message);

        // The second replay step (the first item) hit the sentinel and stopped.
        assert_eq!(fs::read_to_string(&first).unwrap(), "sentinel bytes");
        assert!(first_renamed.exists());
        assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
        assert!(!second_renamed.exists());
        assert_eq!(
            state.undo_journal.pop_undo().unwrap().items,
            vec![op.items[0].clone()]
        );
        assert_eq!(
            state.undo_journal.pop_redo().unwrap().items,
            vec![op.items[1].clone()]
        );
        assert!(state.notifications.iter().all(|note| {
            note.severity == NotificationSeverity::Warning
                || note.severity == NotificationSeverity::Error
        }));
    }

    #[tokio::test]
    async fn batch_rename_redo_partial_keeps_failed_item_for_retry() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let first_renamed = dir.path().join("one.txt");
        let second_renamed = dir.path().join("two.txt");
        fs::write(&first_renamed, "first bytes").unwrap();
        fs::write(&second_renamed, "second bytes").unwrap();

        let op = UndoableOp {
            kind: UndoOpKind::Rename,
            items: vec![
                rename_item(&first, &first_renamed),
                rename_item(&second, &second_renamed),
            ],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        for (renamed, original) in [
            (first_renamed.clone(), first.clone()),
            (second_renamed.clone(), second.clone()),
        ] {
            rename_path(renamed, original, &guidance).await.unwrap();
        }
        fs::write(&second_renamed, "sentinel bytes").unwrap();
        assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_ok());

        let mut state = AppState::default();
        state.undo_journal.push_redo(op.clone());
        let redo = state.undo_journal.pop_redo().unwrap();
        let message = replay_rename(
            redo,
            RenameDirection::Redo,
            &guidance,
            tr("notification-redo-failed-title"),
        )
        .await;
        let _ = super::super::file_actions::handle(&mut state, message);

        assert!(!first.exists());
        assert_eq!(fs::read_to_string(&first_renamed).unwrap(), "first bytes");
        assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
        assert_eq!(
            fs::read_to_string(&second_renamed).unwrap(),
            "sentinel bytes"
        );
        assert_eq!(
            state.undo_journal.pop_undo().unwrap().items,
            vec![op.items[0].clone()]
        );
        assert_eq!(
            state.undo_journal.pop_redo().unwrap().items,
            vec![op.items[1].clone()]
        );
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(
            state.notifications[0].severity,
            NotificationSeverity::Warning
        );
    }

    #[tokio::test]
    async fn batch_rename_all_failed_keeps_retry_on_original_stack() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let first_renamed = dir.path().join("one.txt");
        let second_renamed = dir.path().join("two.txt");
        for path in [&first, &second, &first_renamed, &second_renamed] {
            fs::write(path, "sentinel bytes").unwrap();
        }
        let op = UndoableOp {
            kind: UndoOpKind::Rename,
            items: vec![
                rename_item(&first, &first_renamed),
                rename_item(&second, &second_renamed),
            ],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        // Every destination is occupied, so the first replay step fails and
        // neither direction has any moved items to hand to the opposite stack.
        for direction in [RenameDirection::Undo, RenameDirection::Redo] {
            let mut state = AppState::default();
            match direction {
                RenameDirection::Undo => state.undo_journal.record(op.clone()),
                RenameDirection::Redo => state.undo_journal.push_redo(op.clone()),
            }
            let message = match direction {
                RenameDirection::Undo => {
                    replay_rename(
                        state.undo_journal.pop_undo().unwrap(),
                        direction,
                        &guidance,
                        tr("notification-undo-failed-title"),
                    )
                    .await
                }
                RenameDirection::Redo => {
                    replay_rename(
                        state.undo_journal.pop_redo().unwrap(),
                        direction,
                        &guidance,
                        tr("notification-redo-failed-title"),
                    )
                    .await
                }
            };
            let _ = super::super::file_actions::handle(&mut state, message);

            match direction {
                RenameDirection::Undo => {
                    assert_eq!(state.undo_journal.pop_undo().unwrap(), op);
                    assert!(!state.undo_journal.can_redo());
                }
                RenameDirection::Redo => {
                    assert_eq!(state.undo_journal.pop_redo().unwrap(), op);
                    assert!(!state.undo_journal.can_undo());
                }
            }
            assert_eq!(state.notifications.len(), 1);
            assert_eq!(
                state.notifications[0].severity,
                NotificationSeverity::Warning
            );
        }
        for path in [&first, &second, &first_renamed, &second_renamed] {
            assert_eq!(fs::read_to_string(path).unwrap(), "sentinel bytes");
        }
    }

    #[tokio::test]
    async fn batch_rename_three_item_middle_failure_splits_in_original_order() {
        let guidance = app_runtime().backend_error_guidance();
        for direction in [RenameDirection::Undo, RenameDirection::Redo] {
            let dir = TempDir::new().unwrap();
            let originals: Vec<_> = ["first.txt", "second.txt", "third.txt"]
                .iter()
                .map(|name| dir.path().join(name))
                .collect();
            let renamed: Vec<_> = ["one.txt", "two.txt", "three.txt"]
                .iter()
                .map(|name| dir.path().join(name))
                .collect();
            for (path, content) in
                renamed
                    .iter()
                    .zip(["first bytes", "second bytes", "third bytes"])
            {
                fs::write(path, content).unwrap();
            }
            let op = UndoableOp {
                kind: UndoOpKind::Rename,
                items: originals
                    .iter()
                    .zip(&renamed)
                    .map(|(original, renamed)| rename_item(original, renamed))
                    .collect(),
                performed_at: std::time::SystemTime::UNIX_EPOCH,
            };

            // Item 1 is blocked in both directions; items 0 and 2 are each
            // ready for only one direction, so the other one stays unattempted.
            fs::remove_file(&renamed[0]).unwrap();
            fs::write(&renamed[1], "sentinel bytes").unwrap();
            fs::write(&originals[0], "first bytes").unwrap();
            fs::write(&originals[1], "sentinel bytes").unwrap();

            let mut state = AppState::default();
            match direction {
                RenameDirection::Undo => state.undo_journal.record(op.clone()),
                RenameDirection::Redo => state.undo_journal.push_redo(op.clone()),
            }
            let message = match direction {
                RenameDirection::Undo => {
                    replay_rename(
                        state.undo_journal.pop_undo().unwrap(),
                        direction,
                        &guidance,
                        tr("notification-undo-failed-title"),
                    )
                    .await
                }
                RenameDirection::Redo => {
                    replay_rename(
                        state.undo_journal.pop_redo().unwrap(),
                        direction,
                        &guidance,
                        tr("notification-redo-failed-title"),
                    )
                    .await
                }
            };
            let _ = super::super::file_actions::handle(&mut state, message);

            assert_eq!(fs::read_to_string(&renamed[1]).unwrap(), "sentinel bytes");
            assert_eq!(fs::read_to_string(&originals[1]).unwrap(), "sentinel bytes");
            let (expected_moved, expected_retry, moved_content, unattempted) = match direction {
                RenameDirection::Undo => (
                    vec![op.items[2].clone()],
                    vec![op.items[0].clone(), op.items[1].clone()],
                    (&renamed[2], &originals[2], "third bytes"),
                    (&renamed[0], &originals[0], "first bytes"),
                ),
                RenameDirection::Redo => (
                    vec![op.items[0].clone()],
                    vec![op.items[1].clone(), op.items[2].clone()],
                    (&originals[0], &renamed[0], "first bytes"),
                    (&originals[2], &renamed[2], "third bytes"),
                ),
            };
            let (moved_from, moved_to, content) = moved_content;
            assert!(!moved_from.exists());
            assert_eq!(fs::read_to_string(moved_to).unwrap(), content);
            assert!(!unattempted.0.exists());
            assert_eq!(fs::read_to_string(unattempted.1).unwrap(), unattempted.2);

            match direction {
                RenameDirection::Undo => {
                    assert_eq!(state.undo_journal.pop_undo().unwrap().items, expected_retry);
                    assert_eq!(state.undo_journal.pop_redo().unwrap().items, expected_moved);
                }
                RenameDirection::Redo => {
                    assert_eq!(state.undo_journal.pop_undo().unwrap().items, expected_moved);
                    assert_eq!(state.undo_journal.pop_redo().unwrap().items, expected_retry);
                }
            }
            assert_eq!(state.notifications.len(), 1);
            assert_eq!(
                state.notifications[0].severity,
                NotificationSeverity::Warning
            );
        }
    }

    #[tokio::test]
    async fn create_folder_undo_removes_only_empty_local_folder() {
        let guidance = app_runtime().backend_error_guidance();
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("created");

        create_folder_path(folder.clone(), &guidance).await.unwrap();
        assert!(folder.is_dir());
        delete_empty_directories(vec![folder.clone()], &guidance)
            .await
            .unwrap();
        assert!(!folder.exists());

        create_folder_path(folder.clone(), &guidance).await.unwrap();
        fs::write(folder.join("child.txt"), "content").unwrap();
        assert!(delete_empty_directories(vec![folder.clone()], &guidance)
            .await
            .is_err());
        assert!(folder.exists());
    }
}
