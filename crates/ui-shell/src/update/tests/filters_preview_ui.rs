use super::*;

#[test]
fn thumbnail_completion_clears_inflight_backend_metadata() {
    let mut state = AppState::default();
    let entry = local_entry("/tmp/photo.jpg", false);
    let key = ThumbnailCacheKey::from_entry(&entry);
    state.thumbnail_inflight.insert(key.clone());
    state
        .thumbnail_inflight_backends
        .insert(key.clone(), "local".to_string());

    let _ = update(&mut state, Message::ThumbnailFailed(key.clone()));

    assert!(!state.thumbnail_inflight.contains(&key));
    assert!(!state.thumbnail_inflight_backends.contains_key(&key));
}

#[test]
fn rename_message_starts_inline_rename_for_focused_row() {
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

    let _ = update(&mut state, Message::Rename(0));

    let pane = state.pane(0);
    let rename = pane.inline_rename.as_ref().expect("inline rename");
    assert_eq!(rename.original_name, "old.txt");
    assert_eq!(rename.input_value, "old.txt");
    assert_eq!(rename.target.display_path, "/tmp/old.txt");
    assert!(pane.selected_indices.contains(&0));
    assert_eq!(pane.focused_index, Some(0));
    assert!(state.active_dialog.is_none());
}

#[test]
fn inline_rename_validation_error_stays_inline() {
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

    let _ = update(&mut state, Message::Rename(0));
    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::InlineRenameInputChanged {
                index: 0,
                value: String::new(),
            },
        ),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::CommitInlineRename(0)),
    );

    let rename = state
        .pane(0)
        .inline_rename
        .as_ref()
        .expect("inline rename remains open");
    assert_eq!(rename.input_value, "");
    assert!(rename.error_message.is_some());
}

#[test]
fn inline_rename_rejects_parent_directory_name() {
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

    let _ = update(&mut state, Message::Rename(0));
    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::InlineRenameInputChanged {
                index: 0,
                value: "..".to_string(),
            },
        ),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::CommitInlineRename(0)),
    );

    let rename = state
        .pane(0)
        .inline_rename
        .as_ref()
        .expect("inline rename remains open");
    assert_eq!(
        rename.error_message.as_deref(),
        Some(tr("rename-reserved-name-error").as_str())
    );
}

#[test]
fn create_folder_with_invalid_name_keeps_the_dialog_open() {
    let mut state = AppState::default();
    state.active_dialog = Some(DialogState::CreateFolder {
        input_value: "a/b".to_string(),
    });

    let _ = update(&mut state, Message::PerformCreateFolder("a/b".to_string()));

    assert!(matches!(
        state.active_dialog,
        Some(DialogState::CreateFolder { .. })
    ));
}

#[test]
fn escape_cancels_inline_rename_before_selection_clear() {
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .replace_entries(vec![local_entry("/tmp/old.txt", false)]);
    let _ = update(&mut state, Message::Rename(0));

    let _ = update(
        &mut state,
        Message::KeyPressed(
            iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            iced::keyboard::Modifiers::default(),
        ),
    );

    assert!(state.pane(0).inline_rename.is_none());
    assert!(state.pane(0).selected_indices.contains(&0));
}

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
                matched: 1,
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
                matched: 1,
                done: true,
            },
        ),
    );

    let pane = state.pane(0);
    assert_eq!(pane.entries.len(), 1);
    assert_eq!(pane.entries[0].name, "live.txt");
    assert_eq!(pane.filter_recursive_scanned, 2);
    assert_eq!(pane.filter_recursive_matched, 1);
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

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::RecursiveFilterBatch {
                run_id,
                entries: vec![hit],
                scanned: 10,
                matched: 1,
                done: true,
            },
        ),
    );
    let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(0)));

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

#[tokio::test]
async fn preview_loads_exact_same_name_object_and_ignores_stale_results() {
    let mut state = AppState::default();
    state.preview_panel_visible = true;
    let path = "remote:/current/same.mp4";
    let first = synthetic_remote_entry(path, "first");
    let second = synthetic_remote_entry(path, "second");
    let first_key = first.object_ref.key.clone();
    let second_key = second.object_ref.key.clone();
    let first_thumb = iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
    let second_thumb = iced::widget::image::Handle::from_rgba(1, 1, vec![255, 0, 0, 255]);
    for (entry, handle) in [(&first, &first_thumb), (&second, &second_thumb)] {
        insert_thumbnail_cache(
            &mut state,
            ThumbnailCacheKey::from_entry(entry),
            crate::messages::ThumbnailData {
                handle: handle.clone(),
                memory_len: 4,
            },
        );
    }
    state.pane_mut(0).replace_entries(vec![first, second]);
    let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(0)));
    let old_version = state.preview_request_version;
    let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(1)));
    let version = state.preview_request_version;
    assert_ne!(version, old_version);
    assert_eq!(state.preview_target_key.as_ref(), Some(&second_key));

    // The version and full key independently guard completion.
    for (version, key) in [(old_version, second_key), (version, first_key)] {
        let _ = update(&mut state, Message::PreviewLoaded(version, key, None));
        assert!(state.preview_loading);
        assert!(!state.preview_failed);
    }

    // The real load uses the cache for video, so no backend or IO is needed.
    let load = update(&mut state, Message::PreviewDebounced(version));
    let mut messages = collect_task_messages(load).await;
    assert_eq!(messages.len(), 1);
    let _ = update(&mut state, messages.pop().unwrap());
    assert!(!state.preview_loading);
    assert!(matches!(state.preview_data,
        Some(crate::state::PreviewData::Video { thumbnail: Some(handle), .. }) if handle == second_thumb
    ));
}

#[test]
fn quick_look_toggle_opens_and_requests_preview() {
    let mut state = AppState::default();
    state.active_pane = 0;
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![local_entry("/tmp/report.pdf", false)];
        pane.sort_entries();
        pane.select_single(0);
    }

    let _ = update(&mut state, Message::ToggleQuickLook);

    assert!(state.quick_look_open);
    assert_eq!(
        state.preview_target_key.as_ref(),
        state.pane(0).entry_object_key(0)
    );
    assert!(state.preview_loading);
}

#[test]
fn quick_look_close_clears_private_preview_state() {
    let mut state = AppState::default();
    state.quick_look_open = true;
    state.preview_target_key = Some(local_entry("/tmp/report.pdf", false).object_ref.key);
    state.preview_loading = true;

    let _ = update(&mut state, Message::CloseQuickLook);

    assert!(!state.quick_look_open);
    assert!(state.preview_target_key.is_none());
    assert!(!state.preview_loading);
}

#[test]
fn quick_look_next_moves_single_selection_and_refreshes_preview() {
    let mut state = AppState::default();
    state.quick_look_open = true;
    state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![
            local_entry("/tmp/alpha.txt", false),
            local_entry("/tmp/bravo.txt", false),
        ];
        pane.sort_entries();
        pane.select_single(0);
    }

    let _ = update(&mut state, Message::QuickLookSelectNext);

    let pane = state.pane(0);
    assert_eq!(pane.focused_index, Some(1));
    assert_eq!(pane.selected_indices, [1].into_iter().collect());
    assert_eq!(state.preview_target_key.as_ref(), pane.entry_object_key(1));
    assert!(state.preview_loading);
}

#[test]
fn command_palette_pattern_replaces_only_visible_matches() {
    let mut state = AppState::default();
    let pane = state.active_pane_mut();
    pane.replace_entries(vec![
        local_entry("/tmp/[a]+é.txt", false),
        local_entry("/tmp/[a]+é.TXT", true),
        local_entry("/tmp/[a]+🌸.txt", true),
        local_entry("/tmp/[a]+\n.\n.txt", true),
        local_entry("/tmp/x[a]+é.txt", true),
    ]);
    pane.set_filter_query("kind:folder".into());
    let first = pane
        .visible_indices()
        .iter()
        .copied()
        .find(|i| [2, 3].contains(i))
        .unwrap();
    pane.select_single(1);
    let _ = update(&mut state, Message::OpenCommandPalette);
    let _ = update(
        &mut state,
        Message::CommandPaletteInputChanged("select_by_pattern".into()),
    );
    let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
    for pattern in ["", "[a]+??.txt"] {
        let _ = update(
            &mut state,
            Message::CommandPaletteInputChanged(pattern.into()),
        );
        let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
        assert!(state.pattern_prompt.as_ref().unwrap().error.is_some());
        assert_eq!(state.active_pane().selected_indices, [1].into());
    }
    let _ = update(
        &mut state,
        Message::CommandPaletteInputChanged("[a]+?*.txt".into()),
    );
    let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
    assert!(!state.command_palette_open);
    let pane = state.active_pane();
    assert_eq!(pane.selected_indices, [2, 3].into());
    assert_eq!(pane.focused_index, Some(first));
    assert_eq!(pane.selection_anchor_index(), Some(first));
    assert_eq!(pane.filter_query, "kind:folder");
}

#[test]
fn command_palette_pattern_rejects_changed_folder_and_cancels() {
    let mut state = AppState::default();
    let _ = update(&mut state, Message::OpenPatternPrompt);
    let pane = state.active_pane_mut();
    pane.current_path = "/other".into();
    pane.replace_entries(vec![
        local_entry("/other/a", false),
        local_entry("/other/b", false),
    ]);
    pane.select_single(1);
    let _ = update(&mut state, Message::CommandPaletteInputChanged("*".into()));
    let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
    assert_eq!(
        state.pattern_prompt.as_ref().unwrap().error,
        Some("pattern-folder-changed")
    );
    let _ = update(&mut state, Message::CloseCommandPalette);
    assert!(state.pattern_prompt.is_none());
    assert_eq!(state.active_pane().selected_indices, [1].into());
}

#[test]
fn command_palette_input_resets_selection() {
    let mut state = AppState::default();
    state.command_palette_open = true;
    state.command_palette_selected = 3;

    let _ = update(
        &mut state,
        Message::CommandPaletteInputChanged("quick".to_string()),
    );

    assert_eq!(state.command_palette_query, "quick");
    assert_eq!(state.command_palette_selected, 0);
}

#[test]
fn command_palette_execute_dispatches_selected_command_and_closes() {
    let mut state = AppState::default();
    state.command_palette_open = true;
    state.command_palette_query = "quick".to_string();

    let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);

    assert!(!state.command_palette_open);
    assert!(state.command_palette_query.is_empty());
    assert!(state.quick_look_open);
}

#[test]
fn item_context_menu_opens_at_mouse_position_and_selects_target() {
    let mut state = AppState::default();
    state.active_pane = 0;
    state.mouse_position = Some(iced::Point::new(42.0, 84.0));
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![
            local_entry("/tmp/alpha.txt", false),
            local_entry("/tmp/beta.txt", false),
        ];
    }

    let _ = update(
        &mut state,
        Message::OpenItemContextMenu { pane: 0, index: 1 },
    );

    let menu = state.context_menu.as_ref().expect("context menu");
    assert_eq!(menu.target_name, "beta.txt");
    assert_eq!(menu.position, iced::Point::new(42.0, 84.0));
    assert!(matches!(
        menu.kind,
        crate::state::ContextMenuKind::Item { pane: 0, index: 1 }
    ));
    assert_eq!(state.pane(0).selected_indices, [1].into_iter().collect());
}

#[test]
fn item_context_menu_rename_uses_menu_target_and_closes() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![
            local_entry("/tmp/alpha.txt", false),
            local_entry("/tmp/beta.txt", false),
        ];
    }
    let _ = update(
        &mut state,
        Message::OpenItemContextMenu { pane: 0, index: 1 },
    );

    let _ = update(&mut state, Message::ItemActionRename);

    assert!(state.context_menu.is_none());
    assert_eq!(
        state
            .pane(0)
            .inline_rename
            .as_ref()
            .map(|rename| rename.original_name.as_str()),
        Some("beta.txt")
    );
}

#[test]
fn sidebar_context_menu_opens_at_mouse_position_and_marks_removable() {
    let mut state = AppState::default();
    state.mouse_position = Some(iced::Point::new(12.0, 34.0));
    state.sidebar_groups = vec![SidebarGroup {
        name: "Favorites".to_string(),
        collapsed: false,
        kind: crate::state::SidebarGroupKind::Favorites,
        items: vec![SidebarItem {
            name: "Projects".to_string(),
            path: "/work/projects".to_string(),
            badge: "*".to_string(),
            badge_color: [0.2, 0.3, 0.4, 1.0],
            ejectable: false,
        }],
    }];

    let _ = update(
        &mut state,
        Message::OpenSidebarContextMenu { group: 0, item: 0 },
    );

    let menu = state.context_menu.as_ref().expect("context menu");
    assert_eq!(menu.target_name, "Projects");
    assert_eq!(menu.position, iced::Point::new(12.0, 34.0));
    assert!(matches!(
        menu.kind,
        crate::state::ContextMenuKind::SidebarItem {
            group: 0,
            item: 0,
            removable: true,
        }
    ));
}

#[test]
fn sidebar_context_open_navigates_menu_target_and_closes() {
    let mut state = AppState::default();
    state.active_pane = 1;
    state.sidebar_groups = vec![SidebarGroup {
        name: "Places".to_string(),
        collapsed: false,
        kind: crate::state::SidebarGroupKind::Places,
        items: vec![SidebarItem {
            name: "Archive".to_string(),
            path: "/remote/archive".to_string(),
            badge: "A".to_string(),
            badge_color: [0.4, 0.5, 0.6, 1.0],
            ejectable: false,
        }],
    }];
    state.context_menu = Some(crate::state::ContextMenuState {
        kind: crate::state::ContextMenuKind::SidebarItem {
            group: 0,
            item: 0,
            removable: false,
        },
        target_name: "Archive".to_string(),
        position: iced::Point::ORIGIN,
    });

    let _ = update(&mut state, Message::SidebarContextOpen);

    assert!(state.context_menu.is_none());
    assert_eq!(state.pane(1).current_path, "/remote/archive");
}

#[test]
fn tab_context_menu_records_available_actions_for_target_tab() {
    let mut state = AppState::default();
    state.mouse_position = Some(iced::Point::new(88.0, 16.0));
    state.pane_mut(0).current_path = "/tmp/alpha".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/beta".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/gamma".to_string();

    let _ = update(&mut state, Message::OpenTabContextMenu { pane: 0, tab: 1 });

    let menu = state.context_menu.as_ref().expect("context menu");
    assert_eq!(menu.target_name, "beta");
    assert_eq!(menu.position, iced::Point::new(88.0, 16.0));
    assert!(matches!(
        menu.kind,
        crate::state::ContextMenuKind::Tab {
            pane: 0,
            tab: 1,
            can_close: true,
            can_move_left: true,
            can_move_right: true,
        }
    ));
}

#[test]
fn tab_context_action_closes_menu_before_forwarding() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/alpha".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/beta".to_string();
    state.context_menu = Some(crate::state::ContextMenuState {
        kind: crate::state::ContextMenuKind::Tab {
            pane: 0,
            tab: 0,
            can_close: true,
            can_move_left: false,
            can_move_right: true,
        },
        target_name: "alpha".to_string(),
        position: iced::Point::ORIGIN,
    });

    let _ = update(
        &mut state,
        crate::messages::TabMessage::Duplicate { pane: 0, tab: 0 }.into(),
    );

    assert!(state.context_menu.is_none());
    assert_eq!(state.pane_tabs(0).tabs().len(), 3);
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
fn shortcut_recording_updates_overrides_from_keypress() {
    let mut state = AppState::default();
    let _ = update(&mut state, SettingsMessage::Open.into());
    let _ = update(
        &mut state,
        SettingsMessage::BeginShortcutRecording("copy".to_string()).into(),
    );

    let _ = update(
        &mut state,
        Message::KeyPressed(
            iced::keyboard::Key::Character("y".into()),
            iced::keyboard::Modifiers::SHIFT,
        ),
    );

    assert!(state.shortcut_recording_action.is_none());
    assert_eq!(state.shortcut_overrides.len(), 1);
    assert_eq!(state.shortcut_overrides[0].action, "copy");
    assert_eq!(state.shortcut_overrides[0].combo, "Shift+Y");
}

#[test]
fn locale_choice_updates_translations_immediately() {
    let mut state = AppState::default();

    let _ = update(
        &mut state,
        SettingsMessage::SetLocaleChoice(crate::config::LocaleChoice::Japanese).into(),
    );
    assert_ne!(crate::i18n::tr("settings-title"), "Settings");

    let _ = update(
        &mut state,
        SettingsMessage::SetLocaleChoice(crate::config::LocaleChoice::English).into(),
    );
    assert_eq!(crate::i18n::tr("settings-title"), "Settings");
}

#[test]
fn map_tile_fetch_setting_updates_state_and_dialog() {
    let mut state = AppState::default();
    let _ = update(&mut state, SettingsMessage::Open.into());

    let _ = update(
        &mut state,
        SettingsMessage::SetMapTileFetchEnabled(true).into(),
    );

    assert!(state.map_tile_fetch_enabled);
    match &state.active_dialog {
        Some(crate::state::DialogState::Settings {
            map_tile_fetch_enabled,
            ..
        }) => assert!(*map_tile_fetch_enabled),
        _ => panic!("settings dialog should be open"),
    }
}

#[test]
fn notification_timeout_setting_updates_state_and_dialog() {
    let mut state = AppState::default();
    let _ = update(&mut state, SettingsMessage::Open.into());

    let _ = update(
        &mut state,
        SettingsMessage::SetNotificationTimeoutInput("12".to_string()).into(),
    );

    assert_eq!(state.notification_timeout_secs, 12);
    match &state.active_dialog {
        Some(crate::state::DialogState::Settings {
            notification_timeout_input,
            ..
        }) => assert_eq!(notification_timeout_input, "12"),
        _ => panic!("settings dialog should be open"),
    }
}

#[test]
fn invalid_notification_timeout_input_keeps_existing_setting() {
    let mut state = AppState::default();
    state.notification_timeout_secs = 7;
    let _ = update(&mut state, SettingsMessage::Open.into());

    let _ = update(
        &mut state,
        SettingsMessage::SetNotificationTimeoutInput("999".to_string()).into(),
    );

    assert_eq!(state.notification_timeout_secs, 7);
    match &state.active_dialog {
        Some(crate::state::DialogState::Settings {
            notification_timeout_input,
            ..
        }) => assert_eq!(notification_timeout_input, "999"),
        _ => panic!("settings dialog should be open"),
    }
}

#[test]
fn smb_native_connection_fields_update_dialog_form() {
    let mut state = AppState::default();
    let _ = update(&mut state, SettingsMessage::Open.into());

    let _ = update(
        &mut state,
        crate::messages::ConnectionMessage::NetworkSmbPortChanged("1445".to_string()).into(),
    );
    let _ = update(
        &mut state,
        crate::messages::ConnectionMessage::NetworkSmbDomainChanged("WORKGROUP".to_string()).into(),
    );
    let _ = update(
        &mut state,
        crate::messages::ConnectionMessage::NetworkSmbPasswordChanged("secret".to_string()).into(),
    );

    match &state.active_dialog {
        Some(crate::state::DialogState::Settings { network_form, .. }) => {
            assert_eq!(network_form.smb_port_input, "1445");
            assert_eq!(network_form.smb_domain, "WORKGROUP");
            assert_eq!(network_form.smb_password, "secret");
        }
        _ => panic!("settings dialog should be open"),
    }
}

#[test]
fn invalid_smb_port_blocks_network_connect() {
    let mut state = AppState::default();
    state.active_dialog = Some(crate::state::DialogState::ConnectNetwork {
        form: crate::state::NetworkConnectFormState {
            server: "nas.local".to_string(),
            share_path: "photo".to_string(),
            smb_port_input: "0".to_string(),
            ..crate::state::NetworkConnectFormState::default()
        },
    });

    let _ = update(
        &mut state,
        crate::messages::ConnectionMessage::PerformConnectNetwork.into(),
    );

    match &state.active_dialog {
        Some(crate::state::DialogState::ConnectNetwork { form }) => {
            assert!(form.error_message.is_some());
        }
        _ => panic!("network dialog should remain open"),
    }
}

#[test]
fn incomplete_smb_credentials_block_network_connect() {
    let mut state = AppState::default();
    state.active_dialog = Some(crate::state::DialogState::ConnectNetwork {
        form: crate::state::NetworkConnectFormState {
            server: "nas.local".to_string(),
            share_path: "photo".to_string(),
            username: "iris".to_string(),
            ..crate::state::NetworkConnectFormState::default()
        },
    });

    let _ = update(
        &mut state,
        crate::messages::ConnectionMessage::PerformConnectNetwork.into(),
    );

    match &state.active_dialog {
        Some(crate::state::DialogState::ConnectNetwork { form }) => {
            assert!(form.error_message.is_some());
        }
        _ => panic!("network dialog should remain open"),
    }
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

#[test]
fn sidebar_drop_reorders_items_and_groups_into_user_groups_only() {
    fn sidebar_item(path: &str) -> SidebarItem {
        SidebarItem {
            name: path.to_string(),
            path: path.to_string(),
            badge: "*".to_string(),
            badge_color: [0.5, 0.5, 0.5, 1.0],
            ejectable: false,
        }
    }
    fn sidebar_group(kind: crate::state::SidebarGroupKind, paths: &[&str]) -> SidebarGroup {
        let mut group = SidebarGroup::new(kind);
        group.items = paths.iter().map(|path| sidebar_item(path)).collect();
        group
    }
    fn sidebar_paths(state: &AppState) -> Vec<Vec<String>> {
        state
            .sidebar_groups
            .iter()
            .map(|group| group.items.iter().map(|item| item.path.clone()).collect())
            .collect()
    }

    // An item dropped inside its own group moves to the requested position.
    let mut state = AppState::default();
    state.sidebar_groups = vec![sidebar_group(
        crate::state::SidebarGroupKind::Custom,
        &["/a", "/b", "/c"],
    )];
    state.sidebar_dragging_item = Some((0, 0));
    state.sidebar_drop_target = Some(crate::state::SidebarDropTarget::ItemPosition {
        group: 0,
        position: 2,
    });
    let _ = update(&mut state, Message::Sidebar(SidebarMessage::Drop));
    assert_eq!(sidebar_paths(&state), vec![vec!["/b", "/c", "/a"]]);

    // An item dropped on another user group moves into it.
    let mut state = AppState::default();
    state.sidebar_groups = vec![
        sidebar_group(crate::state::SidebarGroupKind::Custom, &["/a"]),
        sidebar_group(crate::state::SidebarGroupKind::Custom, &["/x"]),
    ];
    state.sidebar_dragging_item = Some((0, 0));
    state.sidebar_drop_target = Some(crate::state::SidebarDropTarget::ItemPosition {
        group: 1,
        position: 0,
    });
    let _ = update(&mut state, Message::Sidebar(SidebarMessage::Drop));
    assert_eq!(
        sidebar_paths(&state),
        vec![
            Vec::<String>::new(),
            vec!["/a".to_string(), "/x".to_string()]
        ]
    );

    // A system group is not a drop target.
    let mut state = AppState::default();
    state.sidebar_groups = vec![
        sidebar_group(crate::state::SidebarGroupKind::Custom, &["/a"]),
        sidebar_group(crate::state::SidebarGroupKind::Places, &["/home"]),
    ];
    state.sidebar_dragging_item = Some((0, 0));
    state.sidebar_drop_target = Some(crate::state::SidebarDropTarget::ItemPosition {
        group: 1,
        position: 0,
    });
    let _ = update(&mut state, Message::Sidebar(SidebarMessage::Drop));
    assert_eq!(
        sidebar_paths(&state),
        vec![vec!["/a".to_string()], vec!["/home".to_string()]]
    );
    assert!(state.sidebar_drop_target.is_none());

    // A group dropped before an earlier group moves ahead of it.
    let mut state = AppState::default();
    state.sidebar_groups = vec![
        sidebar_group(crate::state::SidebarGroupKind::Custom, &[]),
        sidebar_group(crate::state::SidebarGroupKind::Favorites, &[]),
        sidebar_group(crate::state::SidebarGroupKind::Custom, &[]),
    ];
    state.sidebar_dragging_group = Some(2);
    state.sidebar_drop_target = Some(crate::state::SidebarDropTarget::BeforeGroup(0));
    let _ = update(&mut state, Message::Sidebar(SidebarMessage::Drop));
    assert_eq!(
        state
            .sidebar_groups
            .iter()
            .map(|group| group.kind)
            .collect::<Vec<_>>(),
        vec![
            crate::state::SidebarGroupKind::Custom,
            crate::state::SidebarGroupKind::Custom,
            crate::state::SidebarGroupKind::Favorites,
        ]
    );
}
