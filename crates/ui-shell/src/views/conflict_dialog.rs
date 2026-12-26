use crate::format::{format_size, format_time};
use crate::i18n::{tr, tr_with};
use crate::messages::{ConflictMessage, Message};
use crate::state::ConflictPrompt;
use crate::views::theme;
use iced::widget::{button, checkbox, column, container, row, text};
use iced::{Element, Length};
use std::sync::Arc;

pub fn view_conflict_dialog(
    prompt: &Arc<ConflictPrompt>,
    remember_choice: bool,
) -> Element<'_, Message> {
    let ConflictPrompt {
        ref source_path,
        ref destination_path,
        source_size,
        destination_size,
        source_mtime,
        destination_mtime,
        ..
    } = **prompt;
    let answer = move |choice| Message::Conflict(prompt.clone(), choice);
    let mut content = column![].spacing(12).padding(theme::DIALOG_PADDING);

    content = content.push(text(tr("conflict-title")).size(16));
    content = content.push(iced::widget::rule::horizontal(1));

    content = content.push(text(tr("conflict-source")).size(12));
    content = content.push(file_card(source_path, source_size, source_mtime));

    content = content.push(text(tr("conflict-existing-file")).size(12));
    content = content.push(file_card(
        destination_path,
        destination_size,
        destination_mtime,
    ));

    let size_comparison = source_size.zip(destination_size).map(|(s, d)| {
        tr(match s.cmp(&d) {
            std::cmp::Ordering::Greater => "conflict-source-larger",
            std::cmp::Ordering::Less => "conflict-existing-larger",
            std::cmp::Ordering::Equal => "conflict-size-same",
        })
    });
    let time_comparison = source_mtime.zip(destination_mtime).map(|(s, d)| {
        tr(match s.cmp(&d) {
            std::cmp::Ordering::Greater => "conflict-source-newer",
            std::cmp::Ordering::Less => "conflict-existing-newer",
            std::cmp::Ordering::Equal => "conflict-modified-same",
        })
    });
    let comparison = match (size_comparison, time_comparison) {
        (Some(size), Some(modified)) => Some(tr_with(
            "conflict-comparison",
            &[("size", size.into()), ("modified", modified.into())],
        )),
        (size, modified) => size.or(modified),
    };
    if let Some(comparison) = comparison {
        content = content.push(text(comparison).size(10));
    }

    content = content.push(
        checkbox(remember_choice)
            .label(tr("conflict-apply-to-all"))
            .on_toggle(move |_| answer(ConflictMessage::ToggleRememberChoice))
            .text_size(11),
    );

    let (skip_label, skip, overwrite_label, overwrite) = if remember_choice {
        (
            "conflict-skip-all",
            ConflictMessage::SkipAll,
            "conflict-overwrite-all",
            ConflictMessage::OverwriteAll,
        )
    } else {
        (
            "action-skip",
            ConflictMessage::Skip,
            "conflict-overwrite",
            ConflictMessage::Overwrite,
        )
    };
    let mut actions = row![
        iced::widget::space::horizontal(),
        button(text(tr(skip_label)).size(12))
            .on_press(answer(skip))
            .padding(8),
    ]
    .spacing(8);
    if !remember_choice {
        actions = actions.push(
            button(text(tr("common-rename")).size(12))
                .on_press(answer(ConflictMessage::Rename))
                .padding(8),
        );
    }
    let actions = actions.push(
        button(text(tr(overwrite_label)).size(12))
            .on_press(answer(overwrite))
            .padding(8)
            .style(button::danger),
    );
    content = content.push(actions);

    content = content.push(
        row![
            iced::widget::space::horizontal(),
            button(text(tr("common-cancel")).size(11))
                .on_press(answer(ConflictMessage::Cancel))
                .padding(6)
                .style(button::secondary),
        ]
        .spacing(8),
    );

    container(content)
        .width(Length::Fixed(400.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

/// Keeps the first third and the last two thirds of `max_len` characters. Counts characters,
/// not bytes: slicing a Japanese path at a byte offset would panic.
fn truncate_path(path: &str, max_len: usize) -> String {
    let char_count = path.chars().count();
    if char_count <= max_len {
        return path.to_string();
    }
    let head = max_len / 3;
    let tail = max_len * 2 / 3;
    let start = path.chars().take(head).collect::<String>();
    let end = path.chars().skip(char_count - tail).collect::<String>();
    format!("{start}...{end}")
}

/// Path, size and modification time of one side of the conflict.
fn file_card<'a>(
    path: &str,
    size: Option<u64>,
    mtime: Option<std::time::SystemTime>,
) -> Element<'a, Message> {
    let size = size
        .map(format_size)
        .unwrap_or_else(|| tr("conflict-metadata-unavailable"));
    let modified = mtime
        .map(format_time)
        .unwrap_or_else(|| tr("conflict-metadata-unavailable"));
    container(
        column![
            text(truncate_path(path, 40)).size(11),
            text(tr_with(
                "conflict-file-info",
                &[("size", size.into()), ("modified", modified.into()),],
            ))
            .size(10),
        ]
        .spacing(2),
    )
    .padding(8)
    .style(theme::dialog_card_style)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_path_cuts_on_character_boundaries() {
        let path = format!("/Users/me/{}/photo.jpg", "\u{5199}\u{771f}".repeat(40));
        let truncated = truncate_path(&path, 30);
        assert_eq!(truncated.chars().count(), 33);
        assert!(truncated.starts_with("/Users/me/"));
        assert!(truncated.ends_with("/photo.jpg"));
        assert_eq!(truncate_path("/short", 30), "/short");
    }
}
