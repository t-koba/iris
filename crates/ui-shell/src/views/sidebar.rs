//! System section (places, volumes, connections) and user groups. User groups can be renamed, collapsed
//! and reordered by drag and drop; the running jobs are listed at the bottom.

use crate::format::truncate_with_ellipsis;
use crate::i18n::{tr, tr_with};
use crate::messages::{
    ConnectionMessage, JobMessage, Message, PaneMessage, SettingsMessage, SftpMessage,
    SidebarMessage,
};
use crate::state::{AppState, SidebarDropTarget};
use crate::state::{JobDisplayInfo, MoveInspection};
use crate::views::theme;
use iced::widget::{
    button, container, mouse_area, scrollable, space, text, text_input, tooltip, Column, Row,
};
use iced::{Color, Element, Length};
use iris_core_domain::types::transfer::JobState;

/// Leaves room for the macOS title bar.
const TITLEBAR_TOP_PADDING: f32 = 32.0;

pub fn view_sidebar(state: &AppState) -> Element<'_, Message> {
    let muted = theme::muted_color(&crate::app::theme(state));

    // On macOS the sidebar toggle sits to the right of the traffic lights.
    let mut content = Column::new().spacing(2);
    if cfg!(target_os = "macos") {
        let toggle_btn = button(
            container(theme::icon("\u{E5D2}").size(16).center())
                .center_x(Length::Fixed(theme::TOOLBAR_ICON_BTN))
                .center_y(Length::Fixed(theme::TOOLBAR_ICON_BTN)),
        )
        .padding(0)
        .style(theme::toolbar_icon_button_style)
        .on_press(SidebarMessage::ToggleVisibility.into());

        content = content.push(
            container(
                Row::new()
                    .push(space::horizontal().width(Length::Fixed(76.0 + theme::ZONE_PADDING)))
                    .push(toggle_btn)
                    .align_y(iced::Alignment::Center),
            )
            .height(Length::Fixed(TITLEBAR_TOP_PADDING))
            .center_y(Length::Fixed(TITLEBAR_TOP_PADDING)),
        );
    }

    for (group_idx, group) in state.sidebar_groups.iter().enumerate() {
        if !group.is_system() {
            continue;
        }
        let collapse_icon = if group.collapsed {
            "\u{E5CC}"
        } else {
            "\u{E5CF}"
        }; // chevron_right / expand_more

        // System groups cannot be renamed or reordered.
        let header = Row::new()
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .push(
                button(theme::icon(collapse_icon).size(10))
                    .on_press(SidebarMessage::ToggleGroupCollapsed(group_idx).into())
                    .padding([2, 4])
                    .style(button::text),
            )
            .push(
                button(
                    text(truncate_with_ellipsis(&group.display_name(), 24))
                        .size(11)
                        .color(muted),
                )
                .on_press(SidebarMessage::ToggleGroupCollapsed(group_idx).into())
                .padding([2, 0])
                .style(button::text),
            );

        content = content.push(container(header).padding([2, 8]).width(Length::Fill));

        if !group.collapsed {
            if group.items.is_empty() {
                content = content.push(
                    container(text(tr("sidebar-empty")).size(11).color(muted)).padding([2, 28]),
                );
            } else {
                for (item_idx, item) in group.items.iter().enumerate() {
                    content = content.push(system_item_row(state, group_idx, item_idx, item));
                }
            }
        }
    }

    if let Some(group) = saved_sftp_group(state, muted) {
        content = content.push(group);
    }
    content = content.push(iced::widget::Space::new().height(theme::SECTION_SPACING));

    let user_groups: Vec<(usize, &crate::state::SidebarGroup)> = state
        .sidebar_groups
        .iter()
        .enumerate()
        .filter(|(_, g)| !g.is_system())
        .collect();

    let is_dragging_item = state.sidebar_dragging_item.is_some();
    let is_dragging_group = state.sidebar_dragging_group.is_some();
    let is_dragging = is_dragging_item || is_dragging_group;

    for &(group_idx, group) in &user_groups {
        let is_renaming = state.sidebar_renaming_group == Some(group_idx);
        let collapse_icon = if group.collapsed {
            "\u{E5CC}"
        } else {
            "\u{E5CF}"
        }; // chevron_right / expand_more

        let is_group_drop_target = is_dragging_group
            && state.sidebar_drop_target == Some(SidebarDropTarget::BeforeGroup(group_idx));

        let header: Element<'_, Message> = if is_renaming {
            let input = text_input(
                &tr("sidebar-group-name-placeholder"),
                &state.sidebar_rename_input,
            )
            .on_input(|value| SidebarMessage::RenameInput(value).into())
            .on_submit(
                SidebarMessage::ConfirmRenameGroup(state.sidebar_rename_input.clone()).into(),
            )
            .padding([2, 4])
            .size(11)
            .width(Length::Fill);

            Row::new()
                .spacing(2)
                .align_y(iced::Alignment::Center)
                .push(input)
                .push(
                    button(theme::icon("\u{E5CA}").size(10))
                        .on_press(
                            SidebarMessage::ConfirmRenameGroup(state.sidebar_rename_input.clone())
                                .into(),
                        )
                        .padding([2, 4])
                        .style(button::text),
                )
                .push(
                    button(theme::icon("\u{E888}").size(10))
                        .on_press(SidebarMessage::CancelRenameGroup.into())
                        .padding([2, 4])
                        .style(button::text),
                )
                .into()
        } else {
            let drag_handle: Element<'_, Message> = mouse_area(
                container(theme::icon("\u{E945}").size(11).color(muted)).padding([2, 2]),
            )
            .on_press(SidebarMessage::DragGroup(group_idx).into())
            .into();

            let mut row = Row::new()
                .spacing(4)
                .align_y(iced::Alignment::Center)
                .push(drag_handle)
                .push(
                    button(theme::icon(collapse_icon).size(10))
                        .on_press(SidebarMessage::ToggleGroupCollapsed(group_idx).into())
                        .padding([2, 4])
                        .style(button::text),
                )
                .push(
                    button(
                        text(truncate_with_ellipsis(&group.display_name(), 18))
                            .size(11)
                            .color(muted),
                    )
                    .on_press(SidebarMessage::ToggleGroupCollapsed(group_idx).into())
                    .padding([2, 0])
                    .style(button::text),
                )
                .push(iced::widget::space::horizontal());

            row = row.push(
                button(theme::icon("\u{F097}").size(9))
                    .on_press(SidebarMessage::BeginRenameGroup(group_idx).into())
                    .padding([2, 3])
                    .style(button::text),
            );

            row = row.push(
                button(theme::icon("\u{E145}").size(11))
                    .on_press(SidebarMessage::AddCurrentPathToGroup(group_idx).into())
                    .padding([2, 6])
                    .style(button::text),
            );

            row.into()
        };

        let header_container = container(header).padding([2, 8]).width(Length::Fill);
        let header_elem: Element<'_, Message> = if is_group_drop_target {
            container(header_container)
                .style(theme::sidebar_drop_target_style)
                .width(Length::Fill)
                .into()
        } else {
            header_container.into()
        };

        // While dragging, a mouse_area detects the drop target.
        if is_dragging_group {
            content = content.push(
                mouse_area(header_elem)
                    .on_enter(
                        SidebarMessage::DragOver(Some(SidebarDropTarget::BeforeGroup(group_idx)))
                            .into(),
                    )
                    .on_exit(SidebarMessage::DragOver(None).into())
                    .on_release(SidebarMessage::Drop.into()),
            );
        } else {
            content = content.push(header_elem);
        }

        if !group.collapsed {
            if group.items.is_empty() {
                // Empty groups still accept drops.
                let empty_elem: Element<'_, Message> =
                    container(text(tr("sidebar-empty")).size(11).color(muted))
                        .padding([2, 28])
                        .width(Length::Fill)
                        .into();
                if is_dragging_item {
                    let is_target = state.sidebar_drop_target
                        == Some(SidebarDropTarget::ItemPosition {
                            group: group_idx,
                            position: 0,
                        });
                    let elem = if is_target {
                        container(empty_elem)
                            .style(theme::sidebar_drop_target_style)
                            .width(Length::Fill)
                            .into()
                    } else {
                        empty_elem
                    };
                    content = content.push(
                        mouse_area(elem)
                            .on_enter(
                                SidebarMessage::DragOver(Some(SidebarDropTarget::ItemPosition {
                                    group: group_idx,
                                    position: 0,
                                }))
                                .into(),
                            )
                            .on_exit(SidebarMessage::DragOver(None).into())
                            .on_release(SidebarMessage::Drop.into()),
                    );
                } else {
                    content = content.push(empty_elem);
                }
            } else {
                for (item_idx, item) in group.items.iter().enumerate() {
                    content = content.push(user_item_row(
                        state,
                        group_idx,
                        item_idx,
                        item,
                        is_dragging_item,
                    ));
                }
            }
        }
    }

    content = content.push(iced::widget::Space::new().height(theme::SECTION_SPACING));
    content = content.push(
        container(
            button(
                Row::new()
                    .spacing(4)
                    .align_y(iced::Alignment::Center)
                    .push(theme::icon("\u{E145}").size(11).color(muted))
                    .push(text(tr("sidebar-add-group")).size(11).color(muted)),
            )
            .on_press(SidebarMessage::AddGroup.into())
            .padding([4, 8])
            .width(Length::Fill)
            .style(button::text),
        )
        .padding([0, 8]),
    );

    // Catches the release anywhere in the sidebar to cancel a drag.
    let scrollable_content: Element<'_, Message> = if is_dragging {
        mouse_area(scrollable(content).height(Length::Fill))
            .on_release(SidebarMessage::DragCancel.into())
            .into()
    } else {
        scrollable(content).height(Length::Fill).into()
    };

    let mut bottom = Column::new().spacing(0);

    let active_jobs = state
        .jobs
        .iter()
        .filter(|j| matches!(j.state, JobState::Running | JobState::Paused))
        .count();
    let job_label = if active_jobs > 0 {
        tr_with("sidebar-jobs-with-count", &[("count", active_jobs.into())])
    } else {
        tr("jobs-title")
    };
    let job_btn = container(
        button(
            iced::widget::row![
                theme::icon(if state.sidebar_jobs_visible {
                    "\u{E5CF}" // expand_more
                } else {
                    "\u{E5CC}" // chevron_right
                })
                .size(11),
                text(job_label).size(13),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .on_press(SidebarMessage::ToggleJobs.into())
        .width(Length::Fill)
        .padding([6, 10])
        .style(button::text),
    )
    .padding([4, 8]);
    bottom = bottom.push(job_btn);

    if state.sidebar_jobs_visible {
        let jobs_content = view_sidebar_jobs(state);
        bottom = bottom.push(
            container(jobs_content)
                .width(Length::Fill)
                .height(Length::Fixed(theme::SIDEBAR_JOBS_MAX_HEIGHT))
                .padding([0, 4]),
        );
    }

    let settings_btn = container(
        button(
            iced::widget::row![
                theme::icon("\u{E8B8}").size(13),
                text(tr("settings-title")).size(13),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .on_press(SettingsMessage::Open.into())
        .width(Length::Fill)
        .padding([6, 10])
        .style(button::text),
    )
    .padding([4, 8]);
    bottom = bottom.push(settings_btn);

    container(
        Column::new()
            .push(scrollable_content)
            .push(bottom)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn saved_sftp_group(state: &AppState, muted: Color) -> Option<Column<'_, Message>> {
    if state.saved_sftp_locations.is_empty() {
        return None;
    }
    let mut group = Column::new()
        .spacing(2)
        .push(container(text(tr("sidebar-group-sftp")).size(11).color(muted)).padding([2, 12]));
    for location in &state.saved_sftp_locations {
        let name = location.display_name();
        let open = button(text(truncate_with_ellipsis(&name, 24)).size(13))
            .on_press_maybe(
                state
                    .can_open_saved_sftp()
                    .then(|| SftpMessage::Open(location.id.clone()).into()),
            )
            .width(Length::Fill)
            .height(Length::Fixed(theme::SIDEBAR_ROW_HEIGHT))
            .padding([6, 10])
            .style(button::text);
        group = group.push(tooltip(
            open,
            container(text(name).size(11))
                .padding([4, 8])
                .style(theme::tooltip_style),
            tooltip::Position::Right,
        ));
        if let Some(pending) = state
            .pending_sftp_open
            .as_ref()
            .filter(|pending| pending.id == location.id)
        {
            let progress = Row::new()
                .align_y(iced::Alignment::Center)
                .spacing(4)
                .push(
                    text(tr("connections-sftp-opening"))
                        .size(11)
                        .color(muted)
                        .width(Length::Fill),
                )
                .push(
                    button(text(tr("common-cancel")).size(11))
                        .on_press(SftpMessage::CancelOpen(pending.generation.clone()).into())
                        .padding([2, 4])
                        .style(button::secondary),
                );
            group = group.push(container(progress).padding([2, 10]));
        }
    }
    Some(group)
}

fn view_sidebar_jobs(state: &AppState) -> Element<'_, Message> {
    let muted = theme::muted_color(&crate::app::theme(state));

    let mut panel = Column::new().spacing(2);
    if cfg!(windows) {
        panel = panel.push(move_inspector(&state.move_inspection));
    }
    if state.jobs.is_empty() {
        return panel
            .push(
                container(text(tr("sidebar-running-jobs-empty")).size(10).color(muted))
                    .padding([4, 12]),
            )
            .into();
    }
    let mut col = Column::new().spacing(4).padding([4, 8]);
    for job in &state.jobs {
        let state_icon = match job.state {
            JobState::Running => "\u{E037}",   // play_arrow
            JobState::Paused => "\u{E034}",    // pause
            JobState::Completed => "\u{E5CA}", // check
            JobState::Failed => "\u{F8B6}",    // error
            JobState::Canceled => "\u{E888}",  // cancel
            _ => "\u{E5D3}",                   // more_horiz
        };

        let desc = if job.description.chars().count() > 20 {
            crate::format::truncate_with_ellipsis(&job.description, 18)
        } else {
            job.description.clone()
        };

        let mut row = Row::new()
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .push(theme::icon(state_icon).size(10))
            .push(text(desc).size(10).width(Length::Fill));

        match job.state {
            JobState::Running => {
                row = row.push(
                    button(theme::icon("\u{E034}").size(9)) // pause
                        .on_press(JobMessage::Pause(job.id.clone()).into())
                        .padding([1, 3])
                        .style(button::text),
                );
            }
            JobState::Paused => {
                row = row.push(
                    button(theme::icon("\u{E037}").size(9)) // play_arrow
                        .on_press(JobMessage::Resume(job.id.clone()).into())
                        .padding([1, 3])
                        .style(button::text),
                );
            }
            _ => {}
        }
        if !matches!(job.state, JobState::Completed | JobState::Canceled) {
            row = row.push(
                button(theme::icon("\u{E5CD}").size(9)) // close
                    .on_press(JobMessage::Cancel(job.id.clone()).into())
                    .padding([1, 3])
                    .style(button::text),
            );
        }

        col = col.push(row);
        if let Some(info) = job_activity(job) {
            col = col.push(text(info).size(10).color(muted));
        }
    }

    panel.push(scrollable(col).height(Length::Fill)).into()
}

fn move_inspector(inspection: &MoveInspection) -> Element<'_, Message> {
    let action = |key, message: JobMessage| {
        button(text(tr(key)).size(11))
            .padding(2)
            .style(button::text)
            .on_press(message.into())
    };
    let mut buttons = Column::new();
    if !matches!(inspection, MoveInspection::Record { .. }) {
        let mut controls = Row::new().push(action("common-close", JobMessage::CloseMoves));
        if !matches!(inspection, MoveInspection::Loading(_)) {
            controls = controls.push(action("command-refresh", JobMessage::InspectMoves));
        }
        buttons = buttons.push(controls.wrap());
    }
    let body: Element<'_, Message> = match inspection {
        MoveInspection::Closed => return action("move-records", JobMessage::InspectMoves).into(),
        MoveInspection::Loading(_) => text(tr("pane-loading")).size(11).into(),
        MoveInspection::Empty => text(tr("move-records-empty")).size(11).into(),
        MoveInspection::Unavailable => text(tr("move-records-unavailable")).size(11).into(),
        MoveInspection::Record {
            record,
            token,
            check,
        } => {
            use crate::messages::MoveAction::*;
            use crate::messages::MoveOperation::{ClearRecord, DiscardRetained, Restore};
            use crate::state::MoveCheck;
            use iris_transfer::move_recovery::VerifiedLocation;
            let selected = |key, op| action(key, JobMessage::SelectedMove(token.clone(), op));
            let note = match check {
                MoveCheck::Confirming(ClearRecord) => "move-records-clear-prompt",
                MoveCheck::Running(ClearRecord) => "move-records-clearing",
                MoveCheck::Outcome(ClearRecord, true) => "move-records-cleared",
                MoveCheck::Outcome(ClearRecord, false) => "move-records-clear-uncertain",
                MoveCheck::Confirming(DiscardRetained) => "move-records-discard-prompt",
                MoveCheck::Running(DiscardRetained) => "move-records-discarding",
                MoveCheck::Outcome(DiscardRetained, true) => "move-records-discarded",
                MoveCheck::Outcome(DiscardRetained, false) => "move-records-discard-uncertain",
                MoveCheck::Confirming(Restore) => "move-records-prompt",
                MoveCheck::Running(Restore) => "move-records-restoring",
                MoveCheck::Outcome(Restore, true) => "move-records-restored",
                MoveCheck::Outcome(Restore, false) => "move-records-uncertain",
                MoveCheck::Unchecked => "move-records-note",
                MoveCheck::Checking => "move-records-checking",
                MoveCheck::Checked(None) => "move-records-unverified",
                MoveCheck::Checked(Some(VerifiedLocation::Original)) => "move-records-at-original",
                MoveCheck::Checked(Some(VerifiedLocation::Retained)) => "move-records-at-recovery",
            };
            if !matches!(check, MoveCheck::Running(_) | MoveCheck::Confirming(_)) {
                let mut actions = Row::new()
                    .push(selected("common-close", Close))
                    .push(selected("command-refresh", Refresh));
                let reload = matches!(
                    check,
                    MoveCheck::Outcome(ClearRecord, _) | MoveCheck::Outcome(DiscardRetained, _)
                );
                if !reload && !matches!(check, MoveCheck::Checking) {
                    actions = actions.push(selected("move-records-check", Check));
                }
                if matches!(check, MoveCheck::Checked(Some(VerifiedLocation::Retained))) {
                    actions = actions.push(selected("move-records-restore", Ask(Restore)));
                    actions = actions.push(selected("move-records-discard", Ask(DiscardRetained)));
                } else if matches!(check, MoveCheck::Checked(None)) {
                    actions = actions.push(selected("move-records-discard", Ask(DiscardRetained)));
                } else if matches!(check, MoveCheck::Checked(Some(VerifiedLocation::Original))) {
                    actions = actions.push(selected("move-records-clear", Ask(ClearRecord)));
                }
                if !reload && record.has_next {
                    actions = actions.push(selected("move-records-next", Next));
                }
                buttons = buttons.push(actions.wrap());
            }
            let path = |value| text(value).size(11).wrapping(text::Wrapping::Glyph);
            let details = iced::widget::column![
                text(tr(note)).size(11),
                text(tr("move-records-original")).size(11),
                path(record.original.as_str()),
                text(tr("move-records-recovery")).size(11),
                path(record.recovery.as_str()),
            ];
            let details = if let MoveCheck::Confirming(op) = check {
                let confirm = match op {
                    Restore => "move-records-confirm",
                    ClearRecord => "move-records-confirm-clear",
                    DiscardRetained => "move-records-confirm-discard",
                };
                details.push(
                    Row::new()
                        .push(selected("common-cancel", CancelPrompt))
                        .push(selected(confirm, Confirm(*op)))
                        .wrap(),
                )
            } else {
                details
            };
            details.spacing(2).padding([0, 6]).into()
        }
    };
    iced::widget::column![
        buttons,
        container(scrollable(body).id(crate::app::ids::move_inspector_scroll_id()))
            .max_height(theme::SIDEBAR_JOBS_MAX_HEIGHT / 2.0)
    ]
    .into()
}

fn job_activity(job: &JobDisplayInfo) -> Option<String> {
    use crate::format::format_size;
    let p = &job.progress;
    if job.state == JobState::Canceled {
        return Some(tr("sidebar-job-canceled"));
    }
    if job.state == JobState::Completed || (p.bytes_completed == 0 && p.files_completed == 0) {
        return None;
    }
    let bytes = format_size(p.bytes_completed);
    // The relay counts source bytes, not installation or Move verification.
    if job.state == JobState::Running
        && p.bytes_total == Some(p.bytes_completed)
        && p.bytes_completed > 0
    {
        return Some(format!("{bytes} · {}", tr("sidebar-job-finishing")));
    }
    let mut info = match (p.bytes_total, p.files_total) {
        (Some(total), _) if total > 0 => format!("{bytes} / {}", format_size(total)),
        (_, Some(count)) if count > 1 => format!("{}/{} · {bytes}", p.files_completed, count),
        _ => bytes,
    };
    if job.state == JobState::Running {
        if let Some(speed) = job.speed_bps().filter(|speed| *speed > 0) {
            info.push_str(&format!(" · {}/s", format_size(speed)));
        }
    }
    Some(info)
}

fn system_item_row<'a>(
    state: &'a AppState,
    group_idx: usize,
    item_idx: usize,
    item: &'a crate::state::SidebarItem,
) -> Element<'a, Message> {
    let active_path = &state.active_pane().current_path;
    let is_current = *active_path == item.path;
    let badge = item_badge(item);

    let mut row_content = Row::new()
        .spacing(6)
        .align_y(iced::Alignment::Center)
        .push(badge)
        .push(
            text(truncate_with_ellipsis(&item.name, 22))
                .size(13)
                .width(Length::Fill),
        )
        .push(iced::widget::space::horizontal());

    if item.ejectable {
        row_content = row_content.push(
            button(theme::icon("\u{E8FB}").size(11)) // eject
                .on_press(ConnectionMessage::UnmountVolume(item.path.clone()).into())
                .padding([2, 4])
                .style(button::text),
        );
    }

    let pi = state.active_pane;
    let nav_msg = Message::Pane(pi, PaneMessage::NavigateToPath(item.path.clone()));

    let item_btn = button(row_content)
        .on_press(nav_msg)
        .width(Length::Fill)
        .height(Length::Fixed(theme::SIDEBAR_ROW_HEIGHT))
        .padding([6, 10])
        .style(button::text);

    let base: Element<'_, Message> = if is_current {
        container(item_btn)
            .style(theme::sidebar_active_style)
            .width(Length::Fill)
            .into()
    } else {
        item_btn.into()
    };

    mouse_area(base)
        .on_right_press(Message::OpenSidebarContextMenu {
            group: group_idx,
            item: item_idx,
        })
        .into()
}

fn item_badge(item: &crate::state::SidebarItem) -> Element<'_, Message> {
    let [r, g, b, a] = item.badge_color;
    theme::icon_badge(&item.badge, Color::from_rgba(r, g, b, a))
}

/// Only the drag handle starts a drag; clicking the name navigates.
fn user_item_row<'a>(
    state: &'a AppState,
    group_idx: usize,
    item_idx: usize,
    item: &'a crate::state::SidebarItem,
    is_dragging: bool,
) -> Element<'a, Message> {
    let active_path = &state.active_pane().current_path;
    let is_current = *active_path == item.path;
    let badge = item_badge(item);
    let muted = theme::muted_color(&crate::app::theme(state));

    let pi = state.active_pane;
    let nav_msg = Message::Pane(pi, PaneMessage::NavigateToPath(item.path.clone()));

    let drag_handle: Element<'_, Message> =
        mouse_area(container(theme::icon("\u{E945}").size(10).color(muted)).padding([4, 2]))
            .on_press(SidebarMessage::DragItem(group_idx, item_idx).into())
            .into();

    let item_body = button(
        Row::new()
            .spacing(6)
            .align_y(iced::Alignment::Center)
            .push(badge)
            .push(
                text(truncate_with_ellipsis(&item.name, 18))
                    .size(13)
                    .width(Length::Fill),
            )
            .push(iced::widget::space::horizontal())
            .push(
                button(theme::icon("\u{E5CD}").size(11))
                    .on_press(
                        SidebarMessage::RemoveItem {
                            group: group_idx,
                            item: item_idx,
                        }
                        .into(),
                    )
                    .padding([2, 4])
                    .style(button::text),
            ),
    )
    .on_press(nav_msg)
    .width(Length::Fill)
    .height(Length::Fixed(theme::SIDEBAR_ROW_HEIGHT))
    .padding([6, 4])
    .style(button::text);

    let row = Row::new()
        .spacing(0)
        .align_y(iced::Alignment::Center)
        .push(drag_handle)
        .push(item_body);

    let is_drop_target = state.sidebar_drop_target
        == Some(SidebarDropTarget::ItemPosition {
            group: group_idx,
            position: item_idx,
        });

    let base: Element<'_, Message> = if is_current {
        container(row)
            .style(if is_drop_target {
                theme::sidebar_drop_target_style
            } else {
                theme::sidebar_active_style
            })
            .width(Length::Fill)
            .into()
    } else if is_drop_target {
        container(row)
            .style(theme::sidebar_drop_target_style)
            .width(Length::Fill)
            .into()
    } else {
        container(row).width(Length::Fill).into()
    };

    if is_dragging {
        mouse_area(base)
            .on_enter(
                SidebarMessage::DragOver(Some(SidebarDropTarget::ItemPosition {
                    group: group_idx,
                    position: item_idx,
                }))
                .into(),
            )
            .on_exit(SidebarMessage::DragOver(None).into())
            .on_release(SidebarMessage::Drop.into())
            .into()
    } else {
        mouse_area(base)
            .on_right_press(Message::OpenSidebarContextMenu {
                group: group_idx,
                item: item_idx,
            })
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PendingSftpOpen;
    use crate::test_support::saved_sftp_location;
    use iced::advanced::Widget;

    #[test]
    fn first_transfer_shows_activity_without_a_total() {
        let mut state = AppState::default();
        crate::test_support::push_test_job(
            &mut state,
            iris_core_domain::types::transfer::JobId(1),
            JobState::Running,
            Some(1),
        );
        let job = &mut state.jobs[0];
        job.progress.bytes_completed = 512;
        let now = std::time::Instant::now();
        job.speed_samples = [(now - std::time::Duration::from_secs(1), 384), (now, 512)].into();
        assert_eq!(job_activity(job).as_deref(), Some("512 B · 128 B/s"));
        job.progress.bytes_total = Some(512);
        assert_eq!(
            job_activity(job),
            Some(format!("512 B · {}", tr("sidebar-job-finishing")))
        );
        job.progress.bytes_total = Some(900);
        job.state = JobState::Paused;
        assert_eq!(job_activity(job).as_deref(), Some("512 B / 900 B"));
    }

    #[test]
    fn saved_sftp_sidebar_renders_only_saved_locations_and_pending_status() {
        let mut state = AppState::default();
        assert!(saved_sftp_group(&state, Color::BLACK).is_none());
        state.layout_restored = true;
        state.saved_sftp_locations =
            vec![saved_sftp_location("first"), saved_sftp_location("second")];
        let count = |state: &AppState| {
            saved_sftp_group(state, Color::BLACK)
                .unwrap()
                .children()
                .len()
        };
        assert_eq!(count(&state), 3, "header and two saved locations");
        state.pending_sftp_open = Some(PendingSftpOpen {
            id: "second".into(),
            pane: 0,
            tab_identity: state.pane_tabs(0).active_tab_identity(),
            current_path: String::new(),
            generation: Default::default(),
        });
        assert_eq!(count(&state), 4, "one additional progress/cancel row");
        let _ = view_sidebar(&state);
        state.saved_sftp_locations.clear();
        assert!(saved_sftp_group(&state, Color::BLACK).is_none());
    }
}
