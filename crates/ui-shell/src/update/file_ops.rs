use crate::input::dnd::{DndOperation, DndState, DndTarget};
use crate::messages::{JobMessage, Message, PendingItemResult};
use crate::runtime::app_runtime;
use crate::state::{
    AppState, JobDisplayInfo, NotificationAction, NotificationSeverity, PendingFileItem,
    PendingFileOperation,
};
use crate::undo::{UndoItem, UndoOpKind};
use crate::update::undo_ops::record_undo_op_task;
use iced::Task;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::transfer::{JobId, JobState};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod dnd_ops;
mod pending_ops;

pub use dnd_ops::current_dnd_operation;
pub(super) use dnd_ops::{dnd_target_directory, perform_dnd_drop, perform_external_drop};
pub use pending_ops::{
    apply_conflict_resolution, cancel_job_state, dismiss_job_decisions, fail_pending_job,
    process_pending_operation, resolve_failed_items, start_pending_file_operation,
    start_pending_file_operation_with_undo_action,
};
pub(crate) use pending_ops::{
    max_concurrent_transfers_for_items, record_transfer_undo, replay_entry_to_restore,
    restore_replay_entry,
};
#[cfg(windows)]
pub(crate) use pending_ops::{start_ordinary_transfer, try_start_retained_move};

// A transfer can finish after focus has moved to a different pane. Reload
// each affected visible listing once, including searches above the change.
pub(super) fn refresh_changed_paths<'a>(
    state: &mut AppState,
    paths: impl IntoIterator<Item = &'a Path> + Clone,
) -> Task<Message> {
    let panes = if state.dual_pane_enabled { 0..2 } else { 0..1 };
    Task::batch(panes.filter_map(|index| {
        let pane = state.pane(index);
        let folder = Path::new(&pane.current_path);
        let changed = paths.clone().into_iter().any(|path| {
            path.parent() == Some(folder)
                || (pane.showing_recursive_results && path.starts_with(folder))
        });
        changed.then(|| super::interactions::refresh_pane(state, index))
    }))
}

pub(super) fn refresh_transfer(
    state: &mut AppState,
    pending: &PendingFileOperation,
) -> Task<Message> {
    let paths = pending.items.iter().flat_map(|item| {
        [
            Some(Path::new(&item.destination_path)),
            item.installed_path.as_deref().map(Path::new),
            pending
                .is_move
                .then(|| Path::new(&item.source.display_path)),
        ]
        .into_iter()
        .flatten()
    });
    refresh_changed_paths(state, paths)
}

pub(crate) fn next_job_id(state: &AppState) -> Option<JobId> {
    app_runtime().next_job_id(state.jobs.iter().map(|job| &job.id))
}

fn pending_transfer_item(source: ObjectRef, destination: PathBuf) -> PendingFileItem {
    PendingFileItem::new(source, destination.to_string_lossy().into_owned())
}

pub(super) fn pending_transfer_items(
    sources: Vec<ObjectRef>,
    directory: &Path,
) -> Result<Vec<PendingFileItem>, String> {
    sources
        .into_iter()
        .map(|source| {
            let destination = app_runtime().transfer_destination_for_source(directory, &source)?;
            Ok(pending_transfer_item(source, destination))
        })
        .collect()
}

pub fn open_object_task(object_ref: ObjectRef) -> Task<Message> {
    Task::perform(
        async move { app_runtime().open_object(&object_ref).await },
        Message::OpenObjectCompleted,
    )
}
