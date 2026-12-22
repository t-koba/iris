use super::*;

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
