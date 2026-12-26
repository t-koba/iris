use crate::i18n::tr;
use crate::messages::Message;
use crate::state::{Notification, NotificationAction, NotificationSeverity};
use crate::views::theme;
use iced::widget::{button, column, container, row, text, Column};
use iced::{Element, Length};

pub fn view_notifications(notifications: &[Notification]) -> Element<'_, Message> {
    let mut toast_column = Column::new().spacing(8).padding(16);

    // Newest first, at most five.
    for notification in notifications.iter().rev().take(5) {
        toast_column = toast_column.push(view_notification_toast(notification));
    }

    container(toast_column)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Right)
        .align_y(iced::alignment::Vertical::Bottom)
        .into()
}

fn view_notification_toast(notification: &Notification) -> Element<'_, Message> {
    let mut content = column![].spacing(4);

    let badge: Element<'_, Message> = theme::severity_badge(&notification.severity);
    let mut title_row = row![
        badge,
        text(&notification.title).size(12),
        iced::widget::space::horizontal()
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center);
    // A failed transfer cannot continue without one of these decisions.
    let needs_choice = notification
        .actions
        .iter()
        .any(NotificationAction::requires_user_decision);
    if !needs_choice {
        title_row = title_row.push(
            button(text(tr("common-close")).size(10))
                .on_press(Message::DismissNotification(notification.id))
                .padding(2)
                .style(button::text),
        );
    }
    content = content.push(title_row);
    if !notification.message.is_empty() {
        content = content.push(text(&notification.message).size(11));
    }
    if needs_choice {
        let mut actions = iced::widget::Row::new().spacing(4);
        for action in &notification.actions {
            let label = match action {
                NotificationAction::Dismiss => continue,
                NotificationAction::Retry(_) => "action-retry",
                NotificationAction::SkipAndContinue(_) => "action-skip",
                NotificationAction::AbortAll(_) => "action-abort",
            };
            let mut choice = button(text(tr(label)).size(10))
                .on_press(Message::NotificationChoice(notification.id, action.clone()))
                .padding(4);
            if matches!(action, NotificationAction::AbortAll(_)) {
                choice = choice.style(button::danger);
            }
            actions = actions.push(choice);
        }
        content = content.push(actions);
    }

    let style = severity_style(&notification.severity);

    container(content)
        .width(Length::Fixed(340.0))
        .padding(12)
        .style(style)
        .into()
}

fn severity_style(severity: &NotificationSeverity) -> impl Fn(&iced::Theme) -> container::Style {
    let severity = severity.clone();
    move |theme: &iced::Theme| {
        let palette = theme.extended_palette();
        let (accent, background) = match severity {
            NotificationSeverity::Info => (palette.primary.base.color, palette.primary.weak.color),
            NotificationSeverity::Warning => {
                (palette.warning.base.color, palette.warning.weak.color)
            }
            NotificationSeverity::Error => (palette.danger.base.color, palette.danger.weak.color),
        };
        container::Style {
            background: Some(iced::Background::Color(background)),
            border: iced::Border {
                color: iced::Color { a: 0.55, ..accent },
                width: 1.0,
                radius: 10.0.into(),
            },
            shadow: iced::Shadow {
                color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.22),
                offset: iced::Vector::new(0.0, 6.0),
                blur_radius: 18.0,
            },
            ..Default::default()
        }
    }
}
