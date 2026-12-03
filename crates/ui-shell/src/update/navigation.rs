use super::*;
use crate::messages::NavigationMessage;

pub fn handle(state: &mut AppState, message: NavigationMessage) -> Task<Message> {
    match message {
        NavigationMessage::Back | NavigationMessage::Forward => {
            let pi = state.active_pane;
            let pane = state.pane_mut(pi);
            let target = if matches!(message, NavigationMessage::Back) {
                pane.go_back()
            } else {
                pane.go_forward()
            };
            if let Some(target) = target {
                return load_history_target(state, pi, target);
            }
        }
        NavigationMessage::Up => {
            let pi = state.active_pane;
            let pane = state.pane(pi);
            if app_runtime().is_virtual_display_path(&pane.current_path) {
                if let Some(parent) = pane.breadcrumb_segments.iter().rev().nth(1) {
                    return navigate_to_target(state, pi, parent.target.clone());
                }
            } else if let Some(parent) = Path::new(&pane.current_path).parent() {
                return navigate_pane_to_path(state, pi, parent.to_string_lossy().into_owned());
            }
        }
        NavigationMessage::EditPath { pane: target_pane } => {
            state.active_pane = target_pane;
            for pane_idx in 0..2 {
                state.pane_mut(pane_idx).close_path_editor();
            }
            let input_value =
                app_runtime().format_display_path(&state.pane(target_pane).current_path);
            {
                let pane = state.pane_mut(target_pane);
                pane.path_editing = true;
                pane.path_input = input_value;
            }
            crate::update::pane::refresh_path_suggestions(state, target_pane);
            let input_id = crate::app::ids::path_bar_input_id(target_pane);
            return Task::batch([
                iced::widget::operation::focus(input_id.clone()),
                iced::widget::operation::select_all(input_id),
            ]);
        }
        NavigationMessage::CopyTextToClipboard(text) => {
            return clipboard::write(text);
        }
    }

    Task::none()
}
