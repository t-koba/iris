use crate::messages::{Message, PaneMessage};
use crate::runtime::app_runtime;
use crate::state::{
    AppState, DirectoryTarget, PaneLoadState, PaneState, PathSuggestion, SortOrder, ViewMode,
};
use crate::update::file_ops::open_object_task;
use crate::update::helpers::*;
use crate::update::metadata_hydration::schedule_visible_metadata_hydration;
use crate::update::preview::refresh_preview_for_selection;
use crate::update::recursive_filter::{recursive_filter_task, RecursiveFilterRequest};
use crate::update::thumbnail::*;
use crate::views::filter::map_panel::{visible_tiles, MapViewport, TileCoord};
use crate::widgets::metrics::{
    GRID_FILE_ROW_HEIGHT, GRID_FOLDER_ROW_HEIGHT, GRID_SECTION_SEPARATOR_HEIGHT, LIST_HEADER_HEIGHT,
};
use chrono::{Datelike, Months, NaiveDate};
use iced::Task;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::object::ObjectRef;
use iris_search::filter::Scope;
use iris_search::filter::{GpsBounds, GpsFilter, RangeFilter};
use iris_search::token::{format_date, format_filter_tokens, parse_date_end, parse_date_start};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const PATH_SUGGESTION_LIMIT: usize = 8;
pub(super) const MAP_TILE_RETRY_BACKOFF: Duration = Duration::from_secs(15);

mod directory;
mod filter;
mod helpers;
mod path_suggestions;

pub use helpers::refresh_path_suggestions;
use helpers::*;
use path_suggestions::*;

/// Moves focus; with Shift held the selection extends from the anchor, otherwise it follows focus.
fn move_focus(
    state: &mut AppState,
    pane_idx: usize,
    step: impl FnOnce(&mut PaneState),
) -> Task<Message> {
    let extend = state.keyboard_modifiers.shift();
    let command = state.keyboard_modifiers.command();
    let pane = state.pane_mut(pane_idx);
    let anchor = pane
        .visible_selection_anchor_index()
        .or(pane.focused_index)
        .or_else(|| pane.selected_indices.iter().copied().min());
    step(pane);
    let Some(index) = pane.focused_index else {
        return Task::none();
    };
    if extend {
        pane.select_range_from(anchor.unwrap_or(index), index, command);
    } else {
        pane.select_single(index);
    }
    refresh_preview_and_reveal(state, pane_idx)
}

pub(super) fn refresh_preview_and_reveal(state: &mut AppState, pane_idx: usize) -> Task<Message> {
    let preview = refresh_preview_for_selection(state);
    let pane = state.pane(pane_idx);
    let Some(index) = pane.focused_index else {
        return preview;
    };
    let items_per_row = grid_items_per_row_for_pane(state, pane_idx).max(1);
    let (target_y, target_height) = match pane.view_mode {
        ViewMode::List => {
            let Some(position) = pane.visible_position(index) else {
                return preview;
            };
            (
                LIST_HEADER_HEIGHT + pane.list_row_offset(position),
                pane.list_row_offset(position + 1) - pane.list_row_offset(position),
            )
        }
        ViewMode::Grid => {
            let Some(target) = grid_focus_target(pane, index, items_per_row) else {
                return preview;
            };
            target
        }
    };
    let viewport_height = pane.viewport_height.max(1.0);
    if target_y >= pane.scroll_y && target_y + target_height <= pane.scroll_y + viewport_height {
        return preview;
    }
    let y = (target_y - (viewport_height - target_height).max(0.0) / 2.0).max(0.0);
    let reveal = iced::widget::operation::scroll_to(
        crate::app::ids::pane_scroll_id(pane_idx),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y },
    );
    Task::batch([preview, reveal])
}

fn grid_focus_target(
    pane: &PaneState,
    index: crate::state::EntryIndex,
    items_per_row: usize,
) -> Option<(f32, f32)> {
    let position = pane.visible_position(index)?;
    let entry = pane.entry(index)?;
    let items_per_row = items_per_row.max(1);
    let folder_count = pane.visible_folder_indices().len();
    let (position, section_top, row_height) = if entry.is_dir {
        (position, 0.0, GRID_FOLDER_ROW_HEIGHT)
    } else {
        let file_position = position.checked_sub(folder_count)?;
        let folder_rows = folder_count.div_ceil(items_per_row);
        let separator = if folder_count > 0 {
            GRID_SECTION_SEPARATOR_HEIGHT
        } else {
            0.0
        };
        (
            file_position,
            folder_rows as f32 * GRID_FOLDER_ROW_HEIGHT + separator,
            GRID_FILE_ROW_HEIGHT,
        )
    };
    Some((
        section_top + (position / items_per_row) as f32 * row_height,
        row_height,
    ))
}

pub fn handle_pane_message(
    state: &mut AppState,
    pane_idx: usize,
    msg: PaneMessage,
) -> Task<Message> {
    match msg {
        PaneMessage::NavigateTo(index) => {
            if let Some(entry) = state.pane(pane_idx).entry(index) {
                if entry.is_dir {
                    return navigate_to_folder(state, pane_idx, entry.object_ref.clone());
                }
                state.pane_mut(pane_idx).select_single(index);
            }
        }

        PaneMessage::NavigateToPath(path) => {
            return navigate_pane_to_path(state, pane_idx, path);
        }

        PaneMessage::RetryDirectory if state.pane(pane_idx).showing_recursive_results => {
            return super::interactions::refresh_pane(state, pane_idx);
        }
        PaneMessage::RetryDirectory => return load_current_directory(state, pane_idx),

        PaneMessage::NavigateToBreadcrumb(index) => {
            if let Some(segment) = state.pane(pane_idx).breadcrumb_segments.get(index) {
                return navigate_to_target(state, pane_idx, segment.target.clone());
            }
        }

        PaneMessage::RemotePathResolved {
            target,
            request,
            result,
        } => {
            let Some(pane) = state.pane_checked(pane_idx) else {
                return Task::none();
            };
            if !pane.accepts_directory_load(&target, &request) {
                return Task::none();
            }
            let pane = state.pane_mut(pane_idx);
            match result {
                Ok(object) => {
                    let exact = DirectoryTarget::Object(Arc::new(object));
                    if let Some(previous) = pane
                        .history_index
                        .checked_sub(1)
                        .and_then(|index| pane.navigation_history.get_mut(index))
                        .filter(|previous| **previous == target)
                    {
                        *previous = exact.clone();
                    }
                    pane.set_directory_target(exact);
                    return load_current_directory(state, pane_idx);
                }
                Err(message) => {
                    pane.directory_load_request = None;
                    pane.load_state = PaneLoadState::Failed { message };
                }
            }
        }

        m @ (PaneMessage::DirectoryHeadLoaded { .. }
        | PaneMessage::DirectoryLoaded { .. }
        | PaneMessage::DirectoryBatchLoaded { .. }
        | PaneMessage::MetadataHydrated(..)
        | PaneMessage::DirectoryLoadFailed { .. }) => {
            return directory::handle(state, pane_idx, m);
        }

        m @ PaneMessage::SelectItem(..) => {
            return handle_select_item(state, pane_idx, m);
        }

        PaneMessage::ToggleSelection(index) => {
            state.active_pane = pane_idx;
            state.pane_mut(pane_idx).toggle_selection(index);
            return refresh_preview_and_reveal(state, pane_idx);
        }

        PaneMessage::SelectAll => {
            state.pane_mut(pane_idx).select_all();
            return refresh_preview_and_reveal(state, pane_idx);
        }

        PaneMessage::ClearSelection => {
            state.pane_mut(pane_idx).clear_selection();
            return refresh_preview_and_reveal(state, pane_idx);
        }

        PaneMessage::FocusNext => return move_focus(state, pane_idx, |pane| pane.move_focus_by(1)),

        PaneMessage::FocusPrevious => {
            return move_focus(state, pane_idx, |pane| pane.move_focus_by(-1));
        }

        PaneMessage::FocusNextRow => {
            let items_per_row = grid_items_per_row_for_pane(state, pane_idx);
            return move_focus(state, pane_idx, |pane| {
                pane.move_focus_by(items_per_row as isize)
            });
        }

        PaneMessage::FocusPreviousRow => {
            let items_per_row = grid_items_per_row_for_pane(state, pane_idx);
            return move_focus(state, pane_idx, |pane| {
                pane.move_focus_by(-(items_per_row as isize))
            });
        }

        PaneMessage::ActivateFocused => {
            if let Some(index) = state.pane(pane_idx).focused_index {
                if let Some(entry) = state.pane(pane_idx).entry(index) {
                    let object_ref = entry.object_ref.clone();
                    if entry.is_dir {
                        return navigate_to_folder(state, pane_idx, object_ref);
                    }
                    state.pane_mut(pane_idx).select_single(index);
                    let preview_task = refresh_preview_for_selection(state);
                    return Task::batch([preview_task, open_object_task(object_ref)]);
                }
            }
        }

        PaneMessage::SetViewMode(mode) => {
            if state.pane(pane_idx).view_mode == mode {
                return Task::none();
            }
            state.pane_mut(pane_idx).view_mode = mode;
            match state.pane(pane_idx).view_mode {
                ViewMode::Grid => {
                    prepare_grid_view(state, pane_idx);
                    sync_thumbnail_generation_queue(state);
                    let thumbnail_task = generate_thumbnails(state);
                    let metadata_task = schedule_visible_metadata_hydration(state, pane_idx);
                    return Task::batch([thumbnail_task, metadata_task]);
                }
                ViewMode::List => {
                    stop_thumbnail_work(state);
                    return schedule_visible_metadata_hydration(state, pane_idx);
                }
            }
        }

        PaneMessage::SetSortKey(key) => {
            let pane = state.pane_mut(pane_idx);
            if pane.sort_key == key {
                pane.sort_order = if pane.sort_order == SortOrder::Ascending {
                    SortOrder::Descending
                } else {
                    SortOrder::Ascending
                };
            } else {
                pane.sort_key = key;
                pane.sort_order = SortOrder::Ascending;
            }
            pane.sort_entries();
            return schedule_visible_metadata_hydration(state, pane_idx);
        }

        PaneMessage::ToggleSortOrder => {
            let pane = state.pane_mut(pane_idx);
            pane.sort_order = match pane.sort_order {
                SortOrder::Ascending => SortOrder::Descending,
                SortOrder::Descending => SortOrder::Ascending,
            };
            pane.sort_entries();
            return schedule_visible_metadata_hydration(state, pane_idx);
        }

        m @ PaneMessage::SetFilter(..) => {
            return handle_set_filter(state, pane_idx, m);
        }

        PaneMessage::PathInputChanged(value) => {
            state.pane_mut(pane_idx).path_input = value;
            refresh_path_suggestions(state, pane_idx);
        }

        PaneMessage::CommitPathEdit => {
            let (input, current_path) = {
                let pane = state.pane(pane_idx);
                let selected = pane
                    .path_suggestion_selected
                    .and_then(|index| pane.path_suggestions.get(index))
                    .map(|suggestion| suggestion.value.clone());
                (
                    selected.unwrap_or_else(|| pane.path_input.trim().to_string()),
                    pane.current_path.clone(),
                )
            };
            if input.is_empty() {
                return Task::none();
            }
            let Some(path) = app_runtime().resolve_navigation_input(&input, &current_path) else {
                return Task::none();
            };
            state.pane_mut(pane_idx).close_path_editor();
            return navigate_pane_to_path(state, pane_idx, path);
        }

        PaneMessage::CancelPathEdit => {
            state.pane_mut(pane_idx).close_path_editor();
        }

        PaneMessage::PathSuggestionNext => {
            move_path_suggestion_selection(state, pane_idx, 1);
        }

        PaneMessage::PathSuggestionPrevious => {
            move_path_suggestion_selection(state, pane_idx, -1);
        }

        PaneMessage::AcceptPathSuggestion => {
            accept_path_suggestion(state, pane_idx);
        }

        PaneMessage::CommitPathSuggestion(index) => {
            let (input, current_path) = {
                let pane = state.pane(pane_idx);
                let Some(suggestion) = pane.path_suggestions.get(index) else {
                    return Task::none();
                };
                (suggestion.value.clone(), pane.current_path.clone())
            };
            let Some(path) = app_runtime().resolve_navigation_input(&input, &current_path) else {
                return Task::none();
            };
            state.pane_mut(pane_idx).close_path_editor();
            return navigate_pane_to_path(state, pane_idx, path);
        }

        m @ (PaneMessage::AppendFilterToken(..)
        | PaneMessage::ToggleDateRangePicker
        | PaneMessage::SetDateRangeStart(..)
        | PaneMessage::SetDateRangeEnd(..)
        | PaneMessage::ApplyDateRange
        | PaneMessage::ClearDateRange
        | PaneMessage::SelectDateRangeDay(..)
        | PaneMessage::PreviousDateRangeMonth
        | PaneMessage::NextDateRangeMonth
        | PaneMessage::PresetDateToday
        | PaneMessage::PresetDateMonth
        | PaneMessage::PresetDateYear
        | PaneMessage::ToggleGpsBoundsPicker
        | PaneMessage::SetGpsMinLat(..)
        | PaneMessage::SetGpsMaxLat(..)
        | PaneMessage::SetGpsMinLon(..)
        | PaneMessage::SetGpsMaxLon(..)
        | PaneMessage::ApplyGpsBounds
        | PaneMessage::ApplyGpsBoundsFromMap { .. }
        | PaneMessage::GpsMapVisibleTiles(..)
        | PaneMessage::GpsMapTileLoaded { .. }
        | PaneMessage::RecursiveFilterGpsPoints { .. }
        | PaneMessage::RecursiveFilterFailed { .. }
        | PaneMessage::CancelRecursiveFilter
        | PaneMessage::ClearGpsBounds
        | PaneMessage::RecursiveFilterBatch { .. }) => {
            return filter::handle(state, pane_idx, m);
        }

        PaneMessage::LoadMoreItems => {}

        PaneMessage::Scrolled {
            offset_y,
            viewport_height,
        } => {
            let offset_y = offset_y.max(0.0);
            let viewport_height = viewport_height.max(0.0);
            let pane = state.pane_mut(pane_idx);
            if pane.update_viewport(offset_y, viewport_height) {
                return schedule_visible_metadata_hydration(state, pane_idx);
            }
        }

        PaneMessage::GridScrolled {
            offset_y,
            viewport_height,
        } => {
            let offset_y = offset_y.max(0.0);
            let viewport_height = viewport_height.max(0.0);
            let (view_mode, changed) = {
                let pane = state.pane_mut(pane_idx);
                let changed = pane.update_viewport(offset_y, viewport_height);
                (pane.view_mode.clone(), changed)
            };
            let mut tasks = Vec::new();
            if changed {
                tasks.push(schedule_visible_metadata_hydration(state, pane_idx));
            }
            if view_mode == ViewMode::Grid && changed {
                sync_thumbnail_generation_queue(state);
                tasks.push(generate_thumbnails(state));
            }
            if !tasks.is_empty() {
                return Task::batch(tasks);
            }
        }

        PaneMessage::InlineRenameInputChanged { index, value } => {
            state
                .pane_mut(pane_idx)
                .update_inline_rename_input(index, value);
        }

        PaneMessage::CommitInlineRename(index) => {
            let Some(mut rename) = state.pane_mut(pane_idx).take_inline_rename_for(index) else {
                return Task::none();
            };
            let new_name = rename.input_value.clone();
            if new_name == rename.original_name {
                return Task::none();
            }
            if let Some(message) = crate::format::file_name_error(&new_name) {
                rename.error_message = Some(message);
                let pane = state.pane_mut(pane_idx);
                pane.inline_rename = Some(rename);
                pane.rebuild_list_row_offsets();
                return Task::none();
            }

            return rename_object_task(rename.target, new_name);
        }

        PaneMessage::CancelInlineRename => {
            state.pane_mut(pane_idx).cancel_inline_rename();
        }
    }
    Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::EntryIndex;

    #[test]
    fn grid_focus_target_preserves_folder_and_file_sections() {
        let mut state = AppState::default();
        state.window_width = 1_000.0;
        let entries = (0..12)
            .map(|index| crate::test_support::local_entry(&format!("/tmp/folder-{index:02}"), true))
            .chain((0..20).map(|index| {
                crate::test_support::local_entry(&format!("/tmp/image-{index:02}.jpg"), false)
            }))
            .collect();
        state.pane_mut(0).replace_entries(entries);

        let pane = state.pane(0);
        let index_of = |name: &str| {
            pane.entries
                .iter()
                .position(|entry| entry.name == name)
                .unwrap() as EntryIndex
        };
        let folder_index = index_of("folder-08");
        let file_index = index_of("image-10.jpg");
        let items_per_row = grid_items_per_row_for_pane(&state, 0).max(1);
        let folder_count = pane.visible_folder_indices().len();
        let folder_rows = folder_count.div_ceil(items_per_row);

        let folder_position = pane.visible_position(folder_index).unwrap();
        assert_eq!(
            grid_focus_target(pane, folder_index, items_per_row),
            Some((
                (folder_position / items_per_row) as f32 * GRID_FOLDER_ROW_HEIGHT,
                GRID_FOLDER_ROW_HEIGHT,
            ))
        );
        let file_position = pane.visible_position(file_index).unwrap() - folder_count;
        assert_eq!(
            grid_focus_target(pane, file_index, items_per_row),
            Some((
                folder_rows as f32 * GRID_FOLDER_ROW_HEIGHT
                    + GRID_SECTION_SEPARATOR_HEIGHT
                    + (file_position / items_per_row) as f32 * GRID_FILE_ROW_HEIGHT,
                GRID_FILE_ROW_HEIGHT,
            ))
        );
    }
}
