use super::*;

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
