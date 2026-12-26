use super::*;
use crate::messages::DirectoryMessage;
use crate::update::metadata_hydration::schedule_visible_metadata_hydration;

pub fn handle(state: &mut AppState, message: DirectoryMessage) -> Task<Message> {
    match message {
        DirectoryMessage::RefreshRequested { pane_idx, path } => {
            return schedule_directory_refresh(state, pane_idx, path);
        }
        DirectoryMessage::Polled {
            target,
            request,
            entries,
        } => {
            if state.pane(0).showing_recursive_results || state.pane(0).directory_target() != target
            {
                return Task::none();
            }
            if request.is_none() && state.pane(0).directory_load_request.is_some() {
                return Task::none();
            }
            if let Some(request) = request {
                if !state
                    .pane(0)
                    .directory_load_request
                    .as_ref()
                    .is_some_and(|current| std::sync::Arc::ptr_eq(current, &request))
                {
                    return Task::none();
                }
                state.pane_mut(0).directory_load_request = None;
            }

            let old_signature = directory_signature(&state.pane(0).entries);
            let new_signature = directory_signature(&entries);

            if old_signature != new_signature {
                let pane = state.pane(0);
                let previous_entries = pane.entries.clone();
                let selected_keys: Vec<_> = pane
                    .selected_indices
                    .iter()
                    .filter_map(|&index| pane.entry_object_key(index).cloned())
                    .collect();
                let focused_key = pane
                    .focused_index
                    .and_then(|index| pane.entry_object_key(index).cloned());
                let anchor_key = pane.selection_anchor_key.clone();

                invalidate_changed_thumbnail_entries(state, &previous_entries, &entries);
                state.pane_mut(0).replace_entries(entries);
                state.pane_mut(0).load_state = PaneLoadState::Loaded;
                prune_thumbnail_cache(state);
                sync_thumbnail_generation_queue(state);

                let pane = state.pane_mut(0);
                let visible_index_for_key = |key| {
                    pane.entry_index_by_object_key(key)
                        .filter(|index| pane.visible_position(*index).is_some())
                };
                let selected = selected_keys
                    .iter()
                    .filter_map(visible_index_for_key)
                    .collect();
                let focused = focused_key
                    .as_ref()
                    .and_then(visible_index_for_key)
                    .or_else(|| pane.first_visible_index());
                pane.selected_indices = selected;
                pane.focused_index = focused;
                pane.selection_anchor_key = anchor_key
                    .filter(|key| pane.entry_index_by_object_key(key).is_some())
                    .or_else(|| {
                        pane.focused_index
                            .and_then(|index| pane.entry_object_key(index).cloned())
                    });

                let thumbnail_task = generate_thumbnails(state);
                let preview_task = if state.active_pane == 0 {
                    refresh_preview_for_selection(state)
                } else {
                    Task::none()
                };
                let metadata_task = schedule_visible_metadata_hydration(state, 0);
                return Task::batch([thumbnail_task, preview_task, metadata_task]);
            }

            state.pane_mut(0).load_state = PaneLoadState::Loaded;
            return schedule_visible_metadata_hydration(state, 0);
        }
        DirectoryMessage::LoadFailed { target, error } => {
            let pane = state.pane_mut(0);
            if !pane.showing_recursive_results
                && pane.directory_target() == target
                && pane.directory_load_request.is_none()
            {
                pane.load_state = PaneLoadState::Failed { message: error };
            }
        }
        DirectoryMessage::MountedVolumesChanged(volumes) => {
            app_runtime().sync_mounted_backends(&volumes);
            connections::sync_mounted_volume_group(state, volumes);
        }
        DirectoryMessage::CloudBackendsLoaded(items) => {
            connections::cloud_backends_loaded(state, items);
        }
        DirectoryMessage::RestoredJobsLoaded(Ok(restored_jobs)) => {
            state.restoring_jobs = false;
            for restored in restored_jobs {
                if state.jobs.iter().any(|job| job.id == restored.id) {
                    continue;
                }
                state.jobs.push(JobDisplayInfo {
                    id: restored.id,
                    description: restored.description,
                    state: restored.state.clone(),
                    progress: ProgressInfo {
                        bytes_completed: 0,
                        bytes_total: None,
                        files_completed: 0,
                        files_total: Some(restored.files_total),
                    },
                    speed_samples: std::collections::VecDeque::new(),
                    speed_bps: None,
                });
            }
        }
        DirectoryMessage::RestoredJobsLoaded(Err(_error)) => {
            state.restoring_jobs = false;
            state.add_notification(
                NotificationSeverity::Error,
                tr("job-recovery-unavailable-title"),
                tr("job-recovery-unavailable-body"),
                vec![crate::state::NotificationAction::Dismiss],
            );
        }
    }

    Task::none()
}

fn schedule_directory_refresh(
    state: &mut AppState,
    pane_idx: usize,
    path: String,
) -> Task<Message> {
    if pane_idx >= 2 || state.active_dialog.is_some() || state.pending_operation.is_some() {
        return Task::none();
    }
    // An untouched pane has no directory yet; loading "" would only fail and
    // replace its empty view with an error page.
    if state.pane(pane_idx).current_path.is_empty() {
        return Task::none();
    }
    // A directory watch cannot refresh a recursive result set.
    if state.pane(pane_idx).showing_recursive_results || state.pane(pane_idx).current_path != path {
        return Task::none();
    }

    refresh_directory_task(state, pane_idx)
}

/// Re-lists both panes when the window regains focus.
///
/// Directory watches cannot see every change: Linux inotify reports only events
/// triggered through this machine's filesystem API, so edits made by other clients
/// on a mounted network share are missed, and virtual (SMB/cloud) paths have no
/// watch at all. Regaining focus is a cheap moment to resynchronize.
pub(crate) fn refresh_directories_on_focus(state: &mut AppState) -> Task<Message> {
    Task::batch((0..2).map(|pane_idx| {
        let path = state.pane(pane_idx).current_path.clone();
        schedule_directory_refresh(state, pane_idx, path)
    }))
}
