use super::*;

pub(super) fn build_grid_rows(
    state: &AppState,
    pane_idx: usize,
    offset_y: f32,
    viewport_height: f32,
) -> Vec<(u64, f32, Element<'_, Message>)> {
    use crate::views::theme;

    let pane = state.pane(pane_idx);
    let active_theme = crate::app::theme(state);
    let muted = theme::muted_color(&active_theme);
    let mut rows = Vec::<(u64, f32, Element<'_, Message>)>::new();
    let items_per_row = grid_items_per_row_for_pane(state, pane_idx);
    let folder_cell_est_width = 110.0_f32;
    let folders_per_row = items_per_row;

    let folders = pane.visible_folder_indices();
    let files = pane.visible_file_indices();

    let folder_row_count = folders.len().div_ceil(folders_per_row);
    let folder_window = fixed_row_window(
        offset_y,
        viewport_height,
        state.window_height,
        folder_row_count,
        GRID_FOLDER_ROW_HEIGHT,
        0.0,
        velocity_overscan(GRID_WINDOW_OVERSCAN_ROWS, pane.scroll_velocity_y),
    );

    if !folders.is_empty() {
        for row_index in folder_window.start..folder_window.end {
            let start = row_index * folders_per_row;
            let end = (start + folders_per_row).min(folders.len());
            let chunk = &folders[start..end];
            let mut row_widget = Row::new().spacing(2);
            for &index in chunk {
                let Some(entry) = pane.entry(index) else {
                    continue;
                };
                let is_selected = pane.selected_indices.contains(&index);
                let is_focused = pane.focused_index == Some(index);
                let is_drop_target = entry.is_type_known
                    && entry.is_dir
                    && state.dnd_state.target()
                        == Some(&DndTarget::Entry {
                            pane: pane_idx,
                            key: entry.object_ref.key.clone(),
                        });

                let style = if is_drop_target {
                    button::success
                } else if is_selected {
                    button::primary
                } else if is_focused {
                    button::secondary
                } else {
                    button::text
                };

                let press_msg = if pane_idx == 0 {
                    Message::Pane(pane_idx, PaneMessage::SelectItem(index))
                } else {
                    Message::Pane(pane_idx, PaneMessage::NavigateTo(index))
                };

                let display_name = if entry.name.chars().count() > 16 {
                    truncate_with_ellipsis(&entry.name, 14)
                } else {
                    entry.name.clone()
                };
                let folder_icon: Element<'_, Message> = if entry.is_type_known {
                    theme::icon("\u{E2C7}").size(16).into()
                } else {
                    text("?").size(14).color(muted).into()
                };
                let mut folder_content = iced::widget::row![
                    folder_icon,
                    text(display_name).size(11).width(Length::Fill)
                ]
                .spacing(4);
                if entry.is_type_known && entry.is_symlink {
                    folder_content =
                        folder_content.push(theme::icon("\u{E157}").size(10).color(muted));
                }
                let folder_content = folder_content.align_y(iced::Alignment::Center);

                let cell = mouse_area(
                    button(folder_content)
                        .on_press(press_msg)
                        .width(Length::Fixed(folder_cell_est_width))
                        .height(Length::Fixed(28.0))
                        .padding([2, 6])
                        .style(style),
                )
                .on_press(Message::DragStart {
                    pane: pane_idx,
                    index,
                })
                .on_enter(Message::DragHover(DndTarget::Entry {
                    pane: pane_idx,
                    key: entry.object_ref.key.clone(),
                }))
                .on_exit(Message::DragLeave(DndTarget::Entry {
                    pane: pane_idx,
                    key: entry.object_ref.key.clone(),
                }))
                .on_right_press(Message::OpenItemContextMenu {
                    pane: pane_idx,
                    index,
                });

                row_widget = row_widget.push(cell);
            }
            rows.push((
                0x1000_0000_0000_0000 | row_index as u64,
                row_index as f32 * GRID_FOLDER_ROW_HEIGHT,
                container(row_widget)
                    .height(Length::Fixed(GRID_FOLDER_ROW_HEIGHT))
                    .width(Length::Fill)
                    .into(),
            ));
        }

        if !files.is_empty() {
            rows.push((
                0x1800_0000_0000_0000,
                folder_row_count as f32 * GRID_FOLDER_ROW_HEIGHT,
                container(iced::widget::rule::horizontal(1))
                    .height(Length::Fixed(GRID_SECTION_SEPARATOR_HEIGHT))
                    .width(Length::Fill)
                    .into(),
            ));
        }
    }

    let separator_height = if !folders.is_empty() && !files.is_empty() {
        GRID_SECTION_SEPARATOR_HEIGHT
    } else {
        0.0
    };
    let file_section_top = folder_row_count as f32 * GRID_FOLDER_ROW_HEIGHT + separator_height;
    let file_row_count = files.len().div_ceil(items_per_row);
    let file_window = fixed_row_window(
        offset_y,
        viewport_height,
        state.window_height,
        file_row_count,
        GRID_FILE_ROW_HEIGHT,
        file_section_top,
        velocity_overscan(GRID_WINDOW_OVERSCAN_ROWS, pane.scroll_velocity_y),
    );

    for row_index in file_window.start..file_window.end {
        let start = row_index * items_per_row;
        let end = (start + items_per_row).min(files.len());
        let chunk = &files[start..end];
        let mut row_widget = Row::new().spacing(4);
        for &index in chunk {
            let Some(entry) = pane.entry(index) else {
                continue;
            };
            let is_selected = pane.selected_indices.contains(&index);
            let is_focused = pane.focused_index == Some(index);

            let style = if is_selected {
                button::primary
            } else if is_focused {
                button::secondary
            } else {
                button::text
            };

            let thumb_element: Element<'_, Message> = if entry.is_inaccessible {
                container(theme::icon("\u{E899}").size(36).color(Color {
                    r: 0.55,
                    g: 0.35,
                    b: 0.35,
                    a: 1.0,
                }))
                .width(Length::Fixed(theme::GRID_THUMB_SIZE))
                .height(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_x(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_y(Length::Fixed(theme::GRID_THUMB_SIZE))
                .into()
            } else if !entry.is_type_known {
                container(text("?").size(30).color(Color {
                    r: 0.55,
                    g: 0.55,
                    b: 0.55,
                    a: 1.0,
                }))
                .width(Length::Fixed(theme::GRID_THUMB_SIZE))
                .height(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_x(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_y(Length::Fixed(theme::GRID_THUMB_SIZE))
                .into()
            } else if let Some(thumbnail) = state
                .thumbnail_cache
                .get(&crate::state::ThumbnailCacheKey::from_entry(entry))
            {
                iced::widget::image(thumbnail.handle.clone())
                    .width(Length::Fixed(theme::GRID_THUMB_SIZE))
                    .height(Length::Fixed(theme::GRID_THUMB_SIZE))
                    .content_fit(iced::ContentFit::Contain)
                    .into()
            } else {
                container(theme::icon("\u{E873}").size(36).color(Color {
                    r: 0.45,
                    g: 0.45,
                    b: 0.45,
                    a: 1.0,
                }))
                .width(Length::Fixed(theme::GRID_THUMB_SIZE))
                .height(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_x(Length::Fixed(theme::GRID_THUMB_SIZE))
                .center_y(Length::Fixed(theme::GRID_THUMB_SIZE))
                .into()
            };

            let display_name = if entry.name.chars().count() > 14 {
                truncate_with_ellipsis(&entry.name, 12)
            } else {
                entry.name.clone()
            };

            let mut cell_content = iced::widget::column![
                container(thumb_element)
                    .width(Length::Fixed(theme::GRID_THUMB_SIZE))
                    .height(Length::Fixed(theme::GRID_THUMB_SIZE))
                    .center_x(Length::Fixed(theme::GRID_THUMB_SIZE))
                    .center_y(Length::Fixed(theme::GRID_THUMB_SIZE)),
                text(display_name).size(11).center(),
            ]
            .spacing(2)
            .align_x(iced::Alignment::Center);

            if pane.filter_model.scope == iris_search::filter::Scope::Recursive {
                if let Some(relative_parent) = relative_parent_label(&pane.current_path, entry) {
                    cell_content = cell_content.push(
                        text(truncate_with_ellipsis(&relative_parent, 18))
                            .size(9)
                            .color(muted)
                            .center(),
                    );
                }
            }

            if let Some(size) = entry.size {
                cell_content =
                    cell_content.push(text(format_size(size)).size(9).color(muted).center());
            }

            let file_btn = button(
                container(cell_content)
                    .width(Length::Fixed(theme::GRID_CELL_WIDTH))
                    .height(Length::Fixed(theme::GRID_CELL_HEIGHT))
                    .center_x(Length::Fixed(theme::GRID_CELL_WIDTH)),
            )
            .padding(4)
            .style(style);
            let file_btn = if entry.is_inaccessible {
                file_btn
            } else {
                file_btn.on_press(Message::Pane(pane_idx, PaneMessage::SelectItem(index)))
            };
            let cell = if entry.is_inaccessible {
                mouse_area(file_btn).on_press(Message::SetActivePane(pane_idx))
            } else {
                mouse_area(file_btn).on_press(Message::DragStart {
                    pane: pane_idx,
                    index,
                })
            }
            .on_right_press(Message::OpenItemContextMenu {
                pane: pane_idx,
                index,
            });

            row_widget = row_widget.push(cell);
        }
        rows.push((
            0x2000_0000_0000_0000 | row_index as u64,
            file_section_top + row_index as f32 * GRID_FILE_ROW_HEIGHT,
            container(row_widget)
                .height(Length::Fixed(GRID_FILE_ROW_HEIGHT))
                .width(Length::Fill)
                .into(),
        ));
    }

    rows
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FixedRowWindow {
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) fn fixed_row_window(
    scroll_y: f32,
    viewport_height: f32,
    fallback_window_height: f32,
    total_rows: usize,
    row_height: f32,
    section_top: f32,
    overscan_rows: usize,
) -> FixedRowWindow {
    if total_rows == 0 {
        return FixedRowWindow { start: 0, end: 0 };
    }

    let viewport_height = if viewport_height > 1.0 {
        viewport_height
    } else {
        (fallback_window_height - 220.0).max(row_height)
    };
    let section_height = total_rows as f32 * row_height;
    let overscan_px = overscan_rows as f32 * row_height;
    let viewport_start = scroll_y.max(0.0);
    let viewport_end = viewport_start + viewport_height;

    if viewport_end + overscan_px < section_top {
        return FixedRowWindow { start: 0, end: 0 };
    }
    if viewport_start > section_top + section_height + overscan_px {
        return FixedRowWindow { start: 0, end: 0 };
    }

    let local_scroll = (viewport_start - section_top).max(0.0);
    let first_visible = (local_scroll / row_height).floor().max(0.0) as usize;
    let visible_rows = (viewport_height / row_height).ceil().max(1.0) as usize + 1;
    let start = first_visible
        .saturating_sub(overscan_rows)
        .min(total_rows.saturating_sub(1));
    let end = (first_visible + visible_rows + overscan_rows).min(total_rows);

    FixedRowWindow {
        start,
        end: end.max(start + 1).min(total_rows),
    }
}
