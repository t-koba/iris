use super::*;

pub(super) fn build_right_panel_content(
    state: &AppState,
    selection: crate::state::SelectionSummary,
) -> Element<'_, Message> {
    use crate::views::{properties, theme};

    let both_visible = state.preview_panel_visible && state.properties_panel_visible;

    if both_visible {
        let preview_portion = (state.properties_split_ratio * 100.0) as u16;
        let props_portion = 100 - preview_portion;

        let preview_elem = container(preview::view_preview_panel(state))
            .width(Length::Fill)
            .height(Length::Fill);
        let props_elem = container(properties::view_properties_panel(state, selection))
            .width(Length::Fill)
            .height(Length::Fill);

        let position = state.properties_position;
        let split_available_width = match state.preview_position {
            PreviewPosition::Top | PreviewPosition::Bottom => {
                crate::app::resolved_layout::ResolvedLayout::resolve(state).main_width
            }
            PreviewPosition::Left | PreviewPosition::Right => {
                crate::app::resolved_layout::ResolvedLayout::resolve(state).right_panel_width
            }
        };
        let use_horizontal_split = position.is_horizontal()
            && split_available_width >= theme::RIGHT_PANEL_HORIZONTAL_SPLIT_MIN_WIDTH;
        let resize_handle: Element<'_, Message> = if use_horizontal_split {
            mouse_area(
                container(iced::widget::rule::vertical(1))
                    .width(Length::Fixed(theme::RESIZE_HANDLE_WIDTH))
                    .height(Length::Fill)
                    .center_x(Length::Fixed(theme::RESIZE_HANDLE_WIDTH)),
            )
            .on_press(Message::ResizeStart(ResizeTarget::PropertiesDivider))
            .into()
        } else {
            mouse_area(
                container(iced::widget::rule::horizontal(1))
                    .height(Length::Fixed(theme::RESIZE_HANDLE_WIDTH))
                    .width(Length::Fill)
                    .center_y(Length::Fixed(theme::RESIZE_HANDLE_WIDTH)),
            )
            .on_press(Message::ResizeStart(ResizeTarget::PropertiesDivider))
            .into()
        };

        let (first_elem, first_portion, second_elem, second_portion) =
            if position.properties_first() {
                (props_elem, props_portion, preview_elem, preview_portion)
            } else {
                (preview_elem, preview_portion, props_elem, props_portion)
            };

        let content: Element<'_, Message> = if use_horizontal_split {
            Row::new()
                .push(
                    container(first_elem)
                        .width(Length::FillPortion(first_portion))
                        .height(Length::Fill),
                )
                .push(resize_handle)
                .push(
                    container(second_elem)
                        .width(Length::FillPortion(second_portion))
                        .height(Length::Fill),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        } else {
            Column::new()
                .push(
                    container(first_elem)
                        .height(Length::FillPortion(first_portion))
                        .width(Length::Fill),
                )
                .push(resize_handle)
                .push(
                    container(second_elem)
                        .height(Length::FillPortion(second_portion))
                        .width(Length::Fill),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };

        container(content)
            .style(theme::panel_style)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    } else if state.preview_panel_visible {
        container(preview::view_preview_panel(state))
            .style(theme::panel_style)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    } else if state.properties_panel_visible {
        container(properties::view_properties_panel(state, selection))
            .style(theme::panel_style)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    } else {
        container(Column::new())
            .style(theme::panel_style)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }
}
