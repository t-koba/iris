use super::*;

#[test]
fn canceled_thumbnail_completion_cannot_clear_a_replacement() {
    let mut state = AppState::default();
    let entry = local_entry("/tmp/photo.jpg", false);
    let key = ThumbnailCacheKey::from_entry(&entry);
    let old = crate::state::ThumbnailJob::new("local".into());
    let token = old.token.clone();
    state.thumbnail_inflight.insert(key.clone(), old);
    crate::update::thumbnail::stop_thumbnail_work(&mut state);
    assert!(token.is_cancelled());
    state
        .thumbnail_inflight
        .insert(key.clone(), crate::state::ThumbnailJob::new("local".into()));
    let _ = update(
        &mut state,
        Message::ThumbnailFinished(
            key.clone(),
            token,
            crate::messages::ThumbnailTaskOutcome::Failed,
        ),
    );
    assert!(state.thumbnail_inflight.contains_key(&key));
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

#[tokio::test]
async fn folder_totals_follow_nested_selection_and_ignore_late_results() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested").join("photos");
    let sibling = root.path().join("photos");
    std::fs::create_dir_all(nested.join("album")).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(nested.join("photo.jpg"), b"abc").unwrap();
    let mut state = AppState::default();
    let pane = state.active_pane_mut();
    pane.current_path = root.path().to_str().unwrap().to_owned();
    pane.replace_entries(vec![
        local_entry(nested.to_str().unwrap(), true),
        local_entry(sibling.to_str().unwrap(), true),
    ]);
    pane.select_single(0);
    let mut messages = collect_task_messages(refresh_preview_for_selection(&mut state)).await;
    let loaded = messages.pop().unwrap();
    let _ = update(&mut state, loaded.clone());
    let totals = state.focused_folder_stats.as_ref().unwrap();
    assert_eq!(
        (totals.file_count, totals.dir_count, totals.total_size),
        (1, 1, 3)
    );
    state.active_pane_mut().select_single(1);
    std::fs::remove_dir(sibling).unwrap();
    let pending = refresh_preview_for_selection(&mut state);
    let _ = update(&mut state, loaded);
    assert!(state.focused_folder_stats.is_none());
    for message in collect_task_messages(pending).await {
        let _ = update(&mut state, message);
    }
    assert!(state.focused_folder_stats.is_none());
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
    let old_load = update(&mut state, Message::PreviewDebounced(old_version));
    let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(1)));
    let version = state.preview_request_version;
    assert_ne!(version, old_version);
    assert!(
        collect_task_messages(old_load).await.is_empty(),
        "obsolete load still produced a result"
    );
    assert_eq!(state.preview_target_key.as_ref(), Some(&second_key));

    // The version and full key independently guard completion.
    for (version, key) in [(old_version, second_key.clone()), (version, first_key)] {
        let _ = update(&mut state, Message::PreviewLoaded(version, key, None));
        assert!(state.preview_loading);
        assert!(!state.preview_failed);
    }

    // A partial image keeps the same request loading until the final result.
    let _ = update(
        &mut state,
        Message::PreviewImageLoaded(version, second_key.clone(), Some(second_thumb.clone())),
    );
    assert!(state.preview_loading);
    assert!(matches!(state.preview_data,
        Some(crate::state::PreviewData::Image { handle: Some(ref handle), .. }) if handle == &second_thumb
    ));
    let _ = update(
        &mut state,
        Message::PreviewImageLoaded(old_version, second_key.clone(), None),
    );
    assert!(matches!(state.preview_data,
        Some(crate::state::PreviewData::Image { handle: Some(ref handle), .. }) if handle == &second_thumb
    ));

    let _ = update(
        &mut state,
        Message::PreviewVideoLoaded(version, second_key.clone(), Some(second_thumb.clone())),
    );
    assert!(state.preview_loading);
    assert!(matches!(state.preview_data,
        Some(crate::state::PreviewData::Video { thumbnail: Some(ref handle), duration_secs: None }) if handle == &second_thumb
    ));
    let _ = update(
        &mut state,
        Message::PreviewPdfLoaded(version, second_key.clone(), Some(second_thumb.clone())),
    );
    assert!(matches!(state.preview_data,
        Some(crate::state::PreviewData::Pdf { thumbnail: Some(ref handle), page_count: None }) if handle == &second_thumb
    ));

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
