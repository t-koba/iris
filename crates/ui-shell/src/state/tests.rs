use super::*;
use crate::test_support::tmp_entry;

use iris_core_domain::types::transfer::JobId;
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn system_theme_mode_mapping_is_explicit() {
    assert_eq!(
        theme_from_mode(iced::theme::Mode::Light),
        iced::Theme::Light
    );
    assert_eq!(theme_from_mode(iced::theme::Mode::Dark), iced::Theme::Dark);
    assert_eq!(theme_from_mode(iced::theme::Mode::None), iced::Theme::Dark);
}

#[test]
fn tab_layout_fingerprint_tracks_saved_tab_state_only() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/a".to_string();
    let initial = state.tab_layout_fingerprint();

    state.pane_mut(0).scroll_y = 120.0;
    state.show_hidden_files = true;
    assert_eq!(state.tab_layout_fingerprint(), initial);

    state.pane_mut(0).current_path = "/b".to_string();
    let navigated = state.tab_layout_fingerprint();
    assert_ne!(navigated, initial);

    state.open_tab(0);
    let opened = state.tab_layout_fingerprint();
    assert_ne!(opened, navigated);

    assert!(state.switch_tab(0, 0));
    assert_ne!(state.tab_layout_fingerprint(), opened);
}

#[test]
fn dismissible_notifications_expire_after_configured_timeout() {
    let mut state = AppState {
        notification_timeout_secs: 12,
        ..AppState::default()
    };

    state.add_notification(
        NotificationSeverity::Info,
        "Done".to_string(),
        String::new(),
        vec![NotificationAction::Dismiss],
    );

    let notification = &state.notifications[0];
    let expires_at = notification.expires_at.expect("expiration");
    assert!(expires_at > notification.created_at);
    assert!(expires_at.duration_since(notification.created_at) >= Duration::from_secs(12));
}

#[test]
fn action_notifications_do_not_expire() {
    let mut state = AppState::default();

    state.add_notification(
        NotificationSeverity::Error,
        "Conflict".to_string(),
        String::new(),
        vec![NotificationAction::Retry(JobId(1))],
    );

    assert!(state.notifications[0].expires_at.is_none());
}

#[test]
fn remove_expired_notifications_keeps_persistent_toasts() {
    let mut state = AppState::default();
    state.add_notification(
        NotificationSeverity::Info,
        "Old".to_string(),
        String::new(),
        vec![NotificationAction::Dismiss],
    );
    state.add_notification(
        NotificationSeverity::Error,
        "Needs input".to_string(),
        String::new(),
        vec![NotificationAction::AbortAll(JobId(2))],
    );
    state.notifications[0].expires_at = Some(Instant::now() - Duration::from_secs(1));

    state.remove_expired_notifications();

    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].title, "Needs input");
}

#[test]
fn tabs_open_next_to_active_and_inherit_display_state() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.current_path = "/tmp/source".to_string();
        pane.view_mode = ViewMode::Grid;
        pane.sort_key = SortKey::Size;
        pane.sort_order = SortOrder::Descending;
        pane.set_list_column_width(ListColumnKind::Size, 123.0);
        pane.set_list_column_width(ListColumnKind::Date, 234.0);
    }

    let tab_idx = state.open_tab(0);

    assert_eq!(tab_idx, 1);
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert_eq!(state.pane_tabs(0).tabs().len(), 2);
    assert_eq!(state.pane(0).current_path, "/tmp/source");
    assert_eq!(state.pane(0).view_mode, ViewMode::Grid);
    assert_eq!(state.pane(0).sort_key, SortKey::Size);
    assert_eq!(state.pane(0).sort_order, SortOrder::Descending);
    assert_eq!(state.pane(0).list_column_width(ListColumnKind::Size), 123.0);
    assert_eq!(state.pane(0).list_column_width(ListColumnKind::Date), 234.0);
    assert_eq!(
        state.pane(0).navigation_history,
        vec![DirectoryTarget::Path("/tmp/source".into())]
    );
}

#[test]
fn reentering_the_current_directory_keeps_one_history_stop() {
    let mut pane = PaneState::default();
    let home = DirectoryTarget::Path("/home".into());
    let documents = DirectoryTarget::Path("/home/documents".into());
    pane.push_to_history(home.clone());
    pane.push_to_history(documents.clone());
    pane.push_to_history(documents.clone());

    assert_eq!(
        pane.navigation_history,
        vec![home.clone(), documents.clone()]
    );
    assert_eq!(pane.history_index, 2);
    assert_eq!(pane.go_back(), Some(home));
    assert_eq!(pane.go_forward(), Some(documents));
}

#[test]
fn tabs_close_adjusts_active_index_without_closing_last_tab() {
    let mut state = AppState::default();
    state.open_tab(0);
    state.open_tab(0);

    assert_eq!(state.pane_tabs(0).active_index(), 2);
    assert!(state.close_tab(0, 1));
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert_eq!(state.pane_tabs(0).tabs().len(), 2);

    assert!(state.close_tab(0, 1));
    assert_eq!(state.pane_tabs(0).active_index(), 0);
    assert_eq!(state.pane_tabs(0).tabs().len(), 1);
    assert!(!state.close_tab(0, 0));
    assert_eq!(state.pane_tabs(0).tabs().len(), 1);
}

#[test]
fn tabs_switch_next_wraps_active_tab() {
    let mut state = AppState::default();
    state.open_tab(0);

    assert!(state.switch_to_next_tab(0));
    assert_eq!(state.pane_tabs(0).active_index(), 0);
    assert!(state.switch_to_next_tab(0));
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert!(state.switch_tab(0, 0));
    assert_eq!(state.pane_tabs(0).active_index(), 0);
    assert!(!state.switch_tab(0, 9));
}

#[test]
fn tabs_move_preserves_active_tab_identity() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/a".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/b".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/c".to_string();

    assert_eq!(state.pane_tabs(0).active_index(), 2);
    assert!(state.move_tab(0, 2, 1));
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert_eq!(state.pane(0).current_path, "/tmp/c");

    assert!(state.move_tab(0, 0, 2));
    assert_eq!(state.pane_tabs(0).active_index(), 0);
    assert_eq!(state.pane(0).current_path, "/tmp/c");
    assert!(!state.move_tab(0, 9, 0));
}

#[test]
fn tabs_restore_from_config_and_export_non_empty_paths() {
    let mut state = AppState::default();
    let configs = vec![
        PaneTabConfig {
            pane: 0,
            path: "/tmp/a".to_string(),
            active: false,
        },
        PaneTabConfig {
            pane: 0,
            path: "/tmp/b".to_string(),
            active: true,
        },
        PaneTabConfig {
            pane: 1,
            path: String::new(),
            active: true,
        },
        PaneTabConfig {
            pane: 1,
            path: "/tmp/c".to_string(),
            active: true,
        },
    ];

    assert!(state.restore_pane_tabs(&configs));
    assert_eq!(state.pane_tabs(0).tabs().len(), 2);
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert_eq!(state.pane(0).current_path, "/tmp/b");
    assert_eq!(state.pane_tabs(1).tabs().len(), 1);
    assert_eq!(state.pane(1).current_path, "/tmp/c");

    let exported = state.pane_tab_configs();
    assert_eq!(exported.len(), 3);
    assert!(exported
        .iter()
        .any(|tab| tab.pane == 0 && tab.path == "/tmp/b" && tab.active));
    assert!(exported
        .iter()
        .any(|tab| tab.pane == 1 && tab.path == "/tmp/c" && tab.active));
}

#[test]
fn filter_select_all_and_focus_use_visible_entries() {
    let mut pane = PaneState {
        entries: vec![
            tmp_entry("alpha.txt"),
            tmp_entry("bravo.log"),
            tmp_entry("alphabet.md"),
            tmp_entry("charlie.txt"),
        ],
        ..PaneState::default()
    };

    pane.set_filter_query("alpha".to_string());
    assert_eq!(pane.visible_indices(), &[0, 2]);

    pane.select_all();
    assert_eq!(pane.selected_indices, [0, 2].into_iter().collect());
    assert_eq!(pane.focused_index, Some(0));

    pane.move_focus_by(1);
    assert_eq!(pane.focused_index, Some(2));
    pane.move_focus_by(-1);
    assert_eq!(pane.focused_index, Some(0));
}

#[test]
fn filter_matching_normalizes_unicode_to_nfc() {
    let mut pane = PaneState {
        entries: vec![tmp_entry("café.txt"), tmp_entry("resume.txt")],
        ..PaneState::default()
    };
    pane.set_filter_query("cafe\u{301}".to_string());

    assert_eq!(pane.visible_indices(), &[0]);
}

#[test]
fn filter_range_selection_skips_hidden_entries() {
    let mut pane = PaneState {
        entries: vec![
            tmp_entry("alpha.txt"),
            tmp_entry("bravo.log"),
            tmp_entry("alpine.png"),
            tmp_entry("charlie.txt"),
        ],
        ..PaneState::default()
    };

    pane.set_filter_query("alp".to_string());
    pane.select_single(0);
    pane.select_range_to(2, false);

    assert_eq!(pane.selected_indices, [0, 2].into_iter().collect());
    assert_eq!(pane.focused_index, Some(2));
}

#[test]
fn filter_tokens_apply_to_visible_entries() {
    let mut photo = tmp_entry("photo.jpg");
    photo.size = Some(3 * 1024 * 1024);
    let mut pdf = tmp_entry("scan.pdf");
    pdf.size = Some(512 * 1024);
    let mut video = tmp_entry("clip.mp4");
    video.size = Some(8 * 1024 * 1024);
    let mut pane = PaneState {
        entries: vec![photo, pdf, video],
        ..PaneState::default()
    };

    pane.set_filter_query("kind:image size:>1MiB gps:absent".to_string());

    assert_eq!(pane.visible_indices(), &[0]);
    assert!(pane.filter_warnings.is_empty());
}

#[test]
fn filter_tokens_keep_parse_warnings() {
    let mut pane = PaneState {
        entries: vec![tmp_entry("photo.jpg")],
        ..PaneState::default()
    };

    pane.set_filter_query("kind:nope photo".to_string());

    assert_eq!(pane.visible_indices(), &[0]);
    assert_eq!(pane.filter_warnings.len(), 1);
}

#[test]
fn date_sort_uses_modified_time_until_capture_time_is_available() {
    let mut older = tmp_entry("older.jpg");
    older.mtime = Some(UNIX_EPOCH + Duration::from_secs(10));
    let mut newer = tmp_entry("newer.jpg");
    newer.mtime = Some(UNIX_EPOCH + Duration::from_secs(20));
    let mut pane = PaneState {
        entries: vec![newer, older],
        sort_key: SortKey::Date,
        ..PaneState::default()
    };

    pane.sort_entries();

    assert_eq!(
        pane.visible_entries()
            .map(|(_, entry)| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["older.jpg", "newer.jpg"]
    );
    assert_eq!(
        pane.entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["newer.jpg", "older.jpg"]
    );
}

#[test]
fn sort_entries_projects_visible_order_without_remapping_selection() {
    let file_alpha = tmp_entry("alpha.txt");
    let mut dir_beta = tmp_entry("beta");
    dir_beta.is_dir = true;
    let file_charlie = tmp_entry("charlie.txt");
    let mut pane = PaneState {
        entries: vec![file_alpha, dir_beta, file_charlie],
        sort_key: SortKey::Name,
        sort_order: SortOrder::Descending,
        selected_indices: [0, 2].into_iter().collect(),
        focused_index: Some(2),
        ..PaneState::default()
    };

    pane.sort_entries();

    assert_eq!(
        pane.visible_entries()
            .map(|(_, entry)| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["beta", "charlie.txt", "alpha.txt"]
    );
    assert_eq!(
        pane.entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha.txt", "beta", "charlie.txt"]
    );
    assert_eq!(pane.selected_indices, [0, 2].into_iter().collect());
    assert_eq!(pane.focused_index, Some(2));
}

#[test]
fn append_entries_merges_into_visible_projection_without_reordering_entries() {
    let mut pane = PaneState {
        entries: vec![tmp_entry("mango.txt"), tmp_entry("zulu.txt")],
        sort_key: SortKey::Name,
        ..PaneState::default()
    };
    pane.sort_entries();

    pane.append_entries(vec![tmp_entry("alpha.txt"), tmp_entry("omega.txt")]);

    assert_eq!(
        pane.visible_entries()
            .map(|(_, entry)| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha.txt", "mango.txt", "omega.txt", "zulu.txt"]
    );
    assert_eq!(
        pane.entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["mango.txt", "zulu.txt", "alpha.txt", "omega.txt"]
    );
}

#[test]
fn append_entries_respects_active_filter_projection() {
    let mut pane = PaneState {
        entries: vec![tmp_entry("alpha-one.txt"), tmp_entry("bravo.txt")],
        ..PaneState::default()
    };
    pane.set_filter_query("alpha".to_string());

    pane.append_entries(vec![tmp_entry("charlie.txt"), tmp_entry("alpha-two.txt")]);

    assert_eq!(pane.visible_indices(), &[0, 3]);
    assert_eq!(
        pane.visible_entries()
            .map(|(_, entry)| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha-one.txt", "alpha-two.txt"]
    );
}

#[test]
fn double_click_requires_the_same_listing() {
    let mut pane = PaneState::default();
    let now = std::time::Instant::now();
    pane.replace_entries(vec![tmp_entry("alpha.txt")]);
    let index = pane.visible_indices()[0];
    assert!(!pane.record_click(index, now));
    pane.replace_entries(vec![tmp_entry("bravo.txt")]);
    assert!(!pane.record_click(index, now));
    let _ = pane.begin_recursive_filter();
    pane.append_entries(vec![tmp_entry("charlie.txt")]);
    assert!(!pane.record_click(index, now));
    assert!(pane.record_click(index, now));
}

#[test]
fn entry_projection_rebuilds_strictly_increasing_list_row_offsets() {
    let mut pane = PaneState::default();
    pane.replace_entries(vec![
        tmp_entry("alpha.txt"),
        tmp_entry("bravo.txt"),
        tmp_entry("charlie.txt"),
    ]);

    assert_eq!(pane.visible_list_row_offsets.len(), 4);
    assert!(pane
        .visible_list_row_offsets
        .windows(2)
        .all(|pair| pair[1] > pair[0]));
    assert_eq!(
        pane.list_rows_height(),
        3.0 * crate::widgets::metrics::LIST_ROW_HEIGHT
    );

    pane.append_entries(vec![tmp_entry("delta.txt")]);
    pane.set_filter_query("a".to_string());

    assert_eq!(
        pane.visible_list_row_offsets.len(),
        pane.visible_indices().len() + 1
    );
    assert!(pane
        .visible_list_row_offsets
        .windows(2)
        .all(|pair| pair[1] > pair[0]));
}

#[test]
fn visible_positions_track_sort_append_and_filter_projection() {
    let mut pane = PaneState {
        entries: vec![tmp_entry("bravo.txt"), tmp_entry("delta.txt")],
        sort_key: SortKey::Name,
        ..PaneState::default()
    };
    pane.sort_entries();

    assert_eq!(pane.visible_position(0), Some(0));
    assert_eq!(pane.visible_position(1), Some(1));

    pane.append_entries(vec![tmp_entry("alpha.txt"), tmp_entry("charlie.txt")]);

    assert_eq!(pane.visible_indices(), &[2, 0, 3, 1]);
    assert_eq!(pane.visible_position(2), Some(0));
    assert_eq!(pane.visible_position(0), Some(1));
    assert_eq!(pane.visible_position(3), Some(2));
    assert_eq!(pane.visible_position(1), Some(3));

    pane.set_filter_query("ha".to_string());

    assert_eq!(pane.visible_indices(), &[2, 3]);
    assert_eq!(pane.visible_position(2), Some(0));
    assert_eq!(pane.visible_position(3), Some(1));
    assert_eq!(pane.visible_position(1), None);
    assert_eq!(pane.visible_position(0), None);
}

#[test]
fn grid_visible_sections_track_sort_append_and_filter_projection() {
    let mut dir_zeta = tmp_entry("zeta");
    dir_zeta.is_dir = true;
    let file_alpha = tmp_entry("alpha.txt");
    let mut dir_beta = tmp_entry("beta");
    dir_beta.is_dir = true;
    let file_gamma = tmp_entry("gamma.txt");
    let mut pane = PaneState {
        entries: vec![dir_zeta, file_alpha, dir_beta, file_gamma],
        sort_key: SortKey::Name,
        ..PaneState::default()
    };
    pane.sort_entries();

    assert_eq!(pane.visible_indices(), &[2, 0, 1, 3]);
    assert_eq!(pane.visible_folder_indices(), &[2, 0]);
    assert_eq!(pane.visible_file_indices(), &[1, 3]);

    let mut dir_delta = tmp_entry("delta");
    dir_delta.is_dir = true;
    pane.append_entries(vec![dir_delta, tmp_entry("bravo.txt")]);

    assert_eq!(pane.visible_folder_indices(), &[2, 4, 0]);
    assert_eq!(pane.visible_file_indices(), &[1, 5, 3]);

    pane.set_filter_query("bravo".to_string());

    assert!(pane.visible_folder_indices().is_empty());
    assert_eq!(pane.visible_file_indices(), &[5]);
}

#[test]
fn entry_object_key_index_tracks_replace_append_and_clear() {
    let mut pane = PaneState::default();
    let alpha = tmp_entry("alpha.txt");
    let bravo = tmp_entry("bravo.txt");
    let alpha_key = alpha.object_ref.key.clone();
    let bravo_key = bravo.object_ref.key.clone();
    let mut alpha_alias = alpha.clone();
    alpha_alias.name = "alpha-alias.txt".to_string();
    pane.replace_entries(vec![alpha, bravo]);

    assert_eq!(pane.entry_index_by_object_key(&alpha_key), Some(0));
    assert_eq!(pane.entry_index_by_object_key(&bravo_key), Some(1));

    let charlie = tmp_entry("charlie.txt");
    let charlie_key = charlie.object_ref.key.clone();
    pane.append_entries(vec![charlie]);

    assert_eq!(pane.entry_index_by_object_key(&charlie_key), Some(2));

    pane.append_entries(vec![alpha_alias]);
    assert_eq!(pane.entry_index_by_object_key(&alpha_key), Some(0));
    assert!(pane.any_entry_for_object_key(&alpha_key, |entry| { entry.name == "alpha-alias.txt" }));
    assert!(!pane.any_entry_for_object_key(&alpha_key, |entry| { entry.name == "missing.txt" }));
    pane.select_single(2);
    assert_eq!(pane.selection_anchor_index(), Some(2));

    pane.clear_entries();
    assert_eq!(pane.selection_anchor_index(), None);

    assert_eq!(pane.entry_index_by_object_key(&alpha_key), None);
    assert_eq!(pane.entry_index_by_object_key(&charlie_key), None);
}

#[test]
fn append_entries_merges_non_name_sort_keys() {
    let mut small = tmp_entry("small.bin");
    small.size = Some(10);
    let mut large = tmp_entry("large.bin");
    large.size = Some(30);
    let mut middle = tmp_entry("middle.bin");
    middle.size = Some(20);
    let mut pane = PaneState {
        entries: vec![small, large],
        sort_key: SortKey::Size,
        sort_order: SortOrder::Descending,
        ..PaneState::default()
    };
    pane.sort_entries();

    pane.append_entries(vec![middle]);

    assert_eq!(
        pane.visible_entries()
            .map(|(_, entry)| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["large.bin", "middle.bin", "small.bin"]
    );
}

proptest::proptest! {
    #[test]
    fn filtered_selection_and_focus_stay_visible(
        names in proptest::collection::vec("[a-z]{1,8}", 1..32),
        query in "[a-z]{0,4}"
    ) {
        let mut pane = PaneState {
            entries: names
                .iter()
                .enumerate()
                .map(|(index, name)| tmp_entry(&format!("{name}-{index}.txt")))
                .collect(),
            ..PaneState::default()
        };
        pane.select_all();
        pane.focused_index = Some(0);
        pane.set_filter_query(query);

        let visible = pane.visible_indices().iter().copied().collect::<std::collections::HashSet<_>>();
        proptest::prop_assert!(visible
            .iter()
            .all(|index| (*index as usize) < pane.entries.len()));
        proptest::prop_assert!(pane.selected_indices.iter().all(|index| visible.contains(index)));
        if let Some(focused) = pane.focused_index {
            proptest::prop_assert!(visible.contains(&focused));
        }
    }
}
