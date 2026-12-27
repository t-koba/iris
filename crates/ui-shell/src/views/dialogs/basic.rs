use crate::i18n::{tr, tr_with};
use crate::messages::{DialogMessage, Message};
use crate::state::{BatchRenameDialogState, BatchRenameMode};
use crate::views::theme;
use iced::widget::{button, checkbox, column, container, row, scrollable, text, text_input};
use iced::{Element, Length};

pub fn view_delete_dialog(
    targets: &[iris_core_domain::types::object::ObjectRef],
    use_trash: bool,
    can_choose_mode: bool,
) -> Element<'_, Message> {
    let mut content = column![].spacing(10);

    let title = if use_trash {
        tr("delete-title-trash")
    } else {
        tr("delete-title-permanent")
    };
    content = content.push(text(title).size(16));
    content = content.push(iced::widget::rule::horizontal(1));

    let question = if targets.len() == 1 {
        tr("delete-confirm-one")
    } else {
        tr_with("delete-confirm-many", &[("count", targets.len().into())])
    };
    content = content.push(text(question).size(13));

    // Keep the warning and actions reachable even for long, nested paths.
    let mut paths = column![].spacing(6).padding(8);
    let preview = &targets[..targets.len().min(5)];
    for target in preview {
        let path = &target.display_path;
        let label = if path.chars().any(char::is_control) {
            format!("{path:?}")
        } else {
            path.clone()
        };
        paths = paths.push(text(label).size(12).wrapping(text::Wrapping::WordOrGlyph));
    }
    content = content.push(
        container(scrollable(paths).width(Length::Fill))
            .max_height(130)
            .style(theme::dialog_card_style),
    );
    if targets.len() > preview.len() {
        content = content.push(
            text(tr_with(
                "delete-preview-more",
                &[("count", (targets.len() - preview.len()).into())],
            ))
            .size(12),
        );
    }

    if !use_trash {
        content = content.push(text(tr("delete-permanent-warning")).size(11));
    }

    if can_choose_mode {
        content = content.push(
            checkbox(use_trash)
                .label(tr("delete-trash-checkbox"))
                .on_toggle(Message::SetDeleteUseTrash)
                .text_size(11),
        );
    } else if use_trash {
        content = content.push(text(tr("delete-trash-automatic")).size(11));
    } else {
        content = content.push(text(tr("delete-trash-unavailable")).size(11));
    }

    let buttons = row![
        iced::widget::space::horizontal(),
        button(text(tr("common-cancel")).size(12))
            .on_press(DialogMessage::Close.into())
            .padding(8)
            .style(button::secondary),
        button(text(tr("common-delete")).size(12))
            .on_press(Message::PerformDelete)
            .padding(8)
            .style(button::danger),
    ]
    .spacing(8);

    content = content.push(buttons);

    container(content)
        .width(Length::Fixed(440.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

pub fn view_create_folder_dialog<'a>(
    input_value: &'a str,
    directory: &str,
) -> Element<'a, Message> {
    let mut content = column![].spacing(12).padding(theme::DIALOG_PADDING);

    content = content.push(text(tr("create-folder-title")).size(16));
    content = content.push(iced::widget::rule::horizontal(1));
    content = content.push(text(tr("create-folder-name-label")).size(12));
    let name_error = (!input_value.is_empty())
        .then(|| crate::runtime::app_runtime().create_folder_name_error(directory, input_value))
        .flatten();
    let create_enabled = !input_value.is_empty() && name_error.is_none();
    let create_message =
        create_enabled.then(|| Message::PerformCreateFolder(input_value.to_string()));
    content = content.push(
        text_input(&tr("create-folder-placeholder"), input_value)
            .on_input(|value| DialogMessage::InputChanged(value).into())
            .on_submit_maybe(create_message.clone())
            .padding(8)
            .size(13),
    );
    if let Some(error) = name_error {
        content = content.push(text(error).size(11).style(text::danger));
    }

    let buttons = row![
        iced::widget::space::horizontal(),
        button(text(tr("common-cancel")).size(12))
            .on_press(DialogMessage::Close.into())
            .padding(8)
            .style(button::secondary),
        button(text(tr("common-create")).size(12))
            .on_press_maybe(create_message)
            .padding(8),
    ]
    .spacing(8);

    content = content.push(buttons);

    container(content)
        .width(Length::Fixed(300.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

pub fn view_batch_rename_dialog(dialog: &BatchRenameDialogState) -> Element<'_, Message> {
    let mut content = column![].spacing(12).padding(theme::DIALOG_PADDING);

    content = content.push(text(tr("batch-rename-title")).size(16));
    content = content.push(iced::widget::rule::horizontal(1));
    content = content.push(
        text(tr_with(
            "batch-rename-item-count",
            &[("count", dialog.items.len().into())],
        ))
        .size(12),
    );

    let mut mode_row = row![].spacing(6);
    for mode in BatchRenameMode::ALL {
        let style = if mode == dialog.mode {
            button::primary
        } else {
            button::secondary
        };
        mode_row = mode_row.push(
            button(text(tr(mode.i18n_key())).size(11))
                .on_press(Message::BatchRenameModeChanged(mode))
                .padding([6, 8])
                .style(style),
        );
    }
    content = content.push(mode_row);

    content = content.push(view_batch_rename_inputs(dialog));
    if dialog.date_request.is_some() {
        content = content.push(text(tr("pane-loading")).size(11));
    }

    if let Some(error) = &dialog.error_message {
        content = content.push(text(error).size(11).color(iced::Color {
            r: 0.85,
            g: 0.22,
            b: 0.22,
            a: 1.0,
        }));
    }

    let mut preview_rows = column![].spacing(2);
    preview_rows = preview_rows.push(
        row![
            text(tr("batch-rename-preview-original"))
                .size(10)
                .width(Length::FillPortion(3)),
            text(tr("batch-rename-preview-new"))
                .size(10)
                .width(Length::FillPortion(3)),
            text(tr("batch-rename-preview-status"))
                .size(10)
                .width(Length::FillPortion(2)),
        ]
        .spacing(8),
    );
    for item in &dialog.preview {
        let status = item
            .status
            .clone()
            .unwrap_or_else(|| tr("batch-rename-status-ready"));
        let status_color = if item.blocking {
            iced::Color {
                r: 0.85,
                g: 0.22,
                b: 0.22,
                a: 1.0,
            }
        } else {
            iced::Color {
                r: 0.55,
                g: 0.55,
                b: 0.55,
                a: 1.0,
            }
        };
        preview_rows = preview_rows.push(
            row![
                text(&item.original_name)
                    .size(11)
                    .width(Length::FillPortion(3)),
                text(&item.new_name).size(11).width(Length::FillPortion(3)),
                text(status)
                    .size(11)
                    .color(status_color)
                    .width(Length::FillPortion(2)),
            ]
            .spacing(8),
        );
    }

    content = content.push(
        container(scrollable(preview_rows).height(Length::Fixed(180.0)))
            .padding(8)
            .style(theme::dialog_card_style),
    );

    let buttons = row![
        iced::widget::space::horizontal(),
        button(text(tr("common-cancel")).size(12))
            .on_press(DialogMessage::Close.into())
            .padding(8)
            .style(button::secondary),
        button(text(tr("batch-rename-apply")).size(12))
            .on_press_maybe(dialog.can_apply().then_some(Message::PerformBatchRename))
            .padding(8),
    ]
    .spacing(8);

    content = content.push(buttons);

    container(content)
        .width(Length::Fixed(560.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

fn number_field<'a>(
    label: &str,
    value: &'a str,
    changed: fn(String) -> Message,
) -> Element<'a, Message> {
    column![
        text(tr(label)).size(12),
        text_input("", value).on_input(changed).padding(8).size(12),
    ]
    .spacing(4)
    .width(Length::Fill)
    .into()
}

fn view_batch_rename_inputs(dialog: &BatchRenameDialogState) -> Element<'_, Message> {
    match dialog.mode {
        BatchRenameMode::NumberSequence => column![
            text(tr("batch-rename-base-label")).size(12),
            row![
                text_input(
                    &tr("batch-rename-base-placeholder"),
                    &dialog.replacement_input
                )
                .on_input(Message::BatchRenameReplacementChanged)
                .padding(8)
                .size(12),
                checkbox(dialog.number_first)
                    .label(tr("batch-rename-number-first"))
                    .on_toggle(Message::BatchRenameNumberFirstChanged)
                    .text_size(12),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
            row![
                number_field(
                    "batch-rename-start-label",
                    &dialog.start_input,
                    Message::BatchRenameStartChanged
                ),
                number_field(
                    "batch-rename-padding-label",
                    &dialog.padding_input,
                    Message::BatchRenamePaddingChanged
                ),
                number_field(
                    "batch-rename-separator-label",
                    &dialog.separator_input,
                    Message::BatchRenameSeparatorChanged
                ),
            ]
            .spacing(8),
        ]
        .spacing(8)
        .into(),
        BatchRenameMode::Replace | BatchRenameMode::Regex => {
            let pattern_label = if dialog.mode == BatchRenameMode::Regex {
                tr("batch-rename-regex-label")
            } else {
                tr("batch-rename-find-label")
            };
            column![
                text(pattern_label).size(12),
                text_input("", &dialog.pattern_input)
                    .on_input(Message::BatchRenamePatternChanged)
                    .padding(8)
                    .size(12),
                text(tr("batch-rename-replacement-label")).size(12),
                text_input("", &dialog.replacement_input)
                    .on_input(Message::BatchRenameReplacementChanged)
                    .padding(8)
                    .size(12),
            ]
            .spacing(8)
            .into()
        }
        BatchRenameMode::Date => column![
            text(tr("batch-rename-base-label")).size(12),
            text_input(
                &tr("batch-rename-base-placeholder"),
                &dialog.replacement_input
            )
            .on_input(Message::BatchRenameReplacementChanged)
            .padding(8)
            .size(12),
            text(tr("batch-rename-date-format-label")).size(12),
            text_input("", &dialog.date_format_input)
                .on_input(Message::BatchRenameDateFormatChanged)
                .padding(8)
                .size(12),
        ]
        .spacing(8)
        .into(),
    }
}

pub fn view_error_dialog<'a>(title: &'a str, message: &'a str) -> Element<'a, Message> {
    let content = column![
        text(title).size(16),
        iced::widget::rule::horizontal(1),
        container(text(message).size(12))
            .padding(8)
            .style(theme::dialog_card_style),
        row![
            iced::widget::space::horizontal(),
            button(text(tr("common-ok")).size(12))
                .on_press(DialogMessage::Close.into())
                .padding(8),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .padding(theme::DIALOG_PADDING);

    container(content)
        .width(Length::Fixed(350.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

pub fn view_remote_undo_confirmation_dialog(item_count: usize) -> Element<'static, Message> {
    let message = if item_count == 1 {
        tr("undo-remote-confirm-one")
    } else {
        tr_with("undo-remote-confirm-many", &[("count", item_count.into())])
    };
    let content = column![
        text(tr("undo-remote-confirm-title")).size(16),
        iced::widget::rule::horizontal(1),
        text(message).size(12),
        text(tr("undo-remote-confirm-warning")).size(11),
        row![
            iced::widget::space::horizontal(),
            button(text(tr("common-cancel")).size(12))
                .on_press(DialogMessage::Close.into())
                .padding(8)
                .style(button::secondary),
            button(text(tr("undo-remote-confirm-action")).size(12))
                .on_press(Message::ConfirmRemoteUndo)
                .padding(8)
                .style(button::danger),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .padding(theme::DIALOG_PADDING);

    container(content)
        .width(Length::Fixed(380.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

/// Windows-only one-time retained Move consent. States that the original is
/// retained, shows the exact physical source/destination/recovery sibling and
/// explains restore/check/clear plus cleanup. Confirm hands the stored proposal
/// into the job lifecycle with `Fail` semantics; cancel drops it.
#[cfg(windows)]
pub fn view_retained_move_dialog<'a>(
    job_id: &'a iris_core_domain::types::transfer::JobId,
    source: &'a str,
    destination: &'a str,
    recovery: &'a str,
    remaining: usize,
) -> Element<'a, Message> {
    // Review paths come from held handles: GUID for a journaled local
    // recovery directory, UNC for a manually managed share file.
    let on_share = recovery.starts_with(r"\\?\UNC\");
    let content = column![
        text(tr("retained-move-title")).size(16),
        iced::widget::rule::horizontal(1),
        text(if remaining == 0 {
            tr("retained-move-intro")
        } else {
            tr_with("retained-move-sequence", &[("count", remaining.into())])
        })
        .size(12),
        container(
            column![
                text(tr_with("retained-move-source", &[("path", source.into())])).size(11),
                text(tr_with(
                    "retained-move-destination",
                    &[("path", destination.into())]
                ))
                .size(11),
                text(tr_with(
                    "retained-move-recovery",
                    &[("path", recovery.into())]
                ))
                .size(11),
            ]
            .spacing(4)
        )
        .padding(8)
        .style(theme::dialog_card_style),
        text(tr(if on_share {
            "retained-share-instructions"
        } else {
            "retained-move-instructions"
        }))
        .size(11),
        text(tr(if on_share {
            "retained-share-cleanup"
        } else {
            "retained-move-cleanup"
        }))
        .size(11),
        row![
            iced::widget::space::horizontal(),
            button(text(tr("common-cancel")).size(12))
                .on_press(DialogMessage::Close.into())
                .padding(8)
                .style(button::secondary),
            button(text(tr("retained-move-confirm")).size(12))
                .on_press(Message::ConfirmRetainedMove(job_id.clone()))
                .padding(8),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .padding(theme::DIALOG_PADDING);

    container(content)
        .width(Length::Fixed(420.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}
