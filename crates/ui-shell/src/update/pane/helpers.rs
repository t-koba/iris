use super::*;

pub(super) fn handle_select_item(
    state: &mut AppState,
    pane_idx: usize,
    message: PaneMessage,
) -> Task<Message> {
    let PaneMessage::SelectItem(index) = message else {
        return Task::none();
    };
    state.active_pane = pane_idx;
    let now = std::time::Instant::now();
    let is_double_click = state.pane(pane_idx).last_click_index == Some(index)
        && state
            .pane(pane_idx)
            .last_click_at
            .map(|t| now.duration_since(t) <= Duration::from_millis(DOUBLE_CLICK_THRESHOLD_MS))
            .unwrap_or(false);

    let shift = state.keyboard_modifiers.shift();
    let command = state.keyboard_modifiers.command();
    {
        let pane = state.pane_mut(pane_idx);
        pane.last_click_index = Some(index);
        pane.last_click_at = Some(now);

        if shift {
            pane.select_range_to(index, command);
        } else if command {
            pane.toggle_selection(index);
        } else {
            pane.select_single(index);
        }
    }

    let preview_task = refresh_preview_for_selection(state);

    if is_double_click {
        if let Some(entry) = state.pane(pane_idx).entry(index) {
            if entry.is_dir {
                return navigate_to_folder(state, pane_idx, entry.object_ref.clone());
            }
            return Task::batch([preview_task, open_object_task(entry.object_ref.clone())]);
        }
    }

    preview_task
}

pub(super) fn handle_set_filter(
    state: &mut AppState,
    pane_idx: usize,
    message: PaneMessage,
) -> Task<Message> {
    let PaneMessage::SetFilter(query) = message else {
        return Task::none();
    };
    let (
        path,
        show_hidden,
        model,
        run_id,
        cancellation_token,
        should_run_recursive,
        collect_gps_points,
    ) = {
        let show_hidden = state.show_hidden_files;
        let pane = state.pane_mut(pane_idx);
        pane.set_filter_query(query);
        pane.scroll_y = 0.0;
        let should_run_recursive = pane.is_filter_active()
            && pane.filter_model.scope == Scope::Recursive
            && !app_runtime().is_virtual_display_path(&pane.current_path);
        let collect_gps_points = pane.filter_gps_picker_open;
        if should_run_recursive {
            let (run_id, cancellation_token) = pane.begin_recursive_filter();
            (
                pane.current_path.clone(),
                show_hidden,
                pane.filter_model.clone(),
                run_id,
                Some(cancellation_token),
                true,
                collect_gps_points,
            )
        } else {
            pane.stop_recursive_filter();
            (
                String::new(),
                show_hidden,
                pane.filter_model.clone(),
                pane.filter_run_id,
                None,
                false,
                false,
            )
        }
    };
    if should_run_recursive {
        let cancellation_token =
            cancellation_token.expect("recursive filter has a cancellation token");
        return Task::batch([
            refresh_preview_for_selection(state),
            recursive_filter_task(RecursiveFilterRequest {
                pane_idx,
                run_id,
                path,
                show_hidden,
                model,
                cancellation_token,
                collect_gps_points,
                pdf_limits: state.pdf_text_search.limits(),
            }),
        ]);
    }
    let preview_task = refresh_preview_for_selection(state);
    let metadata_task = schedule_visible_metadata_hydration(state, pane_idx);
    Task::batch([preview_task, metadata_task])
}

pub(super) fn rename_object_task(target: ObjectRef, new_name: String) -> Task<Message> {
    let original_path = PathBuf::from(&target.display_path);
    let renamed_path = original_path
        .parent()
        .map(|parent| parent.join(&new_name))
        .unwrap_or_else(|| PathBuf::from(&new_name));
    let failure_title = crate::i18n::tr("notification-rename-failed-title");
    let guidance = app_runtime().backend_error_guidance();
    Task::perform(
        async move {
            app_runtime()
                .rename_object(&target, &new_name, &guidance)
                .await
        },
        move |result| Message::RenameCompleted {
            original_path: original_path.clone(),
            renamed_path,
            failure_title,
            result,
        },
    )
}

pub(super) fn schedule_initial_map_tile_fetches(
    state: &mut AppState,
    pane_idx: usize,
) -> Task<Message> {
    if !state.map_tile_fetch_enabled || !state.pane(pane_idx).filter_gps_picker_open {
        return Task::none();
    }
    let pane = state.pane(pane_idx);
    let bounds = pane
        .gps_map_bounds()
        .or_else(|| {
            let points = pane
                .filter_gps_points
                .iter()
                .map(|(lat, lon)| crate::views::filter::map_panel::LatLon {
                    lat: f64::from(*lat),
                    lon: f64::from(*lon),
                })
                .collect::<Vec<_>>();
            crate::views::filter::map_panel::fit_bounds(&points)
        })
        .unwrap_or(crate::views::filter::map_panel::GpsBounds {
            min_lat: -85.0,
            max_lat: 85.0,
            min_lon: -180.0,
            max_lon: 180.0,
        });
    let viewport = MapViewport::fit_bounds(bounds, 360.0, 140.0, 18.0);
    schedule_map_tile_fetches(state, pane_idx, visible_tiles(viewport, 360.0, 140.0))
}

pub(super) fn schedule_map_tile_fetches(
    state: &mut AppState,
    pane_idx: usize,
    tiles: Vec<TileCoord>,
) -> Task<Message> {
    if !state.map_tile_fetch_enabled || !state.pane(pane_idx).filter_gps_picker_open {
        return Task::none();
    }
    let mut tasks = Vec::new();
    {
        let pane = state.pane_mut(pane_idx);
        for tile in tiles {
            let retry_blocked = pane
                .filter_map_tiles_failed
                .get(&tile)
                .is_some_and(|failed_at| failed_at.elapsed() < MAP_TILE_RETRY_BACKOFF);
            if pane.filter_map_tiles.contains_key(&tile)
                || pane.filter_map_tiles_loading.contains(&tile)
                || retry_blocked
            {
                continue;
            }
            pane.filter_map_tiles_failed.remove(&tile);
            pane.filter_map_tiles_loading.insert(tile);
            tasks.push(Task::perform(
                async move { (tile, app_runtime().fetch_map_tile(tile).await) },
                move |(tile, result)| {
                    Message::Pane(pane_idx, PaneMessage::GpsMapTileLoaded { tile, result })
                },
            ));
        }
    }
    Task::batch(tasks)
}

pub(super) fn sync_date_picker_inputs_from_model(pane: &mut crate::state::PaneState) {
    if let Some(date) = &pane.filter_model.date {
        pane.filter_date_start_input = date.min.map(format_date).unwrap_or_default();
        pane.filter_date_end_input = date.max.map(format_date).unwrap_or_default();
    } else {
        pane.filter_date_start_input.clear();
        pane.filter_date_end_input.clear();
    }
}

pub(super) fn sync_date_anchor_from_inputs(pane: &mut crate::state::PaneState) {
    pane.filter_date_anchor = date_selection_from_inputs(pane)
        .start
        .or_else(|| Some(today_date()));
}

pub(super) fn date_selection_from_inputs(
    pane: &crate::state::PaneState,
) -> crate::views::filter::date_range::DateRangeSelection {
    crate::views::filter::date_range::DateRangeSelection {
        start: parse_date_only(&pane.filter_date_start_input),
        end: parse_date_only(&pane.filter_date_end_input),
    }
    .normalized()
}

pub(super) fn apply_date_selection_to_inputs(
    pane: &mut crate::state::PaneState,
    selection: crate::views::filter::date_range::DateRangeSelection,
) {
    let selection = selection.normalized();
    pane.filter_date_start_input = selection.start.map(format_date_input).unwrap_or_default();
    pane.filter_date_end_input = selection.end.map(format_date_input).unwrap_or_default();
    pane.filter_date_anchor = selection.start.or(pane.filter_date_anchor);
}

pub(super) fn shift_date_anchor(pane: &mut crate::state::PaneState, months: i32) {
    let anchor = pane.filter_date_anchor.unwrap_or_else(today_date);
    let first = NaiveDate::from_ymd_opt(anchor.year(), anchor.month(), 1).expect("valid month");
    pane.filter_date_anchor = if months < 0 {
        first.checked_sub_months(Months::new(months.unsigned_abs()))
    } else {
        first.checked_add_months(Months::new(months as u32))
    };
}

pub(super) fn apply_date_range_query(pane: &crate::state::PaneState) -> Option<String> {
    let start = pane.filter_date_start_input.trim();
    let end = pane.filter_date_end_input.trim();
    let min = if start.is_empty() {
        None
    } else {
        Some(parse_date_start(start)?)
    };
    let max = if end.is_empty() {
        None
    } else {
        Some(parse_date_end(end)?)
    };

    let mut model = pane.filter_model.clone();
    model.date = (min.is_some() || max.is_some()).then_some(RangeFilter { min, max });
    Some(format_filter_tokens(&model))
}

pub(super) fn parse_date_only(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok()
}

pub(super) fn format_date_input(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

pub(super) fn today_date() -> NaiveDate {
    chrono::Local::now().date_naive()
}

pub(super) fn sync_gps_picker_inputs_from_model(pane: &mut crate::state::PaneState) {
    if let GpsFilter::Bounds(bounds) = pane.filter_model.gps {
        pane.filter_gps_min_lat_input = format_gps_input(bounds.min_lat);
        pane.filter_gps_max_lat_input = format_gps_input(bounds.max_lat);
        pane.filter_gps_min_lon_input = format_gps_input(bounds.min_lon);
        pane.filter_gps_max_lon_input = format_gps_input(bounds.max_lon);
    } else {
        clear_gps_picker_inputs(pane);
    }
}

pub(super) fn clear_gps_picker_inputs(pane: &mut crate::state::PaneState) {
    pane.filter_gps_min_lat_input.clear();
    pane.filter_gps_max_lat_input.clear();
    pane.filter_gps_min_lon_input.clear();
    pane.filter_gps_max_lon_input.clear();
}

pub(super) fn apply_gps_bounds_query(pane: &crate::state::PaneState) -> Option<String> {
    let bounds = GpsBounds::parse(pane.gps_inputs())?;
    let mut model = pane.filter_model.clone();
    model.gps = GpsFilter::Bounds(bounds);
    Some(format_filter_tokens(&model))
}

pub(super) fn format_gps_input(value: f32) -> String {
    let mut text = format!("{value:.6}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

pub(super) fn apply_directory_entries(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
    entries: Vec<iris_core_domain::types::list::ListEntry>,
    loading_full: bool,
) -> Task<Message> {
    if state.pane(pane_idx).directory_target() != target {
        return Task::none();
    }

    let previous_entries = state.pane(pane_idx).entries.clone();
    invalidate_changed_thumbnail_entries(state, &previous_entries, &entries);
    {
        let pane = state.pane_mut(pane_idx);
        pane.replace_entries(entries);
        pane.scroll_y = 0.0;
        pane.load_state = if loading_full {
            PaneLoadState::LoadingMore
        } else {
            PaneLoadState::Loaded
        };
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
    let metadata_task = schedule_visible_metadata_hydration(state, pane_idx);
    Task::batch([thumbnail_task, preview_task, metadata_task])
}

pub(super) fn apply_directory_entry_batch(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
    entries: Vec<iris_core_domain::types::list::ListEntry>,
    done: bool,
) -> Task<Message> {
    if state.pane(pane_idx).directory_target() != target {
        return Task::none();
    }

    {
        let pane = state.pane_mut(pane_idx);
        pane.append_entries(entries);
        pane.load_state = if done {
            PaneLoadState::Loaded
        } else {
            PaneLoadState::LoadingMore
        };
        if pane.focused_index.is_none() {
            pane.focused_index = pane.first_visible_index();
        }
    }

    sync_thumbnail_generation_queue(state);
    let thumbnail_task = generate_thumbnails(state);
    let preview_task = if pane_idx == state.active_pane {
        refresh_preview_for_selection(state)
    } else {
        Task::none()
    };
    let metadata_task = schedule_visible_metadata_hydration(state, pane_idx);
    Task::batch([thumbnail_task, preview_task, metadata_task])
}

pub fn refresh_path_suggestions(state: &mut AppState, pane_idx: usize) {
    let suggestions = build_path_suggestions(state, pane_idx, PATH_SUGGESTION_LIMIT);
    let pane = state.pane_mut(pane_idx);
    pane.path_suggestions = suggestions;
    pane.path_suggestion_selected = None;
}

/// Loads an already canonical right-pane history target without changing its history.
pub(super) fn navigate_to_folder(
    state: &mut AppState,
    pane_idx: usize,
    object: ObjectRef,
) -> Task<Message> {
    if object.ensure_operable().is_err() {
        return open_object_task(object);
    }
    if app_runtime().is_virtual_display_path(&object.display_path) {
        navigate_to_target(state, pane_idx, DirectoryTarget::Object(object.into()))
    } else {
        navigate_pane_to_path(state, pane_idx, object.display_path)
    }
}
