//! Filter, date range and GPS bounds messages for a pane.

use crate::messages::{Message, PaneMessage};
use crate::state::{AppState, PaneLoadState};
use iced::Task;
use iris_search::filter::GpsFilter;
use iris_search::token::format_filter_tokens;

use super::handle_pane_message;
use super::helpers::{
    apply_date_range_query, apply_date_selection_to_inputs, apply_gps_bounds_query,
    clear_gps_picker_inputs, date_selection_from_inputs, format_gps_input, parse_date_only,
    schedule_initial_map_tile_fetches, schedule_map_tile_fetches, shift_date_anchor,
    sync_date_anchor_from_inputs, sync_date_picker_inputs_from_model,
    sync_gps_picker_inputs_from_model, today_date,
};
use super::refresh_preview_and_reveal;
use crate::update::preview::refresh_preview_for_selection;
use crate::update::thumbnail::{
    generate_thumbnails, prune_thumbnail_cache, seed_thumbnail_generation_queue,
};

pub(super) fn handle(state: &mut AppState, pane_idx: usize, msg: PaneMessage) -> Task<Message> {
    match msg {
        PaneMessage::AppendFilterToken(token) => {
            let query = {
                let current = state.pane(pane_idx).filter_query.trim();
                if current.is_empty() {
                    token
                } else {
                    format!("{current} {token}")
                }
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::ToggleDateRangePicker => {
            let pane = state.pane_mut(pane_idx);
            pane.filter_date_picker_open = !pane.filter_date_picker_open;
            if pane.filter_date_picker_open {
                sync_date_picker_inputs_from_model(pane);
                sync_date_anchor_from_inputs(pane);
            }
            Task::none()
        }

        PaneMessage::SetDateRangeStart(value) => {
            state.pane_mut(pane_idx).filter_date_start_input = value;
            Task::none()
        }

        PaneMessage::SetDateRangeEnd(value) => {
            state.pane_mut(pane_idx).filter_date_end_input = value;
            Task::none()
        }

        PaneMessage::ApplyDateRange => {
            let Some(query) = apply_date_range_query(state.pane(pane_idx)) else {
                return Task::none();
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::ClearDateRange => {
            let query = {
                let pane = state.pane_mut(pane_idx);
                pane.filter_date_start_input.clear();
                pane.filter_date_end_input.clear();
                pane.filter_date_anchor = Some(today_date());
                let mut model = pane.filter_model.clone();
                model.date = None;
                format_filter_tokens(&model)
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::SelectDateRangeDay(value) => {
            let Some(date) = parse_date_only(&value) else {
                return Task::none();
            };
            let pane = state.pane_mut(pane_idx);
            let selection = date_selection_from_inputs(pane).click(date).normalized();
            apply_date_selection_to_inputs(pane, selection);
            Task::none()
        }

        PaneMessage::PreviousDateRangeMonth => {
            shift_date_anchor(state.pane_mut(pane_idx), -1);
            Task::none()
        }

        PaneMessage::NextDateRangeMonth => {
            shift_date_anchor(state.pane_mut(pane_idx), 1);
            Task::none()
        }

        PaneMessage::PresetDateToday => {
            let pane = state.pane_mut(pane_idx);
            let today = today_date();
            pane.filter_date_anchor = Some(today);
            apply_date_selection_to_inputs(
                pane,
                crate::views::filter::date_range::preset_today(today),
            );
            Task::none()
        }

        PaneMessage::PresetDateMonth => {
            let pane = state.pane_mut(pane_idx);
            let today = today_date();
            pane.filter_date_anchor = Some(today);
            apply_date_selection_to_inputs(
                pane,
                crate::views::filter::date_range::preset_month(today),
            );
            Task::none()
        }

        PaneMessage::PresetDateYear => {
            let pane = state.pane_mut(pane_idx);
            let today = today_date();
            pane.filter_date_anchor = Some(today);
            apply_date_selection_to_inputs(
                pane,
                crate::views::filter::date_range::preset_year(today),
            );
            Task::none()
        }

        PaneMessage::ToggleGpsBoundsPicker => {
            let pane = state.pane_mut(pane_idx);
            pane.filter_gps_picker_open = !pane.filter_gps_picker_open;
            if pane.filter_gps_picker_open {
                sync_gps_picker_inputs_from_model(pane);
            }
            schedule_initial_map_tile_fetches(state, pane_idx)
        }

        PaneMessage::SetGpsMinLat(value) => {
            state.pane_mut(pane_idx).filter_gps_min_lat_input = value;
            Task::none()
        }

        PaneMessage::SetGpsMaxLat(value) => {
            state.pane_mut(pane_idx).filter_gps_max_lat_input = value;
            Task::none()
        }

        PaneMessage::SetGpsMinLon(value) => {
            state.pane_mut(pane_idx).filter_gps_min_lon_input = value;
            Task::none()
        }

        PaneMessage::SetGpsMaxLon(value) => {
            state.pane_mut(pane_idx).filter_gps_max_lon_input = value;
            Task::none()
        }

        PaneMessage::ApplyGpsBounds => {
            let Some(query) = apply_gps_bounds_query(state.pane(pane_idx)) else {
                return Task::none();
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::ApplyGpsBoundsFromMap {
            min_lat,
            max_lat,
            min_lon,
            max_lon,
        } => {
            let pane = state.pane_mut(pane_idx);
            pane.filter_gps_min_lat_input = format_gps_input(min_lat);
            pane.filter_gps_max_lat_input = format_gps_input(max_lat);
            pane.filter_gps_min_lon_input = format_gps_input(min_lon);
            pane.filter_gps_max_lon_input = format_gps_input(max_lon);
            let Some(query) = apply_gps_bounds_query(state.pane(pane_idx)) else {
                return Task::none();
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::GpsMapVisibleTiles(tiles) => schedule_map_tile_fetches(state, pane_idx, tiles),

        PaneMessage::GpsMapTileLoaded { tile, result } => {
            let pane = state.pane_mut(pane_idx);
            pane.filter_map_tiles_loading.remove(&tile);
            match result {
                Ok(bytes) => {
                    pane.filter_map_tiles_failed.remove(&tile);
                    pane.filter_map_tiles
                        .insert(tile, iced::advanced::image::Handle::from_bytes(bytes));
                }
                Err(_) => {
                    pane.filter_map_tiles_failed
                        .insert(tile, std::time::Instant::now());
                }
            }
            Task::none()
        }

        PaneMessage::RecursiveFilterGpsPoints { run_id, points } => {
            if state.pane(pane_idx).filter_run_id == run_id {
                state.pane_mut(pane_idx).filter_gps_points = points;
            }
            Task::none()
        }

        PaneMessage::RecursiveFilterFailed { run_id, error } => {
            if state.pane(pane_idx).filter_run_id == run_id {
                let pane = state.pane_mut(pane_idx);
                pane.clear_entries();
                pane.selected_indices.clear();
                pane.focused_index = None;
                pane.filter_recursive_running = false;
                pane.filter_cancellation_token = None;
                pane.filter_gps_points.clear();
                pane.load_state = PaneLoadState::Failed { message: error };
                if pane_idx == state.active_pane {
                    return refresh_preview_and_reveal(state, pane_idx);
                }
            }
            Task::none()
        }

        PaneMessage::CancelRecursiveFilter => {
            state.pane_mut(pane_idx).stop_recursive_filter();
            Task::none()
        }
        PaneMessage::ClearGpsBounds => {
            let query = {
                let pane = state.pane_mut(pane_idx);
                clear_gps_picker_inputs(pane);
                let mut model = pane.filter_model.clone();
                model.gps = GpsFilter::Any;
                format_filter_tokens(&model)
            };
            handle_pane_message(state, pane_idx, PaneMessage::SetFilter(query))
        }

        PaneMessage::RecursiveFilterBatch {
            run_id,
            entries,
            scanned,
            matched,
            done,
        } => {
            if state.pane(pane_idx).filter_run_id != run_id {
                return Task::none();
            }
            {
                let pane = state.pane_mut(pane_idx);
                pane.filter_recursive_scanned = scanned;
                pane.filter_recursive_matched = matched;
                pane.append_entries(entries);
                pane.load_state = if done {
                    PaneLoadState::Loaded
                } else {
                    PaneLoadState::LoadingMore
                };
                pane.filter_recursive_running = !done;
                if done {
                    pane.filter_cancellation_token = None;
                }
                pane.focused_index = pane.first_visible_index();
            }
            prune_thumbnail_cache(state);
            seed_thumbnail_generation_queue(state);
            let thumbnail_task = generate_thumbnails(state);
            let preview_task = if pane_idx == state.active_pane {
                refresh_preview_for_selection(state)
            } else {
                Task::none()
            };
            Task::batch([thumbnail_task, preview_task])
        }

        PaneMessage::RecursiveFilterProgress {
            run_id,
            scanned,
            matched,
        } => {
            if state.pane(pane_idx).filter_run_id == run_id {
                let pane = state.pane_mut(pane_idx);
                pane.filter_recursive_scanned = scanned;
                pane.filter_recursive_matched = matched;
            }
            Task::none()
        }

        _ => {
            debug_assert!(false, "message routed to the wrong pane handler");
            Task::none()
        }
    }
}
