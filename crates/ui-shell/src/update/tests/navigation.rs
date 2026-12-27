use super::*;
use std::sync::Arc;

#[test]
fn right_pane_back_and_forward_preserve_history() {
    let mut state = AppState::default();
    state.active_pane = 1;
    {
        let pane = state.pane_mut(1);
        pane.navigation_history = ["/a", "/b", "/c"]
            .map(|path| DirectoryTarget::Path(path.into()))
            .to_vec();
        pane.history_index = 3;
        pane.current_path = "/c".into();
    }

    for (message, expected_path, expected_index) in [
        (NavigationMessage::Back, "/b", 2),
        (NavigationMessage::Back, "/a", 1),
        (NavigationMessage::Forward, "/b", 2),
        (NavigationMessage::Forward, "/c", 3),
    ] {
        let _ = update(&mut state, Message::Navigation(message));
        let pane = state.pane(1);
        assert_eq!(pane.current_path, expected_path);
        assert_eq!(pane.history_index, expected_index);
        assert_eq!(
            pane.navigation_history,
            ["/a", "/b", "/c"].map(|path| DirectoryTarget::Path(path.into()))
        );
    }

    let _ = update(&mut state, Message::Navigation(NavigationMessage::Back));
    let _ = update(
        &mut state,
        Message::Pane(1, PaneMessage::NavigateToPath("/d".into())),
    );
    assert_eq!(state.pane(1).current_path, "/d");
    assert_eq!(
        state.pane(1).navigation_history,
        ["/a", "/b", "/d"].map(|path| DirectoryTarget::Path(path.into()))
    );
    assert_eq!(state.pane(1).history_index, 3);
}

#[test]
fn reset_pane_directory_state_clears_filter_and_selection() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(1);
        pane.entries = vec![local_entry("/tmp/alpha.txt", false)];
        pane.set_filter_query("alpha".to_string());
        pane.select_single(0);
        pane.load_state = PaneLoadState::Failed {
            message: "stale".to_string(),
        };
    }

    reset_pane_directory_state(&mut state, 1);

    let pane = state.pane(1);
    assert!(pane.entries.is_empty());
    assert!(pane.filter_query.is_empty());
    assert!(pane.selected_indices.is_empty());
    assert!(pane.selection_anchor_key.is_none());
    assert!(pane.focused_index.is_none());
    assert_eq!(pane.load_state, PaneLoadState::Idle);
}

#[test]
fn activate_pane_and_run_dispatches_global_actions_to_the_clicked_pane() {
    let mut state = AppState::default();
    state.dual_pane_enabled = true;
    state.active_pane = 0;
    state.pane_mut(0).set_filter_query("alpha".to_string());
    state.pane_mut(1).set_filter_query("bravo".to_string());

    let _ = update(
        &mut state,
        Message::ActivatePaneAndRun {
            pane: 1,
            message: Box::new(Message::ClearFilter),
        },
    );

    assert_eq!(state.active_pane, 1);
    assert_eq!(state.pane(0).filter_query, "alpha");
    assert!(state.pane(1).filter_query.is_empty());
}

#[test]
fn unchanged_directory_poll_marks_full_load_complete() {
    let mut state = AppState::default();
    let path = state.pane(0).current_path.clone();
    let entries = vec![local_entry("/tmp/alpha.txt", false)];
    {
        let pane = state.pane_mut(0);
        pane.entries = entries.clone();
        pane.load_state = PaneLoadState::LoadingMore;
    }

    let _ = update(
        &mut state,
        DirectoryMessage::Polled {
            target: path.into(),
            request: None,
            entries,
        }
        .into(),
    );

    assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
}

#[test]
fn remote_page_failure_without_fresh_entries_keeps_full_error_state() {
    let mut state = AppState::default();
    let target = DirectoryTarget::Object(Arc::new(
        synthetic_remote_entry("remote:/root", "root").object_ref,
    ));
    let request = Arc::new(());
    {
        let pane = state.pane_mut(1);
        pane.set_directory_target(target.clone());
        let _ = pane.track_directory_load(request.clone(), iced::Task::<()>::none());
        pane.load_state = PaneLoadState::LoadingMore;
    }

    let _ = update(
        &mut state,
        Message::Pane(
            1,
            PaneMessage::DirectoryLoadFailed {
                target,
                request,
                error: "permission denied".into(),
                preserve_entries: true,
            },
        ),
    );

    assert!(state.pane(1).entries.is_empty());
    assert_eq!(
        state.pane(1).load_state,
        PaneLoadState::Failed {
            message: "permission denied".into(),
        }
    );
}

#[test]
fn directory_load_failure_replaces_loading_with_retryable_failed_state() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/missing".to_string();
    state.pane_mut(0).load_state = PaneLoadState::LoadingInitial;

    let _ = update(
        &mut state,
        DirectoryMessage::LoadFailed {
            target: "/tmp/missing".to_string().into(),
            error: "not found".to_string(),
        }
        .into(),
    );

    assert_eq!(state.pane(0).load_state.error_message(), Some("not found"));
    assert!(!state.pane(0).load_state.is_loading());
}

#[test]
fn stale_directory_poll_is_ignored() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/current".to_string();

    let _ = update(
        &mut state,
        DirectoryMessage::Polled {
            target: "/tmp/old".to_string().into(),
            request: None,
            entries: vec![local_entry("/tmp/old/alpha.txt", false)],
        }
        .into(),
    );

    assert!(state.pane(0).entries.is_empty());
    assert_eq!(state.pane(0).load_state, PaneLoadState::Idle);
}

#[test]
fn directory_poll_restores_selection_focus_and_range_anchor_for_same_name_objects() {
    let mut state = AppState::default();
    let target = state.pane(0).directory_target();
    let path = "remote:/current/same.txt";
    let mut selected = synthetic_remote_entry(path, "selected");
    let other = synthetic_remote_entry(path, "other");
    state
        .pane_mut(0)
        .replace_entries(vec![selected.clone(), other.clone()]);
    state.pane_mut(0).select_single(0);

    // A reorder alone does not replace the list or disturb selection.
    let _ = update(
        &mut state,
        DirectoryMessage::Polled {
            target: target.clone(),
            request: None,
            entries: vec![other.clone(), selected.clone()],
        }
        .into(),
    );
    assert_eq!(state.pane(0).selected_indices, [0].into_iter().collect());
    assert_eq!(
        state.pane(0).entry_object_key(0),
        Some(&selected.object_ref.key)
    );

    // A real change forces replacement with the selected object behind its alias.
    selected.size = Some(42);
    let _ = update(
        &mut state,
        DirectoryMessage::Polled {
            target,
            request: None,
            entries: vec![other, selected.clone()],
        }
        .into(),
    );

    let pane = state.pane_mut(0);
    assert_eq!(pane.selected_indices, [1].into_iter().collect());
    assert_eq!(pane.focused_index, Some(1));
    assert_eq!(pane.entry_object_key(1), Some(&selected.object_ref.key));
    assert_eq!(pane.selection_anchor_index(), Some(1));

    pane.focused_index = Some(0);
    pane.select_range_to(1, false);
    assert_eq!(pane.selected_indices, [1].into_iter().collect());
}

#[test]
fn stale_pane_directory_load_is_ignored() {
    let mut state = AppState::default();
    state.pane_mut(1).current_path = "/tmp/current".to_string();

    let request = Arc::new(());
    let _ = state
        .pane_mut(1)
        .track_directory_load(request.clone(), iced::Task::<()>::none());
    let _ = update(
        &mut state,
        Message::Pane(
            1,
            PaneMessage::DirectoryLoaded {
                target: "/tmp/old".to_string().into(),
                request,
                entries: vec![local_entry("/tmp/old/alpha.txt", false)],
            },
        ),
    );

    assert!(state.pane(1).entries.is_empty());
    assert_eq!(state.pane(1).load_state, PaneLoadState::Idle);
}

#[test]
fn directory_batch_load_appends_entries_and_marks_done() {
    for pane_idx in 0..2 {
        let mut state = AppState::default();
        state.dual_pane_enabled = true;
        let path = format!("/tmp/current-{pane_idx}");
        state.pane_mut(pane_idx).current_path = path.clone();
        let request = Arc::new(());
        let _ = state
            .pane_mut(pane_idx)
            .track_directory_load(request.clone(), iced::Task::<()>::none());

        let _ = update(
            &mut state,
            Message::Pane(
                pane_idx,
                PaneMessage::DirectoryHeadLoaded {
                    target: path.clone().into(),
                    request: request.clone(),
                    entries: vec![local_entry(&format!("{path}/beta.txt"), false)],
                },
            ),
        );
        assert_eq!(state.pane(pane_idx).load_state, PaneLoadState::LoadingMore);

        let _ = update(
            &mut state,
            Message::Pane(
                pane_idx,
                PaneMessage::DirectoryBatchLoaded {
                    target: path.clone().into(),
                    request,
                    entries: vec![local_entry(
                        &format!("/tmp/current-{pane_idx}/alpha.txt"),
                        false,
                    )],
                    done: true,
                },
            ),
        );

        assert_eq!(
            state
                .pane(pane_idx)
                .visible_entries()
                .map(|(_, entry)| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha.txt", "beta.txt"]
        );
        assert_eq!(state.pane(pane_idx).load_state, PaneLoadState::Loaded);
        assert!(state.pane(pane_idx).directory_load_request.is_none());

        let empty_request = Arc::new(());
        state
            .pane_mut(pane_idx)
            .replace_entries(vec![local_entry(&format!("{path}/stale.txt"), false)]);
        let _ = state
            .pane_mut(pane_idx)
            .track_directory_load(empty_request.clone(), iced::Task::<()>::none());
        let _ = update(
            &mut state,
            Message::Pane(
                pane_idx,
                PaneMessage::DirectoryHeadLoaded {
                    target: path.clone().into(),
                    request: empty_request.clone(),
                    entries: Vec::new(),
                },
            ),
        );
        assert!(state.pane(pane_idx).entries.is_empty());
        let _ = update(
            &mut state,
            Message::Pane(
                pane_idx,
                PaneMessage::DirectoryBatchLoaded {
                    target: path.into(),
                    request: empty_request,
                    entries: Vec::new(),
                    done: true,
                },
            ),
        );
        assert_eq!(state.pane(pane_idx).load_state, PaneLoadState::Loaded);
    }
}

#[test]
fn stale_directory_batch_load_is_ignored() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/current".to_string();
    state.pane_mut(0).load_state = PaneLoadState::LoadingInitial;
    let current_request = Arc::new(());
    let _ = state
        .pane_mut(0)
        .track_directory_load(current_request, iced::Task::<()>::none());

    let _ = update(
        &mut state,
        Message::Pane(
            0,
            PaneMessage::DirectoryBatchLoaded {
                target: "/tmp/current".to_string().into(),
                request: Arc::new(()),
                entries: vec![local_entry("/tmp/current/alpha.txt", false)],
                done: true,
            },
        ),
    );

    assert!(state.pane(0).entries.is_empty());
    assert_eq!(state.pane(0).load_state, PaneLoadState::LoadingInitial);
}

#[test]
fn toggling_hidden_files_reloads_both_panes() {
    let mut state = AppState::default();
    state.dual_pane_enabled = true;
    state.pane_mut(0).current_path = "/tmp/left".to_string();
    state.pane_mut(1).current_path = "/tmp/right".to_string();
    state.pane_mut(0).load_state = PaneLoadState::Loaded;
    state.pane_mut(1).load_state = PaneLoadState::Loaded;

    let _ = update(&mut state, Message::ToggleHiddenFiles);

    assert!(state.show_hidden_files);
    assert!(state.pane(0).load_state.is_loading());
    assert!(state.pane(1).load_state.is_loading());
}

#[test]
fn tab_drag_drop_reorders_tabs_and_preserves_active_identity() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/tmp/a".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/b".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/tmp/c".to_string();

    let _ = update(
        &mut state,
        crate::messages::TabMessage::BeginDrag { pane: 0, tab: 0 }.into(),
    );
    let _ = update(
        &mut state,
        crate::messages::TabMessage::DragOver { pane: 0, tab: 2 }.into(),
    );
    let _ = update(
        &mut state,
        crate::messages::TabMessage::Drop { pane: 0, tab: 2 }.into(),
    );

    assert!(state.tab_drag_state.is_none());
    assert_eq!(state.pane_tabs(0).active_index(), 1);
    assert_eq!(state.pane(0).current_path, "/tmp/c");
    assert_eq!(state.pane_tabs(0).tabs()[2].current_path, "/tmp/a");
    use crate::messages::TabMessage;
    let press = Message::from(TabMessage::BeginDrag { pane: 0, tab: 2 });
    let release = Message::from(TabMessage::Drop { pane: 0, tab: 2 });
    let _ = update(&mut state, press.clone());
    let _ = update(
        &mut state,
        Message::WindowEvent(iced::window::Id::unique(), iced::window::Event::Unfocused),
    );
    let _ = update(&mut state, release.clone());
    assert_eq!(state.pane(0).current_path, "/tmp/c");
    let _ = update(&mut state, press);
    let _ = update(&mut state, release);
    assert_eq!(state.pane(0).current_path, "/tmp/a");
}

#[test]
fn shift_focus_uses_target_pane_selection_anchor() {
    let mut state = AppState::default();
    state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
    {
        let pane = state.pane_mut(0);
        pane.entries = vec![
            local_entry("/left/alpha.txt", false),
            local_entry("/left/bravo.txt", false),
            local_entry("/left/charlie.txt", false),
        ];
        pane.sort_entries();
        pane.select_single(2);
    }
    {
        let pane = state.pane_mut(1);
        pane.entries = vec![
            local_entry("/right/alpha.txt", false),
            local_entry("/right/bravo.txt", false),
            local_entry("/right/charlie.txt", false),
        ];
        pane.sort_entries();
        pane.select_single(0);
    }

    let _ = update(&mut state, Message::Pane(1, PaneMessage::FocusNext));

    let pane = state.pane(1);
    assert_eq!(pane.focused_index, Some(1));
    assert_eq!(pane.selected_indices, [0, 1].into_iter().collect());
    assert_eq!(pane.selection_anchor_key.as_ref(), pane.entry_object_key(0));
}

#[test]
fn shift_focus_ignores_anchor_hidden_by_filter() {
    let mut state = AppState::default();
    state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
    {
        let pane = state.pane_mut(0);
        pane.replace_entries(vec![
            local_entry("/tmp/file.txt", false),
            local_entry("/tmp/a", true),
            local_entry("/tmp/b", true),
            local_entry("/tmp/c", true),
        ]);
        pane.select_single(0);
        pane.set_filter_query("kind:folder".into());
        assert_eq!(pane.focused_index, Some(1));
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::FocusNext));

    let pane = state.pane(0);
    assert_eq!(pane.focused_index, Some(2));
    assert_eq!(pane.selected_indices, [1, 2].into_iter().collect());
}

#[test]
fn edit_path_starts_path_bar_editing() {
    let mut state = AppState::default();
    state.active_pane = 0;
    state.pane_mut(0).current_path = "/tmp".to_string();

    let _ = update(&mut state, NavigationMessage::EditPath { pane: 0 }.into());

    let pane = state.pane(0);
    assert!(pane.path_editing);
    assert_eq!(pane.path_input, "/tmp");
}

#[test]
fn edit_path_targets_requested_pane() {
    let mut state = AppState::default();
    state.active_pane = 0;
    state.pane_mut(0).path_editing = true;
    state.pane_mut(0).path_input = "/tmp/old".to_string();
    state.pane_mut(0).path_suggestions = vec![crate::state::PathSuggestion {
        label: "/tmp/old-child".to_string(),
        value: "/tmp/old-child".to_string(),
    }];
    state.pane_mut(0).path_suggestion_selected = Some(0);
    state.pane_mut(1).current_path = "/var".to_string();

    let _ = update(&mut state, NavigationMessage::EditPath { pane: 1 }.into());

    assert_eq!(state.active_pane, 1);
    assert!(!state.pane(0).path_editing);
    assert!(state.pane(0).path_input.is_empty());
    assert!(state.pane(0).path_suggestions.is_empty());
    assert_eq!(state.pane(0).path_suggestion_selected, None);
    assert!(state.pane(1).path_editing);
    assert_eq!(state.pane(1).path_input, "/var");
}

#[test]
fn path_bar_commit_resolves_relative_path_through_navigation() {
    let mut state = AppState::default();
    state.active_pane = 0;
    {
        let pane = state.pane_mut(0);
        pane.current_path = "/tmp".to_string();
        pane.path_editing = true;
        pane.path_input = "iris-path-bar-child".to_string();
    }

    let _ = update(&mut state, Message::Pane(0, PaneMessage::CommitPathEdit));

    let pane = state.pane(0);
    assert!(!pane.path_editing);
    assert!(pane.path_input.is_empty());
    assert_eq!(pane.current_path, "/tmp/iris-path-bar-child");
}

#[test]
fn path_bar_input_builds_directory_suggestions() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.current_path = "/tmp".to_string();
        pane.path_editing = true;
        pane.entries = vec![
            local_entry("/tmp/iris-alpha", true),
            local_entry("/tmp/iris-beta", true),
            local_entry("/tmp/iris-note.txt", false),
        ];
    }

    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::PathInputChanged("iris".to_string())),
    );

    let pane = state.pane(0);
    let values = pane
        .path_suggestions
        .iter()
        .map(|suggestion| suggestion.value.as_str())
        .collect::<Vec<_>>();
    assert!(values.starts_with(&["iris-alpha", "iris-beta"]));
    assert!(!values.contains(&"iris-note.txt"));
    assert_eq!(pane.path_suggestion_selected, None);
}

#[test]
fn path_bar_suggestion_selection_and_acceptance_updates_input() {
    let mut state = AppState::default();
    {
        let pane = state.pane_mut(0);
        pane.current_path = "/tmp".to_string();
        pane.path_editing = true;
        pane.entries = vec![
            local_entry("/tmp/iris-alpha", true),
            local_entry("/tmp/iris-beta", true),
        ];
    }
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::PathInputChanged("iris".to_string())),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::PathSuggestionNext),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::PathSuggestionNext),
    );
    let _ = update(
        &mut state,
        Message::Pane(0, PaneMessage::AcceptPathSuggestion),
    );

    let pane = state.pane(0);
    assert_eq!(pane.path_input, "iris-beta");
    assert_eq!(
        pane.path_suggestions
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["iris-beta"]
    );
}
