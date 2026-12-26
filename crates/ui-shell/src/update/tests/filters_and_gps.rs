use super::*;

#[test]
fn append_filter_token_preserves_text_and_applies_structured_filter() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![
            local_entry("/tmp/photo.jpg", false),
            local_entry("/tmp/report.pdf", false),
        ];
        pane.set_filter_query("photo".to_string());
    }

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::AppendFilterToken("kind:image".to_string())),
    );

    let pane = state.pane(0);
    assert_eq!(pane.filter_query, "photo kind:image");
    assert_eq!(pane.filter_model.text, "photo");
    assert_eq!(
        pane.filter_model.kinds,
        vec![iris_search::segment::IndexedKind::Image]
    );
    assert_eq!(pane.visible_indices(), &[0]);
}

#[test]
fn date_range_picker_replaces_existing_date_tokens() {
    use chrono::TimeZone;

    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo after:2023-01-01 kind:image".to_string());
        pane.filter_date_start_input = "2024-02-03".to_string();
        pane.filter_date_end_input = "2024-02-05".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyDateRange));

    let pane = state.pane(0);
    assert_eq!(
        pane.filter_query,
        "text:photo kind:image after:2024-02-03 before:2024-02-05"
    );
    assert_eq!(pane.filter_model.text, "photo");
    // The applied bounds are the local days the picker names, not UTC ones: the
    // query is reparsed, so the token layer must interpret the dates the same way.
    let date = pane.filter_model.date.as_ref().expect("date range");
    let start = chrono::Local.timestamp_opt(date.min.unwrap(), 0).unwrap();
    assert_eq!(
        start.date_naive(),
        chrono::NaiveDate::from_ymd_opt(2024, 2, 3).unwrap()
    );
    assert_eq!(start.time(), chrono::NaiveTime::MIN);
    let after_end = chrono::Local
        .timestamp_opt(date.max.unwrap() + 1, 0)
        .unwrap();
    assert_eq!(
        after_end.date_naive(),
        chrono::NaiveDate::from_ymd_opt(2024, 2, 6).unwrap()
    );
    assert_eq!(after_end.time(), chrono::NaiveTime::MIN);
}

#[test]
fn date_range_picker_clear_removes_date_without_losing_other_filters() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo after:2024-02-03 before:2024-02-05 kind:image".to_string());
        pane.filter_date_start_input = "2024-02-03".to_string();
        pane.filter_date_end_input = "2024-02-05".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ClearDateRange));

    let pane = state.pane(0);
    assert_eq!(pane.filter_query, "text:photo kind:image");
    assert!(pane.filter_model.date.is_none());
    assert!(pane.filter_date_start_input.is_empty());
    assert!(pane.filter_date_end_input.is_empty());
}

#[test]
fn invalid_date_range_picker_input_keeps_existing_filter() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo kind:image".to_string());
        pane.filter_date_start_input = "2024-02-30".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyDateRange));

    assert_eq!(state.pane(0).filter_query, "photo kind:image");
    assert!(state.pane(0).filter_model.date.is_none());
}

#[test]
fn date_range_calendar_clicks_populate_inputs() {
    let mut state = AppState::default();

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::SelectDateRangeDay("2024-04-20".to_string())),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::SelectDateRangeDay("2024-04-10".to_string())),
    );

    let pane = state.pane(0);
    assert_eq!(pane.filter_date_start_input, "2024-04-10");
    assert_eq!(pane.filter_date_end_input, "2024-04-20");
}

#[test]
fn date_range_calendar_month_navigation_changes_anchor() {
    let mut state = AppState::default();
    state.pane_mut(0).filter_date_anchor =
        Some(chrono::NaiveDate::from_ymd_opt(2024, 4, 15).unwrap());

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::PreviousDateRangeMonth),
    );
    assert_eq!(
        state.pane(0).filter_date_anchor,
        Some(chrono::NaiveDate::from_ymd_opt(2024, 3, 1).unwrap())
    );

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::NextDateRangeMonth),
    );
    assert_eq!(
        state.pane(0).filter_date_anchor,
        Some(chrono::NaiveDate::from_ymd_opt(2024, 4, 1).unwrap())
    );
}

#[test]
fn gps_bounds_picker_replaces_existing_gps_filter() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo gps:present kind:image".to_string());
        pane.filter_gps_min_lat_input = "35.0".to_string();
        pane.filter_gps_max_lat_input = "36.0".to_string();
        pane.filter_gps_min_lon_input = "138.5".to_string();
        pane.filter_gps_max_lon_input = "140.0".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyGpsBounds));

    let pane = state.pane(0);
    assert_eq!(
        pane.filter_query,
        "text:photo kind:image gps:35,36,138.5,140"
    );
    assert!(matches!(
        pane.filter_model.gps,
        iris_search::filter::GpsFilter::Bounds(_)
    ));
}

#[test]
fn gps_map_selection_updates_inputs_and_filter() {
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .set_filter_query("photo kind:image".to_string());

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::ApplyGpsBoundsFromMap {
                min_lat: 35.125,
                max_lat: 36.25,
                min_lon: 138.5,
                max_lon: 140.75,
            },
        ),
    );

    let pane = state.pane(0);
    assert_eq!(pane.filter_gps_min_lat_input, "35.125");
    assert_eq!(pane.filter_gps_max_lat_input, "36.25");
    assert_eq!(pane.filter_gps_min_lon_input, "138.5");
    assert_eq!(pane.filter_gps_max_lon_input, "140.75");
    assert_eq!(
        pane.filter_query,
        "text:photo kind:image gps:35.125,36.25,138.5,140.75"
    );
    assert!(matches!(
        pane.filter_model.gps,
        iris_search::filter::GpsFilter::Bounds(_)
    ));
}

#[test]
fn recursive_filter_gps_points_ignore_stale_runs() {
    let mut state = AppState::default();
    let run_id = state.pane_mut(0).begin_recursive_filter().0;

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterGpsPoints {
                run_id: run_id + 1,
                points: vec![(1.0, 2.0)],
            },
        ),
    );
    assert!(state.pane(0).filter_gps_points.is_empty());

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterGpsPoints {
                run_id,
                points: vec![(35.5, 139.5)],
            },
        ),
    );
    assert_eq!(state.pane(0).filter_gps_points, vec![(35.5, 139.5)]);
}

#[test]
fn gps_bounds_picker_clear_removes_gps_without_losing_other_filters() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo gps:35,36,138.5,140 kind:image".to_string());
        pane.filter_gps_min_lat_input = "35.0".to_string();
        pane.filter_gps_max_lat_input = "36.0".to_string();
        pane.filter_gps_min_lon_input = "138.5".to_string();
        pane.filter_gps_max_lon_input = "140.0".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ClearGpsBounds));

    let pane = state.pane(0);
    assert_eq!(pane.filter_query, "text:photo kind:image");
    assert_eq!(pane.filter_model.gps, iris_search::filter::GpsFilter::Any);
    assert!(pane.filter_gps_min_lat_input.is_empty());
    assert!(pane.filter_gps_max_lat_input.is_empty());
    assert!(pane.filter_gps_min_lon_input.is_empty());
    assert!(pane.filter_gps_max_lon_input.is_empty());
}

#[test]
fn invalid_gps_bounds_picker_input_keeps_existing_filter() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.set_filter_query("photo kind:image".to_string());
        pane.filter_gps_min_lat_input = "91".to_string();
        pane.filter_gps_max_lat_input = "92".to_string();
        pane.filter_gps_min_lon_input = "138.5".to_string();
        pane.filter_gps_max_lon_input = "140.0".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyGpsBounds));

    assert_eq!(state.pane(0).filter_query, "photo kind:image");
    assert_eq!(
        state.pane(0).filter_model.gps,
        iris_search::filter::GpsFilter::Any
    );
}

#[test]
fn recursive_filter_batches_ignore_stale_runs() {
    let mut state = AppState::default();
    let (run_id, _) = state.pane_mut(0).begin_recursive_filter();
    let stale = run_id.wrapping_add(1);

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterBatch {
                run_id: stale,
                entries: vec![local_entry("/tmp/stale.txt", false)],
                scanned: 1,
                done: true,
            },
        ),
    );

    assert!(state.pane(0).entries.is_empty());
    assert!(state.pane(0).filter_recursive_running);

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterBatch {
                run_id,
                entries: vec![local_entry("/tmp/live.txt", false)],
                scanned: 2,
                done: true,
            },
        ),
    );

    let pane = state.pane(0);
    assert_eq!(pane.entries.len(), 1);
    assert_eq!(pane.entries[0].name, "live.txt");
    assert_eq!(pane.filter_recursive_scanned, 2);
    assert_eq!(pane.visible_indices().len(), 1);
    assert!(!pane.filter_recursive_running);
    assert_eq!(pane.load_state, PaneLoadState::Loaded);
}

#[test]
fn recursive_filter_hits_reuse_normal_selection_and_preview_paths() {
    let mut state = AppState::default();
    state.preview_panel_visible = true;
    state.active_pane = 0;
    let (run_id, _) = state.pane_mut(0).begin_recursive_filter();
    let hit = local_entry("/tmp/root/nested/report.pdf", false);
    let expected_ref = hit.object_ref.clone();

    let batch = |entries, done| {
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterBatch {
                run_id,
                entries,
                scanned: 10,
                done,
            },
        )
    };
    let _ = update(
        &mut state,
        batch(vec![local_entry("/tmp/a.txt", false), hit], false),
    );
    assert_eq!(state.pane(0).focused_index, Some(0));
    let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(1)));
    let _ = update(
        &mut state,
        batch(vec![local_entry("/tmp/b.txt", false)], true),
    );

    assert_eq!(state.pane(0).focused_index, Some(1));
    let selected_refs = state.pane(0).selected_object_refs();
    assert_eq!(selected_refs.len(), 1);
    assert_eq!(selected_refs[0].key, expected_ref.key);
    assert_eq!(
        selected_refs[0].parent_stable_id,
        expected_ref.parent_stable_id
    );
    assert_eq!(selected_refs[0].display_path, expected_ref.display_path);
    assert_eq!(state.preview_target_key.as_ref(), Some(&expected_ref.key));
    assert!(state.preview_loading);
}

#[test]
fn cancel_recursive_filter_cancels_token_and_invalidates_run() {
    let mut state = AppState::default();
    let (run_id, token) = state.pane_mut(0).begin_recursive_filter();

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::CancelRecursiveFilter),
    );

    let pane = state.pane(0);
    assert!(token.is_cancelled());
    assert_ne!(pane.filter_run_id, run_id);
    assert!(!pane.filter_recursive_running);
    assert!(pane.filter_cancellation_token.is_none());
}

#[test]
fn gps_visible_tiles_do_not_fetch_when_setting_disabled() {
    let mut state = AppState::default();
    state.pane_mut(0).filter_gps_picker_open = true;

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::GpsMapVisibleTiles(vec![crate::views::filter::map_panel::TileCoord {
                z: 8,
                x: 227,
                y: 100,
            }]),
        ),
    );

    assert!(state.pane(0).filter_map_tiles_loading.is_empty());
    assert!(state.pane(0).filter_map_tiles.is_empty());
}

#[test]
fn gps_loaded_tile_is_stored_as_handle() {
    let mut state = AppState::default();
    let tile = crate::views::filter::map_panel::TileCoord {
        z: 8,
        x: 227,
        y: 100,
    };
    state.pane_mut(0).filter_map_tiles_loading.insert(tile);

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::GpsMapTileLoaded {
                tile,
                result: Ok(vec![137, 80, 78, 71]),
            },
        ),
    );

    assert!(!state.pane(0).filter_map_tiles_loading.contains(&tile));
    assert!(state.pane(0).filter_map_tiles.contains_key(&tile));
}

#[test]
fn gps_failed_tile_is_not_rescheduled_immediately() {
    let mut state = AppState::default();
    let tile = crate::views::filter::map_panel::TileCoord {
        z: 8,
        x: 227,
        y: 100,
    };
    state.map_tile_fetch_enabled = true;
    state.pane_mut(0).filter_gps_picker_open = true;
    state.pane_mut(0).filter_map_tiles_loading.insert(tile);

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::GpsMapTileLoaded {
                tile,
                result: Err("network unavailable".to_string()),
            },
        ),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::GpsMapVisibleTiles(vec![tile])),
    );

    assert!(!state.pane(0).filter_map_tiles_loading.contains(&tile));
    assert!(state.pane(0).filter_map_tiles_failed.contains_key(&tile));
}

#[test]
fn gps_failed_tile_is_retried_after_backoff() {
    let mut state = AppState::default();
    let tile = crate::views::filter::map_panel::TileCoord {
        z: 8,
        x: 227,
        y: 100,
    };
    state.map_tile_fetch_enabled = true;
    state.pane_mut(0).filter_gps_picker_open = true;
    state.pane_mut(0).filter_map_tiles_failed.insert(
        tile,
        std::time::Instant::now()
            - crate::update::pane::MAP_TILE_RETRY_BACKOFF
            - std::time::Duration::from_secs(1),
    );

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::GpsMapVisibleTiles(vec![tile])),
    );

    assert!(state.pane(0).filter_map_tiles_loading.contains(&tile));
    assert!(!state.pane(0).filter_map_tiles_failed.contains_key(&tile));
}

#[tokio::test]
async fn recursive_pdf_text_hits_survive_sort_until_the_search_is_cleared() {
    let root = tempfile::tempdir().expect("tempdir");
    let nested = root.path().join("nested");
    std::fs::create_dir(&nested).expect("nested folder");
    // Short substrings inside longer words should match, independently of filenames.
    for (name, text) in [
        ("doc.pdf", "needle"),
        ("other.pdf", "other"),
        ("needle.pdf", "other"),
    ] {
        let stream = format!("BT ({text}) Tj ET\n");
        std::fs::write(nested.join(name), format!("%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Contents 4 0 R >> endobj\n4 0 obj << /Length {} >> stream\n{stream}endstream endobj\n%%EOF",stream.len())).expect("write pdf");
    }
    let mut state = AppState::default();
    state.pane_mut(0).current_path = root.path().to_string_lossy().into_owned();
    let task = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::SetFilter("ee kind:pdf scope:recursive content:true".into()),
        ),
    );
    for message in collect_task_messages(task).await {
        let _ = update(&mut state, message);
    }
    let pane = state.pane_mut(0);
    assert_eq!(pane.visible_indices().len(), 2);
    pane.sort_entries();
    {
        let mut hits = pane.visible_entries().map(|(_, entry)| entry);
        let doc = hits.next().expect("text hit");
        assert_eq!(doc.name, "doc.pdf");
        assert!(doc
            .annotation
            .as_deref()
            .expect("snippet")
            .contains("needle"));
        assert_eq!(hits.next().expect("name hit").name, "needle.pdf");
    }
    let task = update(&mut state, Message::ClearFilter);
    for message in collect_task_messages(task).await {
        let _ = update(&mut state, message);
    }
    assert_eq!(state.pane(0).entries.len(), 1);
    assert_eq!(state.pane(0).entries[0].name, "nested");
}
