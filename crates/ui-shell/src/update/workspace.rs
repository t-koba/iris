use super::*;
use fluent_bundle::FluentArgs;

fn restore_window_task(config: &LayoutConfig, restore_position: bool) -> Task<Message> {
    let width = config.window_width.clamp(640.0, 7680.0);
    let height = config.window_height.clamp(480.0, 4320.0);
    let position = config
        .window_x
        .zip(config.window_y)
        .filter(|_| restore_position)
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .map(|(x, y)| iced::Point::new(x.clamp(-20_000.0, 20_000.0), y.clamp(-20_000.0, 20_000.0)));

    window::latest().then(move |window_id| {
        let Some(window_id) = window_id else {
            return Task::none();
        };
        let resize = window::resize(window_id, iced::Size::new(width, height));
        if let Some(position) = position {
            Task::batch([resize, window::move_to(window_id, position)])
        } else {
            resize
        }
    })
}

fn save_layout_config_now(state: &mut AppState) -> Task<Message> {
    state.last_config_save = Some(std::time::Instant::now());
    Task::perform(
        crate::config::save_config(layout_config_snapshot(state)),
        Message::LayoutConfigSaved,
    )
}

pub(super) fn layout_config_snapshot(state: &AppState) -> LayoutConfig {
    LayoutConfig {
        sidebar_width: state.sidebar_width,
        right_panel_width: state.right_panel_width,
        preview_panel_height: state.preview_panel_height,
        window_width: state.window_width,
        window_height: state.window_height,
        window_x: state.window_x,
        window_y: state.window_y,
        preview_position: state.preview_position,
        dual_pane_enabled: state.dual_pane_enabled,
        pane_split_ratio: state.pane_split_ratio,
        sidebar_visible: state.sidebar_visible,
        preview_panel_visible: state.preview_panel_visible,
        properties_panel_visible: state.properties_panel_visible,
        show_hidden_files: state.show_hidden_files,
        cache_encryption_policy: state.cache_encryption_policy,
        thumbnail_cache_limit_bytes: state.thumbnail_cache_limit_bytes,
        memory_budget_limit_bytes: state.memory_budget_limit_bytes,
        map_tile_fetch_enabled: state.map_tile_fetch_enabled,
        theme: state.theme_choice,
        locale: state.locale.clone(),
        shortcut_overrides: state.shortcut_overrides.clone(),
        remote_copy_undo_enabled: state.remote_copy_undo_enabled,
        notification_timeout_secs: state.notification_timeout_secs,
        pdf_text_search: state.pdf_text_search,
        batch_rename_max_padding: state.batch_rename_max_padding,
        direct_thumbnail: state.direct_thumbnail,
        list_columns: state.pane(0).list_columns.clone(),
        secondary_list_columns: state.pane(1).list_columns.clone(),
        properties_split_ratio: state.properties_split_ratio,
        properties_position: state.properties_position,
        tabs: state.pane_tab_configs(),
        sidebar_groups: state
            .sidebar_groups
            .iter()
            .map(|group| crate::config::SidebarGroupConfig {
                name: group.name.clone(),
                collapsed: group.collapsed,
                items: if group.is_system() {
                    Vec::new()
                } else {
                    group
                        .items
                        .iter()
                        .map(|item| crate::config::SidebarItemConfig {
                            name: item.name.clone(),
                            path: item.path.clone(),
                            badge: item.badge.clone(),
                            badge_color: item.badge_color,
                            ejectable: item.ejectable,
                        })
                        .collect()
                },
                kind: group.kind,
            })
            .collect(),
        saved_sftp_locations: state.saved_sftp_locations.clone(),
        remote_transport_mappings: Vec::new(),
        remote_transport_secret_warnings: Vec::new(),
        quarantined_files: Vec::new(),
    }
}

/// After the preview or properties panel was shown or hidden: reload what it shows and save it.
fn right_panel_visibility_changed(state: &mut AppState) -> Task<Message> {
    state.responsive_right_panel_dismissed = false;
    clear_preview_state(state);
    let preview_task = if state.preview_panel_visible || state.properties_panel_visible {
        refresh_preview_for_selection(state)
    } else {
        Task::none()
    };
    Task::batch([preview_task, Task::done(Message::SaveLayoutConfig)])
}

fn close_quick_look(state: &mut AppState) -> Task<Message> {
    if !state.quick_look_open {
        return Task::none();
    }
    state.quick_look_open = false;

    if state.preview_panel_visible {
        return Task::none();
    }

    clear_preview_state(state);
    if state.properties_panel_visible {
        refresh_preview_for_selection(state)
    } else {
        Task::none()
    }
}

fn select_next_quick_look_item(state: &mut AppState) -> Task<Message> {
    if !state.quick_look_open {
        return Task::none();
    }
    state.active_pane_mut().move_focus_by(1);
    state.active_pane_mut().select_focused();
    refresh_preview_for_selection(state)
}

fn select_previous_quick_look_item(state: &mut AppState) -> Task<Message> {
    if !state.quick_look_open {
        return Task::none();
    }
    state.active_pane_mut().move_focus_by(-1);
    state.active_pane_mut().select_focused();
    refresh_preview_for_selection(state)
}

fn open_command_palette(state: &mut AppState) -> Task<Message> {
    state.command_palette_open = true;
    state.command_palette_query.clear();
    state.command_palette_selected = 0;
    iced::widget::operation::focus(crate::app::ids::command_palette_input_id())
}

fn close_command_palette(state: &mut AppState) {
    state.pattern_prompt = None;
    state.command_palette_open = false;
    state.command_palette_query.clear();
    state.command_palette_selected = 0;
}

fn move_command_palette_selection(state: &mut AppState, delta: isize) {
    let len = crate::commands::command_palette_results(state)
        .len()
        .min(crate::commands::COMMAND_PALETTE_VISIBLE_LIMIT);
    if len == 0 {
        state.command_palette_selected = 0;
        return;
    }

    let current = state.command_palette_selected.min(len - 1);
    state.command_palette_selected = if delta.is_negative() {
        current.checked_sub(delta.unsigned_abs()).unwrap_or(len - 1)
    } else {
        (current + delta as usize) % len
    };
}

fn execute_command_palette_index(state: &mut AppState, index: usize) -> Task<Message> {
    let results = crate::commands::command_palette_results(state);
    let visible_len = results
        .len()
        .min(crate::commands::COMMAND_PALETTE_VISIBLE_LIMIT);
    if visible_len == 0 {
        return Task::none();
    }

    let index = index.min(visible_len - 1);
    let Some(command) = results.into_iter().take(visible_len).nth(index) else {
        return Task::none();
    };
    close_command_palette(state);
    update(state, command.message)
}

pub fn handle(state: &mut AppState, message: Message) -> Task<Message> {
    match message {
        Message::TogglePreviewPanel => {
            state.preview_panel_visible = !state.preview_panel_visible;
            return right_panel_visibility_changed(state);
        }
        Message::ToggleQuickLook => {
            if state.quick_look_open {
                return close_quick_look(state);
            }
            let had_visual_preview = state.preview_panel_visible;
            state.quick_look_open = true;
            if !had_visual_preview {
                // Properties-only loads carry no image handle; a new visual request
                // must not reuse their path-and-stamp match.
                clear_preview_state(state);
            }
            return refresh_preview_for_selection(state);
        }
        Message::CloseQuickLook => {
            return close_quick_look(state);
        }
        Message::QuickLookSelectNext => {
            return select_next_quick_look_item(state);
        }
        Message::QuickLookSelectPrevious => {
            return select_previous_quick_look_item(state);
        }
        Message::OpenPatternPrompt => {
            state.pattern_prompt = Some(crate::state::PatternPrompt {
                tab: state.pane_tabs(state.active_pane).active_tab_identity(),
                folder: state.active_pane().directory_target(),
                error: None,
            });
            return open_command_palette(state);
        }
        Message::OpenCommandPalette => {
            state.pattern_prompt = None;
            return open_command_palette(state);
        }
        Message::CloseCommandPalette => {
            close_command_palette(state);
        }
        Message::CommandPaletteInputChanged(value) => {
            if let Some(prompt) = &mut state.pattern_prompt {
                prompt.error = None;
            }
            state.command_palette_query = value;
            state.command_palette_selected = 0;
        }
        Message::CommandPaletteMoveNext => {
            move_command_palette_selection(state, 1);
        }
        Message::CommandPaletteMovePrevious => {
            move_command_palette_selection(state, -1);
        }
        Message::ExecuteCommandPaletteSelection => {
            if let Some(mut prompt) = state.pattern_prompt.take() {
                let pane = state.active_pane;
                let result = if std::sync::Arc::ptr_eq(
                    &prompt.tab,
                    &state.pane_tabs(pane).active_tab_identity(),
                ) && prompt.folder == state.active_pane().directory_target()
                {
                    let pattern = state.command_palette_query.clone();
                    state.active_pane_mut().select_by_pattern(&pattern)
                } else {
                    Err("pattern-folder-changed")
                };
                if let Err(error) = result {
                    prompt.error = Some(error);
                    state.pattern_prompt = Some(prompt);
                    return Task::none();
                }
                close_command_palette(state);
                return super::pane::refresh_preview_and_reveal(state, pane);
            }
            return execute_command_palette_index(state, state.command_palette_selected);
        }
        Message::ExecuteCommandPaletteIndex(index) => {
            return execute_command_palette_index(state, index);
        }
        Message::TogglePropertiesPanel => {
            state.properties_panel_visible = !state.properties_panel_visible;
            return right_panel_visibility_changed(state);
        }
        Message::DismissResponsiveSidebar => {
            state.responsive_sidebar_dismissed = true;
            state.move_inspection.hide();
        }
        Message::DismissResponsiveRightPanel => {
            state.responsive_right_panel_dismissed = true;
        }
        Message::PreviewDebounced(version) => {
            return preview::start_preview_load(state, version);
        }
        Message::PreviewLoaded(version, key, data) => {
            if state.preview_request_version == version
                && state.preview_target_key.as_ref() == Some(&key)
            {
                state.preview_task = None;
                state.preview_loading = false;
                state.preview_failed = data.is_none();
                state.preview_data = data;
            }
        }
        Message::PreviewImageLoaded(version, key, handle) => {
            // The same task still owes the final result; keep loading.
            if state.preview_request_version == version
                && state.preview_target_key.as_ref() == Some(&key)
                && state.preview_loading
            {
                match &mut state.preview_data {
                    Some(crate::state::PreviewData::Image {
                        handle: current, ..
                    }) => {
                        *current = handle;
                    }
                    _ => {
                        state.preview_data = Some(crate::state::PreviewData::Image {
                            handle,
                            width: None,
                            height: None,
                            media: Default::default(),
                            exif_data: Vec::new(),
                        });
                    }
                }
            }
        }
        Message::PreviewVideoLoaded(version, key, thumbnail) => {
            if state.preview_request_version == version
                && state.preview_target_key.as_ref() == Some(&key)
                && state.preview_loading
            {
                match &mut state.preview_data {
                    Some(crate::state::PreviewData::Video {
                        thumbnail: current, ..
                    }) => *current = thumbnail,
                    _ => {
                        state.preview_data = Some(crate::state::PreviewData::Video {
                            thumbnail,
                            duration_secs: None,
                        });
                    }
                }
            }
        }
        Message::PreviewPdfLoaded(version, key, thumbnail) => {
            if state.preview_request_version == version
                && state.preview_target_key.as_ref() == Some(&key)
                && state.preview_loading
            {
                match &mut state.preview_data {
                    Some(crate::state::PreviewData::Pdf {
                        thumbnail: current, ..
                    }) => *current = thumbnail,
                    _ => {
                        state.preview_data = Some(crate::state::PreviewData::Pdf {
                            thumbnail,
                            page_count: None,
                        });
                    }
                }
            }
        }
        Message::DismissNotification(id) => {
            state.remove_notification(id);
        }
        Message::PruneExpiredNotifications => {
            state.remove_expired_notifications();
        }
        Message::MemoryBudgetPressure(bytes) => {
            thumbnail::trim_thumbnail_cache_for_memory_request(state, bytes);
        }
        Message::NotificationChoice(id, action) => {
            use crate::state::NotificationAction;
            if !state
                .notifications
                .iter()
                .any(|n| n.id == id && n.actions.contains(&action))
            {
                return Task::none();
            }
            return match action {
                NotificationAction::Retry(job_id) => {
                    jobs::handle(state, crate::messages::JobMessage::Retry(job_id))
                }
                NotificationAction::SkipAndContinue(job_id) => {
                    resolve_failed_items(state, &job_id, false)
                }
                NotificationAction::AbortAll(job_id) => cancel_job_state(state, &job_id),
                NotificationAction::Dismiss => Task::none(),
            };
        }
        Message::SetPreviewPosition(position) => {
            state.preview_position = position;
            if let Some(DialogState::Settings {
                preview_position: current,
                ..
            }) = &mut state.active_dialog
            {
                *current = position;
            }
            return Task::done(Message::SaveLayoutConfig);
        }
        Message::SetPropertiesPosition(position) => {
            state.properties_position = position;
            if let Some(DialogState::Settings {
                properties_position,
                ..
            }) = &mut state.active_dialog
            {
                *properties_position = position;
            }
            return Task::done(Message::SaveLayoutConfig);
        }
        Message::FolderStatsLoaded(request, stats) => {
            if state
                .folder_scan
                .as_ref()
                .is_some_and(|current| request.ptr_eq(&std::sync::Arc::downgrade(current)))
            {
                state.focused_folder_stats = stats;
                if state.focused_folder_stats.is_none() {
                    state.folder_scan = None;
                }
            }
        }
        Message::ToggleDualPane => {
            state.dual_pane_enabled = !state.dual_pane_enabled;
            if state.dual_pane_enabled && state.pane(1).current_path.is_empty() {
                let target = state.pane(0).directory_target();
                return Task::batch([
                    navigate_to_target(state, 1, target),
                    Task::done(Message::SaveLayoutConfig),
                ]);
            }
            if !state.dual_pane_enabled {
                state.active_pane = 0;
            }
            return Task::done(Message::SaveLayoutConfig);
        }
        Message::SetActivePane(pane) => {
            state.active_pane = pane;
        }
        Message::CopyToOtherPane | Message::MoveToOtherPane => {
            let is_move = matches!(message, Message::MoveToOtherPane);
            let other_pane = if state.active_pane == 0 { 1 } else { 0 };
            let source_pane = state.active_pane;
            let (source_entries, source_indices) = (
                &state.pane(source_pane).entries,
                &state.pane(source_pane).selected_indices,
            );
            let destination_path = &state.pane(other_pane).current_path;

            if destination_path.is_empty() || source_indices.is_empty() {
                return Task::none();
            }

            let sources: Vec<ObjectRef> = source_indices
                .iter()
                .filter_map(|&index| {
                    source_entries
                        .get(index as usize)
                        .map(|entry| entry.object_ref.clone())
                })
                .collect();

            if sources.is_empty() {
                return Task::none();
            }

            let items = match pending_transfer_items(sources, Path::new(destination_path)) {
                Ok(items) => items,
                Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
            };
            return start_pending_file_operation(state, items, is_move);
        }
        Message::SaveLayoutConfig => {
            state.config_save_generation = state.config_save_generation.wrapping_add(1);
            let generation = state.config_save_generation;
            return Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    generation
                },
                Message::FlushLayoutConfig,
            );
        }
        Message::FlushLayoutConfig(generation) => {
            if generation != u64::MAX && generation != state.config_save_generation {
                return Task::none();
            }
            state.config_save_generation = state.config_save_generation.wrapping_add(1);
            return save_layout_config_now(state);
        }
        Message::LayoutConfigLoaded(config) => {
            let first_load = !state.layout_restored;
            state.layout_restored = true;
            // A window opened for a folder starts there and lets the OS place it, instead of
            // covering the first window with the saved position and tabs.
            let window_task = if first_load {
                restore_window_task(&config, !state.launched_with_path)
            } else {
                Task::none()
            };
            state.sidebar_width = config.sidebar_width;
            state.right_panel_width = config.right_panel_width;
            state.preview_panel_height = config.preview_panel_height;
            if first_load {
                state.window_width = config.window_width;
                state.window_height = config.window_height;
                state.window_x = config.window_x;
                state.window_y = config.window_y;
            }
            state.preview_position = config.preview_position;
            state.dual_pane_enabled = config.dual_pane_enabled;
            state.pane_split_ratio = config.pane_split_ratio;
            if !config.sidebar_visible {
                state.move_inspection.hide();
            }
            state.sidebar_visible = config.sidebar_visible;
            state.preview_panel_visible = config.preview_panel_visible;
            state.properties_panel_visible = config.properties_panel_visible;
            let hidden_files_changed = state.show_hidden_files != config.show_hidden_files;
            state.show_hidden_files = config.show_hidden_files;
            state.cache_encryption_policy = config.cache_encryption_policy;
            state.thumbnail_cache_limit_bytes = config.thumbnail_cache_limit_bytes;
            state.memory_budget_limit_bytes = config.memory_budget_limit_bytes;
            iris_core_domain::memory_budget::MemoryBudget::global()
                .set_cap_bytes(config.memory_budget_limit_bytes);
            state.map_tile_fetch_enabled = config.map_tile_fetch_enabled;
            state.theme_choice = config.theme;
            state.locale = config.locale;
            state.shortcut_overrides = config.shortcut_overrides;
            state.remote_copy_undo_enabled = config.remote_copy_undo_enabled;
            state.notification_timeout_secs = config.notification_timeout_secs;
            state.pdf_text_search = config.pdf_text_search;
            state.batch_rename_max_padding = config.batch_rename_max_padding;
            state.direct_thumbnail = config.direct_thumbnail;
            app_runtime().set_direct_thumbnail_limits(config.direct_thumbnail);
            state.refresh_notification_expirations();
            app_runtime().set_ui_locale(state.locale.as_deref());
            trim_thumbnail_cache_to_limits(state);
            thumbnail::trim_thumbnail_cache_to_memory_budget(state);
            app_runtime().set_cache_encryption_policy(config.cache_encryption_policy);
            let restored_tabs =
                first_load && !state.launched_with_path && state.restore_pane_tabs(&config.tabs);
            {
                let primary = state.pane_mut(0);
                primary.list_columns = config.list_columns.clone();
            }
            {
                let secondary = state.pane_mut(1);
                secondary.list_columns = config.secondary_list_columns.clone();
            }
            state.properties_split_ratio = config.properties_split_ratio;
            state.properties_position = config.properties_position;
            if !config.sidebar_groups.is_empty() {
                restore_sidebar_groups(state, &config.sidebar_groups);
            }
            let sftp_task =
                super::connections::reload_saved_sftp_locations(state, config.saved_sftp_locations);
            if !state.mapping_busy {
                super::remote_transport::apply_mappings(
                    state,
                    (
                        config.remote_transport_mappings,
                        config.remote_transport_secret_warnings,
                    ),
                );
            }
            if !config.quarantined_files.is_empty() {
                let mut args = FluentArgs::new();
                args.set("files", config.quarantined_files.join(", "));
                state.add_notification(
                    NotificationSeverity::Warning,
                    tr("notification-config-reset-title"),
                    crate::i18n::tr_args("notification-config-reset-body", Some(&args)),
                    vec![crate::state::NotificationAction::Dismiss],
                );
            }
            clear_preview_state(state);
            let preview_task = if state.preview_panel_visible || state.properties_panel_visible {
                refresh_preview_for_selection(state)
            } else {
                Task::none()
            };
            let mut tasks = vec![preview_task, window_task, sftp_task];
            // Start-up listings were read before the saved hidden-files setting was known.
            if restored_tabs || hidden_files_changed {
                tasks.extend((0..2).map(|pane_idx| load_current_directory(state, pane_idx)));
            }
            return Task::batch(tasks);
        }
        Message::LayoutConfigSaved(Err(error)) => {
            tracing::warn!("failed to save layout config: {}", error);
        }
        _ => {}
    }

    Task::none()
}

/// System groups keep their live items and only take the saved collapsed state; the other groups
/// are replaced by the saved ones.
fn restore_sidebar_groups(state: &mut AppState, saved: &[crate::config::SidebarGroupConfig]) {
    state.sidebar_groups.retain(SidebarGroup::is_system);
    for group in saved {
        let kind = group.kind;
        if kind.is_system() {
            if let Some(existing) = state
                .sidebar_groups
                .iter_mut()
                .find(|current| current.kind == kind)
            {
                existing.collapsed = group.collapsed;
            }
            continue;
        }
        state.sidebar_groups.push(SidebarGroup {
            name: group.name.clone(),
            collapsed: group.collapsed,
            items: group
                .items
                .iter()
                .map(|item| SidebarItem {
                    name: item.name.clone(),
                    path: item.path.clone(),
                    badge: item.badge.clone(),
                    badge_color: item.badge_color,
                    ejectable: item.ejectable,
                })
                .collect(),
            kind,
        });
    }
}

#[cfg(test)]
mod layout_reload_tests {
    use super::*;
    use crate::config::PaneTabConfig;

    fn config_with_tab(path: &str) -> LayoutConfig {
        LayoutConfig {
            tabs: vec![PaneTabConfig {
                pane: 0,
                path: path.to_string(),
                active: true,
            }],
            ..LayoutConfig::default()
        }
    }

    #[test]
    fn only_the_first_layout_load_restores_tabs() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/start".to_string();

        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(config_with_tab("/saved")),
        );
        assert_eq!(state.pane(0).current_path, "/saved");

        state.pane_mut(0).current_path = "/browsing".to_string();
        // Another window saved its layout and the file watcher reloaded it.
        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(config_with_tab("/other-window")),
        );
        assert_eq!(state.pane(0).current_path, "/browsing");
    }

    #[test]
    fn loaded_saved_sftp_locations_survive_layout_snapshots() {
        let mut state = AppState::default();
        let location = crate::config::SavedSftpLocation {
            id: "archive".into(),
            host: "files.example.test".into(),
            port: 22,
            username: "sample-user".into(),
            base_path: "/files".into(),
            auth: crate::remote_transport::SshAuthKind::Agent,
            identity_file: String::new(),
            credential_ref: None,
        };

        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(LayoutConfig {
                saved_sftp_locations: vec![location.clone()],
                ..LayoutConfig::default()
            }),
        );

        assert_eq!(
            layout_config_snapshot(&state).saved_sftp_locations,
            vec![location]
        );
    }

    #[test]
    fn reset_settings_files_are_reported_once() {
        let mut state = AppState::default();

        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(LayoutConfig {
                quarantined_files: vec!["settings.json".to_string()],
                ..LayoutConfig::default()
            }),
        );

        assert_eq!(state.notifications.len(), 1);
        assert!(state.notifications[0].message.contains("settings.json"));
    }

    #[test]
    fn a_window_opened_for_a_folder_keeps_it() {
        let mut state = AppState::default();
        state.launched_with_path = true;
        state.pane_mut(0).current_path = "/requested".to_string();

        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(config_with_tab("/saved")),
        );

        assert_eq!(state.pane(0).current_path, "/requested");
    }
}

#[cfg(test)]
mod sidebar_restore_tests {
    use super::*;
    use crate::config::SidebarGroupConfig;
    use crate::state::SidebarGroupKind;

    fn saved(name: &str, kind: SidebarGroupKind) -> SidebarGroupConfig {
        SidebarGroupConfig {
            name: name.to_string(),
            collapsed: true,
            items: Vec::new(),
            kind,
        }
    }

    #[test]
    fn restore_matches_system_groups_by_kind_whatever_the_saved_language() {
        crate::i18n::initialize(Some("ja"));
        let places_ja = tr("sidebar-group-places");
        let favorites_ja = tr("sidebar-group-favorites");
        crate::i18n::initialize(Some("en"));
        let mut state = AppState::default();
        state.sidebar_groups = vec![
            SidebarGroup::new(SidebarGroupKind::Places),
            SidebarGroup::new(SidebarGroupKind::Volumes),
        ];

        restore_sidebar_groups(
            &mut state,
            &[
                saved(&places_ja, SidebarGroupKind::Places),
                saved(&favorites_ja, SidebarGroupKind::Favorites),
                saved("Work", SidebarGroupKind::Custom),
                saved("Volumes", SidebarGroupKind::Volumes),
            ],
        );

        let kinds = state
            .sidebar_groups
            .iter()
            .map(|group| (group.kind, group.collapsed))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                (SidebarGroupKind::Places, true),
                (SidebarGroupKind::Volumes, true),
                (SidebarGroupKind::Favorites, true),
                (SidebarGroupKind::Custom, true),
            ]
        );
        crate::i18n::initialize(None);
    }
}
