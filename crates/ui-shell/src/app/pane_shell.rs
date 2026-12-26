use super::pane_list::{view_pane_grid, view_pane_list};
use super::tab_bar::view_tab_bar;
use super::toolbar::{toolbar_icon_with_tip, toolbar_wrap};
use crate::format::{format_size, truncate_with_ellipsis};
use crate::i18n::{tr, tr_with};
use crate::input::dnd::DndTarget;
use crate::messages::{Message, NavigationMessage, PaneMessage, SidebarMessage};
use crate::runtime::app_runtime;
use crate::state::{AppState, PaneLoadState, PaneState, SortKey, SortOrder, ViewMode};
use crate::update::helpers::{is_compact_layout, pane_available_width};
use crate::views::filter::date_range::{two_month_grids, DateRangeSelection, MonthGrid};
use crate::views::filter::map_panel::{
    cluster_points, fit_bounds as fit_gps_points, tile_bounds, tile_coord, visible_tiles,
    GpsBounds as MapGpsBounds, LatLon, MapViewport, TileCoord,
};
use chrono::{Datelike, NaiveDate};
use iced::advanced::image;
use iced::widget::{
    button, canvas, column, container, mouse_area, pick_list, row, scrollable, text, text_input,
    Column,
};
use iced::{mouse, Color, Element, Length, Point, Rectangle, Renderer, Size, Theme, Vector};
use iris_search::filter::{FilterModel, GpsFilter, Scope};
use iris_search::segment::IndexedKind;

mod map_picker;

use map_picker::{date_range_picker_row, gps_bounds_picker_row};

fn view_pane_breadcrumb_bar(state: &AppState, pane_idx: usize) -> Element<'_, Message> {
    use crate::views::theme;
    use iced::widget::tooltip;

    let pane = state.pane(pane_idx);
    let muted = theme::muted_color(&crate::app::theme(state));
    let display_path = app_runtime().format_display_path(&pane.current_path);

    let mut items = iced::widget::Row::new()
        .spacing(0)
        .align_y(iced::Alignment::Center);
    let last_index = pane.breadcrumb_segments.len().saturating_sub(1);

    for (index, segment) in pane.breadcrumb_segments.iter().enumerate() {
        if index > 0 {
            items = items.push(theme::icon("\u{E5CC}").size(14).color(muted));
        }
        let style = if index == last_index {
            button::primary
        } else {
            button::text
        };
        let message = Message::Pane(pane_idx, PaneMessage::NavigateToBreadcrumb(index));
        items = items.push(
            button(text(truncate_with_ellipsis(&segment.name, 28)).size(12))
                .on_press(message)
                .padding([2, 4])
                .style(style),
        );
    }

    let favorite_group =
        state
            .sidebar_groups
            .iter()
            .enumerate()
            .find_map(|(group_index, group)| {
                if group.kind == crate::state::SidebarGroupKind::Favorites {
                    group
                        .items
                        .iter()
                        .enumerate()
                        .find(|(_, item)| item.path == pane.current_path)
                        .map(|(item_index, _)| (group_index, item_index))
                } else {
                    None
                }
            });
    let favorite_button = if let Some((group, item)) = favorite_group {
        button(theme::icon("\u{E599}").size(14))
            .on_press(SidebarMessage::RemoveItem { group, item }.into())
            .padding([2, 4])
            .style(button::text)
    } else {
        button(theme::icon("\u{E598}").size(14))
            .on_press_maybe(
                (!crate::runtime::is_sftp_display_path(&pane.current_path))
                    .then_some(SidebarMessage::AddCurrentPathToFavorites.into()),
            )
            .padding([2, 4])
            .style(button::text)
    };

    let copy_path_button = button(theme::icon("\u{E14D}").size(14))
        .on_press(NavigationMessage::CopyTextToClipboard(display_path).into())
        .padding([2, 4])
        .style(button::text);
    let edit_path_button = tooltip(
        button(theme::icon("\u{E2C8}").size(14))
            .on_press(NavigationMessage::EditPath { pane: pane_idx }.into())
            .padding([2, 4])
            .style(button::text),
        container(text(tr("pane-edit-path-tip")).size(11))
            .padding([4, 8])
            .style(theme::tooltip_style),
        tooltip::Position::Bottom,
    )
    .gap(2)
    .snap_within_viewport(true);
    let action_buttons = iced::widget::Row::new()
        .spacing(1)
        .align_y(iced::Alignment::Center)
        .push(edit_path_button)
        .push(copy_path_button)
        .push(favorite_button);

    let mut bar_row = iced::widget::Row::new()
        .spacing(4)
        .align_y(iced::Alignment::Center);
    if state.dual_pane_enabled {
        let label = if pane_idx == 0 {
            "\u{F716}"
        } else {
            "\u{F704}"
        };
        let indicator_style = if state.active_pane == pane_idx {
            button::primary
        } else {
            button::text
        };
        bar_row = bar_row.push(
            button(theme::icon(label).size(10))
                .on_press(Message::SetActivePane(pane_idx))
                .padding([2, 4])
                .style(indicator_style),
        );
    }
    let path_area: Element<'_, Message> = if pane.path_editing {
        let input = text_input(&tr("path-bar-placeholder"), &pane.path_input)
            .id(crate::app::ids::path_bar_input_id(pane_idx))
            .on_input(move |value| Message::Pane(pane_idx, PaneMessage::PathInputChanged(value)))
            .on_submit(Message::Pane(pane_idx, PaneMessage::CommitPathEdit))
            .size(12)
            .padding([3, 8])
            .width(Length::Fill);
        let mut editor = iced::widget::Column::new().spacing(2).push(input);
        if !pane.path_suggestions.is_empty() {
            let mut suggestions = iced::widget::Column::new().spacing(1);
            for (index, suggestion) in pane.path_suggestions.iter().enumerate() {
                let style = if pane.path_suggestion_selected == Some(index) {
                    button::primary
                } else {
                    button::text
                };
                suggestions = suggestions.push(
                    button(text(truncate_with_ellipsis(&suggestion.label, 88)).size(11))
                        .on_press(Message::Pane(
                            pane_idx,
                            PaneMessage::CommitPathSuggestion(index),
                        ))
                        .padding([2, 8])
                        .width(Length::Fill)
                        .style(style),
                );
            }
            editor = editor.push(
                container(suggestions)
                    .width(Length::Fill)
                    .padding([2, 0])
                    .style(theme::breadcrumb_style),
            );
        }
        container(editor).width(Length::Fill).into()
    } else {
        container(
            scrollable(items).direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default().width(0).scroller_width(0),
            )),
        )
        .width(Length::Fill)
        .center_y(Length::Shrink)
        .into()
    };
    bar_row = bar_row.push(path_area);
    bar_row = bar_row.push(action_buttons);

    container(bar_row)
        .style(theme::breadcrumb_style)
        .padding([2, crate::views::theme::ZONE_PADDING as u16])
        .width(Length::Fill)
        .height(Length::Fixed(theme::BREADCRUMB_BAR_HEIGHT))
        .into()
}

fn view_filter_bar(state: &AppState, pane_idx: usize) -> Element<'_, Message> {
    let pane = state.pane(pane_idx);
    let muted = crate::views::theme::muted_color(&crate::app::theme(state));
    let input = text_input(&tr("pane-filter-placeholder"), &pane.filter_query)
        .id(crate::app::ids::filter_input_id(pane_idx))
        .on_input(move |value| Message::Pane(pane_idx, PaneMessage::SetFilter(value)))
        .size(12)
        .padding([3, 8])
        .width(Length::Fill);

    let match_count = pane.visible_indices().len();
    let total_count = pane.entries.len();
    let count_text = if pane.filter_recursive_running {
        tr_with(
            "pane-filter-recursive-progress",
            &[
                ("matches", pane.filter_recursive_matched.into()),
                ("scanned", pane.filter_recursive_scanned.into()),
            ],
        )
    } else if pane.is_filter_active() && pane.load_state.is_loading() {
        tr_with(
            "pane-filter-match-count-loading",
            &[
                ("matches", match_count.into()),
                ("total", total_count.into()),
            ],
        )
    } else if pane.is_filter_active() {
        tr_with(
            "pane-filter-match-count",
            &[
                ("matches", match_count.into()),
                ("total", total_count.into()),
            ],
        )
    } else if pane.load_state.is_loading() {
        tr_with(
            "pane-filter-total-count-loading",
            &[("total", total_count.into())],
        )
    } else {
        tr_with("pane-filter-total-count", &[("total", total_count.into())])
    };

    let active_chips = filter_chips(&pane.filter_model);
    let facet_chips = filter_facet_chips(pane_idx, pane);
    let has_filter_details = !active_chips.is_empty()
        || !facet_chips.is_empty()
        || !pane.filter_warnings.is_empty()
        || pane.filter_recursive_running;
    let primary_row = row![input, text(count_text).size(11)]
        .spacing(8)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill);
    let mut actions = iced::widget::Row::new()
        .spacing(4)
        .align_y(iced::Alignment::Center);
    if pane.filter_recursive_running {
        actions = actions.push(
            button(text(tr("pane-filter-cancel")).size(11))
                .padding([2, 8])
                .on_press(Message::Pane(pane_idx, PaneMessage::CancelRecursiveFilter)),
        );
    }
    actions = actions.push(
        button(text(tr("filter-date-range-toggle")).size(11))
            .padding([2, 8])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::ToggleDateRangePicker)),
    );
    actions = actions.push(
        button(text(tr("filter-gps-bounds-toggle")).size(11))
            .padding([2, 8])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::ToggleGpsBoundsPicker)),
    );
    let top: Element<'_, Message> = if pane_available_width(state, pane_idx) < 420.0 {
        column![primary_row, actions].spacing(2).into()
    } else {
        row![primary_row, actions]
            .spacing(6)
            .align_y(iced::Alignment::Center)
            .into()
    };
    let mut filter_content = Column::new().push(top).spacing(2);
    if !active_chips.is_empty() || !facet_chips.is_empty() || !pane.filter_warnings.is_empty() {
        let mut chip_row = iced::widget::Row::new()
            .spacing(6)
            .align_y(iced::Alignment::Center);
        for chip in active_chips {
            chip_row = chip_row.push(text(chip).size(10).color(muted));
        }
        for chip in facet_chips {
            chip_row = chip_row.push(
                button(text(chip.label).size(10))
                    .padding([1, 6])
                    .style(button::text)
                    .on_press(Message::Pane(
                        pane_idx,
                        PaneMessage::AppendFilterToken(chip.token),
                    )),
            );
        }
        if !pane.filter_warnings.is_empty() {
            chip_row = chip_row.push(
                text(tr_with(
                    "pane-filter-warning-count",
                    &[("count", pane.filter_warnings.len().into())],
                ))
                .size(10)
                .color(iced::Color::from_rgb8(190, 90, 45)),
            );
        }
        filter_content = filter_content.push(scrollable(chip_row).direction(
            scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default().width(0).scroller_width(0),
            ),
        ));
    }
    if pane.filter_date_picker_open {
        filter_content = filter_content.push(date_range_picker_row(pane_idx, pane));
    }
    if pane.filter_gps_picker_open {
        filter_content = filter_content.push(gps_bounds_picker_row(pane_idx, pane));
    }

    let height = if pane.filter_date_picker_open {
        if pane.filter_gps_picker_open {
            398.0
        } else {
            234.0
        }
    } else if pane.filter_gps_picker_open {
        218.0
    } else if pane.is_filter_active() && has_filter_details {
        52.0
    } else {
        32.0
    };

    container(filter_content)
        .padding([2, crate::views::theme::ZONE_PADDING as u16])
        .height(Length::Fixed(height))
        .width(Length::Fill)
        .style(crate::views::theme::sunken_panel_style)
        .into()
}

fn filter_chips(model: &FilterModel) -> Vec<String> {
    let mut chips = Vec::new();
    if model.scope == Scope::Recursive {
        chips.push(tr("filter-chip-scope-recursive"));
    }
    if model.content {
        chips.push(tr("filter-chip-content"));
    }
    for kind in &model.kinds {
        chips.push(tr_with(
            "filter-chip-kind",
            &[("kind", filter_kind_name(*kind).into())],
        ));
    }
    if let Some(size) = &model.size {
        match (size.min, size.max) {
            (Some(min), Some(max)) if min == max => {
                chips.push(tr_with(
                    "filter-chip-size-exact",
                    &[("size", format_size(min).into())],
                ));
            }
            (Some(min), Some(max)) => {
                chips.push(tr_with(
                    "filter-chip-size-range",
                    &[
                        ("min", format_size(min).into()),
                        ("max", format_size(max).into()),
                    ],
                ));
            }
            (Some(min), None) => {
                chips.push(tr_with(
                    "filter-chip-size-min",
                    &[("size", format_size(min).into())],
                ));
            }
            (None, Some(max)) => {
                chips.push(tr_with(
                    "filter-chip-size-max",
                    &[("size", format_size(max).into())],
                ));
            }
            (None, None) => {}
        }
    }
    if let Some(date) = &model.date {
        match (date.min, date.max) {
            (Some(min), Some(max)) => chips.push(tr_with(
                "filter-chip-date-range",
                &[
                    ("start", iris_search::token::format_date(min).into()),
                    ("end", iris_search::token::format_date(max).into()),
                ],
            )),
            (Some(min), None) => chips.push(tr_with(
                "filter-chip-date-after",
                &[("date", iris_search::token::format_date(min).into())],
            )),
            (None, Some(max)) => chips.push(tr_with(
                "filter-chip-date-before",
                &[("date", iris_search::token::format_date(max).into())],
            )),
            (None, None) => {}
        }
    }
    if let Some(camera) = model.camera.as_deref() {
        chips.push(tr_with("filter-chip-camera", &[("camera", camera.into())]));
    }
    if let Some(lens) = model.lens.as_deref() {
        chips.push(tr_with("filter-chip-lens", &[("lens", lens.into())]));
    }
    match &model.gps {
        GpsFilter::Any => {}
        GpsFilter::Present => chips.push(tr("filter-chip-gps-present")),
        GpsFilter::Absent => chips.push(tr("filter-chip-gps-absent")),
        GpsFilter::Bounds(_) => chips.push(tr("filter-chip-gps-bounds")),
    }
    chips
}

struct FilterFacetChip {
    label: String,
    token: String,
}

fn filter_facet_chips(pane_idx: usize, pane: &PaneState) -> Vec<FilterFacetChip> {
    let mut chips = Vec::new();
    for (&kind, &count) in &pane.facet_counts.kind_counts {
        if count == 0 || pane.filter_model.kinds.contains(&kind) {
            continue;
        }
        let label = tr_with(
            "filter-chip-kind",
            &[("kind", filter_kind_name(kind).into())],
        );
        chips.push(FilterFacetChip {
            label: facet_label(&label, count),
            token: format!("kind:{}", filter_kind_name(kind)),
        });
    }

    if pane.filter_model.size.is_none() {
        push_size_facet(
            &mut chips,
            pane.facet_counts.small_files,
            tr_with("filter-chip-size-max", &[("size", format_size(MIB).into())]),
            format!("size:<{MIB}"),
        );
        push_size_facet(
            &mut chips,
            pane.facet_counts.medium_files,
            tr_with(
                "filter-chip-size-range",
                &[
                    ("min", format_size(MIB).into()),
                    ("max", format_size(100 * MIB).into()),
                ],
            ),
            format!("size:{MIB}..{}", 100 * MIB),
        );
        push_size_facet(
            &mut chips,
            pane.facet_counts.large_files,
            tr_with(
                "filter-chip-size-min",
                &[("size", format_size(100 * MIB).into())],
            ),
            format!("size:>{}", 100 * MIB),
        );
    }

    chips
        .into_iter()
        .take(if pane_idx == 0 { 8 } else { 6 })
        .collect()
}

const MIB: u64 = 1024 * 1024;

fn push_size_facet(chips: &mut Vec<FilterFacetChip>, count: usize, label: String, token: String) {
    if count > 0 {
        chips.push(FilterFacetChip {
            label: facet_label(&label, count),
            token,
        });
    }
}

fn facet_label(label: &str, count: usize) -> String {
    tr_with(
        "filter-facet-chip",
        &[("label", label.into()), ("count", count.into())],
    )
}

fn filter_kind_name(kind: IndexedKind) -> &'static str {
    match kind {
        IndexedKind::File => "file",
        IndexedKind::Directory => "folder",
        IndexedKind::Image => "image",
        IndexedKind::Video => "video",
        IndexedKind::Pdf => "pdf",
        IndexedKind::Other => "other",
    }
}

fn retry_directory_message(pane_idx: usize) -> Message {
    Message::Pane(pane_idx, PaneMessage::RetryDirectory)
}

fn partial_listing_error_text(message: &str) -> String {
    tr_with(
        "pane-partial-load-error",
        &[("error", message.to_owned().into())],
    )
}

fn full_pane_error(state: &AppState, pane_idx: usize, message: &str) -> Element<'static, Message> {
    let pane = state.pane(pane_idx);
    // A folder that was deleted or a volume that vanished would otherwise be a dead end.
    let parent_index = pane.breadcrumb_segments.len().checked_sub(2);
    let up_button = parent_index.map(|parent| {
        button(
            row![
                crate::views::theme::icon("\u{E5D8}").size(14),
                text(tr("toolbar-up")).size(12),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .padding([7, 14])
        .style(button::secondary)
        .on_press(Message::Pane(
            pane_idx,
            PaneMessage::NavigateToBreadcrumb(parent),
        ))
    });
    container(
        column![
            crate::views::theme::icon("\u{F8B6}")
                .size(36)
                .style(|theme| iced::widget::text::Style {
                    color: Some(theme.extended_palette().danger.base.color),
                }),
            text(tr_with(
                "pane-error",
                &[("error", message.to_owned().into())]
            ))
            .size(14),
            text(app_runtime().format_display_path(&pane.current_path))
                .size(11)
                .color(crate::views::theme::muted_color(&crate::app::theme(state))),
            button(
                row![
                    crate::views::theme::icon("\u{E5D5}").size(14),
                    text(tr("pane-retry")).size(12),
                ]
                .spacing(6)
                .align_y(iced::Alignment::Center),
            )
            .padding([7, 14])
            .on_press(retry_directory_message(pane_idx)),
        ]
        .push(up_button)
        .spacing(12)
        .align_x(iced::Alignment::Center),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .into()
}

fn pane_listing_content(state: &AppState, pane_idx: usize, compact: bool) -> Element<'_, Message> {
    let pane = state.pane(pane_idx);
    if pane.entries.is_empty() && pane.load_state.is_loading() {
        pane_state_placeholder("\u{E88B}", tr("pane-loading"))
    } else if pane.entries.is_empty() {
        pane_state_placeholder("\u{E2C7}", tr("pane-empty-directory"))
    } else if pane.is_filter_active() && pane.visible_indices().is_empty() {
        pane_state_placeholder("\u{E8F5}", tr("pane-filter-empty"))
    } else {
        match pane.view_mode {
            ViewMode::List => view_pane_list(state, pane_idx, compact),
            ViewMode::Grid => view_pane_grid(state, pane_idx),
        }
    }
}

fn partial_listing_error_notice(pane_idx: usize, message: &str) -> Element<'static, Message> {
    container(
        row![
            crate::views::theme::icon("\u{F8B6}")
                .size(16)
                .style(|theme: &iced::Theme| iced::widget::text::Style {
                    color: Some(theme.extended_palette().warning.base.color),
                }),
            text(partial_listing_error_text(message))
                .size(12)
                .width(Length::Fill),
            button(
                row![
                    crate::views::theme::icon("\u{E5D5}").size(14),
                    text(tr("pane-retry")).size(12),
                ]
                .spacing(6)
                .align_y(iced::Alignment::Center),
            )
            .padding([5, 10])
            .style(button::secondary)
            .on_press(retry_directory_message(pane_idx)),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([6, 10])
    .style(|theme: &iced::Theme| {
        let palette = theme.extended_palette();
        container::Style {
            background: Some(iced::Background::Color(palette.warning.weak.color)),
            border: iced::Border {
                color: palette.warning.base.color,
                width: 1.0,
                radius: 4.0.into(),
            },
            ..Default::default()
        }
    })
    .into()
}

pub(super) fn view_pane_content(state: &AppState, pane_idx: usize) -> Element<'_, Message> {
    let pane = state.pane(pane_idx);
    let compact = is_compact_layout(state);
    let is_pane_drop_target =
        state.dnd_state.target() == Some(&DndTarget::PaneDirectory { pane: pane_idx });

    let breadcrumb = view_pane_breadcrumb_bar(state, pane_idx);
    let tab_bar = view_tab_bar(state, pane_idx);
    let filter_bar = view_filter_bar(state, pane_idx);

    let content: Element<'_, Message> = match &pane.load_state {
        PaneLoadState::Failed { message } | PaneLoadState::PartialFailure { message }
            if pane.entries.is_empty() =>
        {
            full_pane_error(state, pane_idx, message)
        }
        PaneLoadState::Failed { message } => full_pane_error(state, pane_idx, message),
        PaneLoadState::PartialFailure { message } => column![
            partial_listing_error_notice(pane_idx, message),
            pane_listing_content(state, pane_idx, compact),
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into(),
        _ => pane_listing_content(state, pane_idx, compact),
    };

    let content_container = container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .clip(true)
        .style(move |theme: &iced::Theme| {
            if is_pane_drop_target {
                crate::views::theme::sidebar_drop_target_style(theme)
            } else {
                container::Style::default()
            }
        });
    let pane_drop_area: Element<'_, Message> = mouse_area(content_container)
        .on_enter(Message::DragHover(DndTarget::PaneDirectory {
            pane: pane_idx,
        }))
        .on_move(move |_| Message::DragHover(DndTarget::PaneDirectory { pane: pane_idx }))
        .on_exit(Message::DragLeave(DndTarget::PaneDirectory {
            pane: pane_idx,
        }))
        .into();

    if state.dual_pane_enabled {
        let run_for_pane = |message: Message| Message::ActivatePaneAndRun {
            pane: pane_idx,
            message: Box::new(message),
        };
        let nav_buttons = row![
            toolbar_icon_with_tip(
                "\u{E5C4}",
                tr("toolbar-back"),
                if pane.can_go_back() {
                    Some(run_for_pane(NavigationMessage::Back.into()))
                } else {
                    None
                },
            ),
            toolbar_icon_with_tip(
                "\u{E5C8}",
                tr("toolbar-forward"),
                if pane.can_go_forward() {
                    Some(run_for_pane(NavigationMessage::Forward.into()))
                } else {
                    None
                },
            ),
            toolbar_icon_with_tip(
                "\u{E5D8}",
                tr("toolbar-up"),
                Some(run_for_pane(NavigationMessage::Up.into()))
            ),
            toolbar_icon_with_tip(
                "\u{E5D5}",
                tr("toolbar-refresh"),
                Some(run_for_pane(Message::Refresh))
            ),
        ]
        .spacing(1)
        .align_y(iced::Alignment::Center);

        let has_selection = !pane.selected_indices.is_empty();
        let has_single = pane.selected_indices.len() == 1;
        let single_index = if has_single {
            pane.selected_indices.iter().copied().next()
        } else {
            None
        };
        let can_mutate = state.pending_operation.is_none() && state.active_dialog.is_none();
        let action_buttons = row![
            toolbar_icon_with_tip(
                "\u{E9A2}",
                tr("common-rename"),
                if has_single && can_mutate {
                    single_index.map(|index| run_for_pane(Message::Rename(index)))
                } else if has_selection && can_mutate {
                    Some(run_for_pane(Message::BatchRenameSelected))
                } else {
                    None
                }
            ),
            toolbar_icon_with_tip(
                "\u{E92E}",
                tr("common-delete"),
                if has_selection && can_mutate {
                    Some(run_for_pane(Message::DeleteSelected))
                } else {
                    None
                }
            ),
            toolbar_icon_with_tip(
                "\u{E2CC}",
                tr("toolbar-new-folder"),
                can_mutate.then(|| run_for_pane(Message::CreateFolder))
            ),
        ]
        .spacing(1)
        .align_y(iced::Alignment::Center);

        let sort_picker = pick_list(SortKey::ALL.as_slice(), Some(pane.sort_key), {
            let pane_index = pane_idx;
            move |key| Message::Pane(pane_index, PaneMessage::SetSortKey(key))
        })
        .text_size(11)
        .padding([2, 4]);

        let view_buttons = row![
            sort_picker,
            toolbar_icon_with_tip(
                if pane.sort_order == SortOrder::Ascending {
                    "\u{E5D8}"
                } else {
                    "\u{E5DB}"
                },
                tr("toolbar-sort-order"),
                Some(Message::Pane(pane_idx, PaneMessage::ToggleSortOrder)),
            ),
            toolbar_icon_with_tip(
                match pane.view_mode {
                    ViewMode::Grid => "\u{E8EF}",
                    ViewMode::List => "\u{E9B0}",
                },
                tr("toolbar-view-mode"),
                Some(Message::Pane(
                    pane_idx,
                    PaneMessage::SetViewMode(match pane.view_mode {
                        ViewMode::Grid => ViewMode::List,
                        ViewMode::List => ViewMode::Grid,
                    })
                )),
            ),
            toolbar_icon_with_tip(
                if state.show_hidden_files {
                    "\u{E8F4}"
                } else {
                    "\u{E8F5}"
                },
                tr("toolbar-hidden-files"),
                Some(run_for_pane(Message::ToggleHiddenFiles)),
            ),
        ]
        .spacing(1)
        .align_y(iced::Alignment::Center);

        let (copy_tip, move_tip) = if pane_idx == 0 {
            (tr("pane-copy-right"), tr("pane-move-right"))
        } else {
            (tr("pane-copy-left"), tr("pane-move-left"))
        };
        let cross_buttons = row![
            toolbar_icon_with_tip(
                "\u{E173}",
                copy_tip,
                if has_selection && can_mutate {
                    Some(run_for_pane(Message::CopyToOtherPane))
                } else {
                    None
                }
            ),
            toolbar_icon_with_tip(
                "\u{E1FF}",
                move_tip,
                if has_selection && can_mutate {
                    Some(run_for_pane(Message::MoveToOtherPane))
                } else {
                    None
                }
            ),
        ]
        .spacing(1)
        .align_y(iced::Alignment::Center);

        let right_group: Element<'_, Message> = row![view_buttons, cross_buttons]
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .into();

        let pane_toolbar_width = pane_available_width(state, pane_idx);

        let pane_toolbar: Element<'_, Message> = mouse_area(toolbar_wrap(
            nav_buttons.into(),
            action_buttons.into(),
            right_group,
            4.0,
            [2, 4],
            pane_toolbar_width,
        ))
        .on_press(Message::SetActivePane(pane_idx))
        .into();

        column![
            tab_bar,
            pane_toolbar,
            breadcrumb,
            filter_bar,
            pane_drop_area
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else {
        column![tab_bar, breadcrumb, filter_bar, pane_drop_area]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

fn pane_state_placeholder(icon: &'static str, label: String) -> Element<'static, Message> {
    container(
        column![
            crate::views::theme::icon(icon)
                .size(38)
                .style(crate::views::theme::muted_text_style),
            text(label)
                .size(13)
                .style(crate::views::theme::muted_text_style),
        ]
        .spacing(10)
        .align_x(iced::Alignment::Center),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .into()
}

#[cfg(test)]
mod partial_listing_view_tests {
    use super::*;
    use iced::advanced::widget::Tree;

    fn contains_tag(tree: &Tree, tag: iced::advanced::widget::tree::Tag) -> bool {
        tree.tag == tag || tree.children.iter().any(|child| contains_tag(child, tag))
    }

    #[test]
    fn partial_remote_failures_keep_list_and_grid_visible_but_empty_failures_do_not() {
        crate::i18n::initialize(Some("en"));
        let notice = partial_listing_error_text("second page denied");
        assert!(notice.to_lowercase().contains("incomplete"));
        assert!(notice.contains("second page denied"));
        assert!(matches!(
            retry_directory_message(0),
            Message::Pane(0, PaneMessage::RetryDirectory)
        ));

        for view_mode in [ViewMode::List, ViewMode::Grid] {
            let mut state = AppState::default();
            let pane = state.pane_mut(0);
            pane.current_path = "/tmp".into();
            pane.view_mode = view_mode.clone();
            pane.replace_entries(vec![crate::test_support::tmp_entry("partial.jpg")]);
            pane.load_state = PaneLoadState::PartialFailure {
                message: "second page denied".into(),
            };

            let list_widget_tag = {
                let listing = view_pane_list(&state, 0, false);
                Tree::new(&listing).tag
            };
            {
                let content = view_pane_content(&state, 0);
                let tree = Tree::new(&content);
                assert!(
                    contains_tag(&tree, list_widget_tag),
                    "partial failure hid the {view_mode:?} listing"
                );
            }

            let pane = state.pane_mut(0);
            pane.replace_entries(Vec::new());
            pane.load_state = PaneLoadState::Failed {
                message: "first page denied".into(),
            };
            let content = view_pane_content(&state, 0);
            let tree = Tree::new(&content);
            assert!(
                !contains_tag(&tree, list_widget_tag),
                "failure without results should use the full-pane error"
            );
        }
    }
}
