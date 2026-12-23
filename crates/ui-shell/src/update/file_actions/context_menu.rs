//! Context menu file actions routed from the file actions dispatcher.

use super::{sidebar_context_target_path, tab_context_target_name, update};
use crate::messages::{Message, PaneMessage, SidebarMessage};
use crate::state::{AppState, ContextMenuKind, ContextMenuState};
use iced::Task;

pub(super) fn handle(state: &mut AppState, msg: Message) -> Task<Message> {
    match msg {
        Message::OpenItemContextMenu { pane: pi, index } => {
            if let Some(entry) = state.pane(pi).entry(index) {
                let target_name = entry.name.clone();
                let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                state.active_pane = pi;
                state.pane_mut(pi).select_single(index);
                state.active_dialog = None;
                state.context_menu = Some(ContextMenuState {
                    kind: ContextMenuKind::Item { pane: pi, index },
                    target_name,
                    position,
                });
            }
            Task::none()
        }
        Message::OpenSidebarContextMenu { group, item } => {
            if let Some(sidebar_group) = state.sidebar_groups.get(group) {
                if let Some(sidebar_item) = sidebar_group.items.get(item) {
                    let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                    state.active_dialog = None;
                    state.context_menu = Some(ContextMenuState {
                        kind: ContextMenuKind::SidebarItem {
                            group,
                            item,
                            removable: !sidebar_group.is_system(),
                        },
                        target_name: sidebar_item.name.clone(),
                        position,
                    });
                }
            }
            Task::none()
        }
        Message::OpenTabContextMenu { pane, tab } => {
            if state.pane_checked(pane).is_some() && tab < state.pane_tabs(pane).tabs().len() {
                let tab_count = state.pane_tabs(pane).tabs().len();
                let target_name = tab_context_target_name(state, pane, tab);
                let position = state.mouse_position.unwrap_or(iced::Point::ORIGIN);
                state.active_dialog = None;
                state.context_menu = Some(ContextMenuState {
                    kind: ContextMenuKind::Tab {
                        pane,
                        tab,
                        can_close: tab_count > 1,
                        can_move_left: tab > 0,
                        can_move_right: tab + 1 < tab_count,
                    },
                    target_name,
                    position,
                });
            }
            Task::none()
        }
        Message::CloseContextMenu => {
            state.context_menu = None;
            Task::none()
        }
        Message::ItemActionOpen => {
            state.context_menu = None;
            update(state, Message::OpenSelected)
        }
        Message::ItemActionCopy => {
            state.context_menu = None;
            update(state, Message::CopySelected)
        }
        Message::ItemActionCut => {
            state.context_menu = None;
            update(state, Message::CutSelected)
        }
        Message::ItemActionRename => {
            let target_index = match &state.context_menu {
                Some(ContextMenuState {
                    kind: ContextMenuKind::Item { index, .. },
                    ..
                }) => Some(*index),
                _ => state.active_pane().selected_indices.iter().copied().next(),
            };
            state.context_menu = None;
            if let Some(index) = target_index {
                return update(state, Message::Rename(index));
            }
            Task::none()
        }
        Message::ItemActionDelete => {
            state.context_menu = None;
            update(state, Message::DeleteSelected)
        }
        Message::SidebarContextOpen => {
            let target = sidebar_context_target_path(state);
            state.context_menu = None;
            if let Some(path) = target {
                return update(
                    state,
                    Message::Pane(state.active_pane, PaneMessage::NavigateToPath(path)),
                );
            }
            Task::none()
        }
        Message::SidebarContextOpenInNewWindow => {
            let target = sidebar_context_target_path(state);
            state.context_menu = None;
            if let Some(path) = target {
                return update(state, SidebarMessage::OpenInNewWindow(path).into());
            }
            Task::none()
        }
        _ => {
            debug_assert!(false, "message routed to the wrong file action handler");
            Task::none()
        }
    }
}
