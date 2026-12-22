use super::*;
use iced::widget::column;

pub(super) fn view_with_context_menu<'a>(
    state: &'a AppState,
    main: Element<'a, Message>,
) -> Element<'a, Message> {
    let Some(menu) = state.context_menu.as_ref() else {
        return main;
    };
    ContextMenuOverlay::new(
        main,
        view_context_menu(state, menu),
        menu.position,
        Message::CloseContextMenu,
    )
    .into()
}

fn view_context_menu<'a>(state: &AppState, menu: &'a ContextMenuState) -> Element<'a, Message> {
    let target = truncate_with_ellipsis(&menu.target_name, 30);
    let base = column![
        container(text(target).size(11))
            .padding([2, 8])
            .width(Length::Fill),
        rule::horizontal(1),
    ]
    .spacing(2);
    let content = match &menu.kind {
        ContextMenuKind::Item { .. } => base
            .push(context_menu_action(
                "\u{E89E}",
                tr("common-open"),
                Message::ItemActionOpen,
                false,
            ))
            .push(context_menu_action(
                "\u{E14D}",
                tr("common-copy"),
                Message::ItemActionCopy,
                false,
            ))
            .push(context_menu_action(
                "\u{E14E}",
                tr("common-cut"),
                Message::ItemActionCut,
                false,
            ))
            .push(context_menu_action(
                "\u{E9A2}",
                tr("common-rename"),
                Message::ItemActionRename,
                false,
            ))
            .push(rule::horizontal(1))
            .push(context_menu_action(
                "\u{E92E}",
                tr("common-delete"),
                Message::ItemActionDelete,
                true,
            )),
        ContextMenuKind::SidebarItem {
            group,
            item,
            removable,
        } => {
            let mut content = base
                .push(context_menu_action(
                    "\u{E89E}",
                    tr("common-open"),
                    Message::SidebarContextOpen,
                    false,
                ))
                .push(context_menu_action(
                    "\u{E89E}",
                    tr("sidebar-open-new-window"),
                    Message::SidebarContextOpenInNewWindow,
                    false,
                ));
            let cloud_account = state
                .sidebar_groups
                .get(*group)
                .and_then(|group| group.items.get(*item))
                .filter(|item| {
                    crate::runtime::cloud_backend_id_for_root(std::path::Path::new(&item.path))
                        .is_some()
                });
            if *removable {
                let label = if cloud_account.is_some() {
                    "sidebar-remove-from-sidebar"
                } else {
                    "common-delete"
                };
                content = content.push(rule::horizontal(1)).push(context_menu_action(
                    "\u{E92E}",
                    tr(label),
                    SidebarMessage::RemoveItem {
                        group: *group,
                        item: *item,
                    }
                    .into(),
                    true,
                ));
            }
            if let Some(account) = cloud_account.filter(|item| {
                !crate::runtime::is_shared_drive_root(std::path::Path::new(&item.path))
            }) {
                content = content.push(context_menu_action(
                    "\u{E8FB}",
                    tr("connections-disconnect-account"),
                    ConnectionMessage::DisconnectCloudAccount(account.path.clone()).into(),
                    true,
                ));
            }
            content
        }
        ContextMenuKind::Tab {
            pane,
            tab,
            can_close,
            can_move_left,
            can_move_right,
        } => base
            .push(context_menu_action(
                "\u{E5D5}",
                tr("tab-switch-action"),
                TabMessage::Switch {
                    pane: *pane,
                    tab: *tab,
                }
                .into(),
                false,
            ))
            .push(context_menu_action(
                "\u{E14D}",
                tr("tab-duplicate"),
                TabMessage::Duplicate {
                    pane: *pane,
                    tab: *tab,
                }
                .into(),
                false,
            ))
            .push(rule::horizontal(1))
            .push(context_menu_action_maybe(
                "\u{E5CB}",
                tr("tab-move-left"),
                can_move_left.then_some(
                    TabMessage::MoveLeft {
                        pane: *pane,
                        tab: *tab,
                    }
                    .into(),
                ),
                false,
            ))
            .push(context_menu_action_maybe(
                "\u{E5CC}",
                tr("tab-move-right"),
                can_move_right.then_some(
                    TabMessage::MoveRight {
                        pane: *pane,
                        tab: *tab,
                    }
                    .into(),
                ),
                false,
            ))
            .push(rule::horizontal(1))
            .push(context_menu_action_maybe(
                "\u{E5CD}",
                tr("tab-close"),
                can_close.then_some(
                    TabMessage::Close {
                        pane: *pane,
                        tab: *tab,
                    }
                    .into(),
                ),
                true,
            )),
    };

    container(content)
        .width(Length::Fixed(220.0))
        .padding(6)
        .style(theme::dialog_card_style)
        .into()
}

fn context_menu_action(
    icon: &str,
    label: String,
    message: Message,
    danger: bool,
) -> Element<'_, Message> {
    context_menu_action_maybe(icon, label, Some(message), danger)
}

fn context_menu_action_maybe(
    icon: &str,
    label: String,
    message: Option<Message>,
    danger: bool,
) -> Element<'_, Message> {
    let content = row![theme::icon(icon).size(14), text(label).size(12)]
        .spacing(8)
        .align_y(iced::Alignment::Center);
    let button = button(content)
        .on_press_maybe(message)
        .padding([5, 8])
        .width(Length::Fill);
    if danger {
        button.style(button::danger).into()
    } else {
        button.style(button::text).into()
    }
}

pub(super) fn view_with_command_palette<'a>(
    state: &'a AppState,
    main: Element<'a, Message>,
) -> Element<'a, Message> {
    use crate::views::theme;
    use iced::widget::container as container_widget;

    let width = (state.window_width - 32.0).clamp(300.0, 640.0);
    let results = crate::commands::command_palette_results(state);
    let selected_index = if results.is_empty() {
        0
    } else {
        state.command_palette_selected.min(results.len() - 1)
    };

    let input = text_input(
        &tr(if state.pattern_prompt.is_some() {
            "command-select-pattern"
        } else {
            "command-palette-placeholder"
        }),
        &state.command_palette_query,
    )
    .id(crate::app::ids::command_palette_input_id())
    .on_input(Message::CommandPaletteInputChanged)
    .padding(10)
    .size(14);

    let mut result_list = Column::new().spacing(2);
    if results.is_empty() {
        result_list = result_list.push(
            container(
                text(tr(state
                    .pattern_prompt
                    .as_ref()
                    .map_or("command-palette-no-results", |prompt| {
                        prompt.error.unwrap_or("pattern-hint")
                    })))
                .size(12)
                .color(theme::muted_color(&crate::app::theme(state))),
            )
            .padding([10, 8])
            .width(Length::Fill),
        );
    } else {
        for (index, item) in results
            .iter()
            .take(crate::commands::COMMAND_PALETTE_VISIBLE_LIMIT)
            .enumerate()
        {
            let selected = index == selected_index;
            let shortcut = item.shortcut.clone().unwrap_or_default();
            let row: Row<'_, Message> = Row::new()
                .push(text(item.label.clone()).size(13).width(Length::Fill))
                .push(
                    text(shortcut)
                        .size(11)
                        .color(theme::muted_color(&crate::app::theme(state))),
                )
                .spacing(10)
                .align_y(iced::Alignment::Center);
            let item_row =
                container(row)
                    .padding([7, 8])
                    .width(Length::Fill)
                    .style(move |theme: &Theme| {
                        if selected {
                            let palette = theme.extended_palette();
                            container_widget::Style {
                                background: Some(iced::Background::Color(iced::Color {
                                    a: 0.18,
                                    ..palette.primary.base.color
                                })),
                                border: iced::Border {
                                    radius: 4.0.into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            }
                        } else {
                            container_widget::Style::default()
                        }
                    });
            result_list = result_list
                .push(mouse_area(item_row).on_press(Message::ExecuteCommandPaletteIndex(index)));
        }
    }

    let palette_content = container(
        Column::new()
            .push(input)
            .push(
                scrollable(result_list).height(if state.pattern_prompt.is_some() {
                    Length::Shrink
                } else {
                    Length::Fixed(302.0)
                }),
            )
            .spacing(8)
            .width(Length::Fill),
    )
    .style(theme::dialog_card_style)
    .padding(12)
    .width(Length::Fixed(width));

    let backdrop = mouse_area(
        container(
            iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .style(theme::dialog_backdrop_style)
        .width(Length::Fill)
        .height(Length::Fill),
    )
    .on_press(Message::CloseCommandPalette);

    iced::widget::stack![
        main,
        backdrop,
        container(palette_content).center(Length::Fill)
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

pub(super) fn view_with_quick_look<'a>(
    state: &'a AppState,
    main: Element<'a, Message>,
) -> Element<'a, Message> {
    use crate::views::theme;

    let available_width = (state.window_width - 32.0).max(280.0);
    let available_height = (state.window_height - 32.0).max(240.0);
    let overlay_width = (state.window_width * 0.72)
        .clamp(320.0, 960.0)
        .min(available_width);
    let overlay_height = (state.window_height * 0.72)
        .clamp(260.0, 720.0)
        .min(available_height);

    let close_button = button(
        container(theme::icon("\u{E5CD}").size(18).center())
            .center_x(Length::Fixed(theme::TOOLBAR_ICON_BTN))
            .center_y(Length::Fixed(theme::TOOLBAR_ICON_BTN)),
    )
    .padding(0)
    .style(theme::toolbar_icon_button_style)
    .on_press(Message::CloseQuickLook);

    let header = Row::new()
        .push(
            container(
                iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fixed(theme::TOOLBAR_ICON_BTN)),
            )
            .width(Length::Fill),
        )
        .push(close_button)
        .height(Length::Fixed(theme::PANEL_HEADER_HEIGHT))
        .align_y(iced::Alignment::Center);

    let preview_body = container(preview::view_preview_panel(state))
        .width(Length::Fill)
        .height(Length::Fill)
        .clip(true);

    let overlay_content = container(
        Column::new()
            .push(header)
            .push(preview_body)
            .spacing(4)
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .style(theme::dialog_card_style)
    .padding(8)
    .width(Length::Fixed(overlay_width))
    .height(Length::Fixed(overlay_height));

    let backdrop = mouse_area(
        container(
            iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .style(theme::dialog_backdrop_style)
        .width(Length::Fill)
        .height(Length::Fill),
    )
    .on_press(Message::CloseQuickLook);

    iced::widget::stack![
        main,
        backdrop,
        container(overlay_content).center(Length::Fill)
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
