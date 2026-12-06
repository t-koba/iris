use super::{error_card, labeled};
use crate::config::SavedSftpLocation;
use crate::i18n::tr;
use crate::messages::{Message, SftpMessage};
use crate::remote_transport::SshAuthKind;
use crate::state::SftpLocationForm;
use crate::views::theme;
use iced::widget::{button, column, container, pick_list, row, text, text_input};
use iced::{Alignment, Element, Length};

#[derive(Clone, Copy, PartialEq, Eq)]
struct AuthChoice(SshAuthKind);

impl std::fmt::Display for AuthChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&tr(match self.0 {
            SshAuthKind::Agent => "remote-transport-auth-agent",
            SshAuthKind::DefaultKey => "remote-transport-auth-default-key",
            SshAuthKind::IdentityFile => "remote-transport-auth-identity-file",
            SshAuthKind::Password => "remote-transport-auth-password",
        }))
    }
}

pub(super) fn card<'a>(
    form: &SftpLocationForm,
    locations: &[SavedSftpLocation],
    busy: bool,
) -> Element<'a, Message> {
    let action = |message: SftpMessage| (!busy).then_some(message.into());
    let editing = form.edit_id.is_some();
    let mut content = column![
        text(tr("connections-sftp-title")).size(14),
        text(tr("connections-sftp-description"))
            .size(10)
            .style(theme::muted_text_style),
    ]
    .spacing(8);
    for location in locations {
        let host = if location.host.contains(':') {
            format!("[{}]", location.host)
        } else {
            location.host.clone()
        };
        let user = if location.username.is_empty() {
            String::new()
        } else {
            format!("{}@", location.username)
        };
        content = content.push(
            row![
                text(format!(
                    "{user}{host}:{}{}",
                    location.port, location.base_path
                ))
                .size(12)
                .width(Length::Fill),
                button(text(tr("common-edit")).size(11))
                    .on_press_maybe(action(SftpMessage::Edit(location.id.clone())))
                    .style(button::secondary),
                button(text(tr("connections-sftp-remove")).size(11))
                    .on_press_maybe(action(SftpMessage::Remove(location.id.clone())))
                    .style(button::secondary),
            ]
            .align_y(Alignment::Center)
            .spacing(8),
        );
    }
    content = content.push(iced::widget::rule::horizontal(1)).push(
        text(tr(if editing {
            "connections-sftp-edit-title"
        } else {
            "connections-sftp-add-title"
        }))
        .size(12),
    );

    let input = |placeholder: &str, value: &str, changed: fn(String) -> SftpMessage| {
        text_input(placeholder, value)
            .on_input_maybe((!busy).then_some(move |value| changed(value).into()))
            .padding(6)
            .size(12)
    };
    let auth: Element<'a, Message> = if busy {
        text(AuthChoice(form.auth).to_string()).size(12).into()
    } else {
        pick_list(
            SshAuthKind::ALL.map(AuthChoice).to_vec(),
            Some(AuthChoice(form.auth)),
            |choice| SftpMessage::AuthChanged(choice.0).into(),
        )
        .text_size(11)
        .padding(4)
        .into()
    };
    let mut fields = column![
        labeled(
            tr("connections-sftp-host"),
            100.0,
            input("", &form.host, SftpMessage::HostChanged)
        ),
        labeled(
            tr("connections-sftp-port"),
            100.0,
            input("22", &form.port, SftpMessage::PortChanged).width(96)
        ),
        labeled(
            tr("connections-username-label"),
            100.0,
            input(
                &tr("connections-sftp-default-user"),
                &form.username,
                SftpMessage::UsernameChanged
            )
        ),
        labeled(
            tr("connections-sftp-base-path"),
            100.0,
            input("/", &form.base_path, SftpMessage::BasePathChanged)
        ),
        labeled(tr("connections-sftp-auth"), 100.0, auth),
    ]
    .spacing(6);
    if form.auth == SshAuthKind::IdentityFile {
        fields = fields.push(labeled(
            tr("connections-sftp-identity-file"),
            100.0,
            input(
                &tr("connections-sftp-absolute-path"),
                &form.identity_file,
                SftpMessage::IdentityFileChanged,
            ),
        ));
    }
    if form.auth != SshAuthKind::Agent {
        let retained = locations.iter().any(|location| {
            form.edit_id.as_deref() == Some(location.id.as_str())
                && location.auth == form.auth
                && location.credential_ref.is_some()
        });
        let hint = if retained {
            tr("connections-sftp-keep-secret")
        } else if form.auth == SshAuthKind::Password {
            String::new()
        } else {
            tr("connections-optional-placeholder")
        };
        fields = fields.push(labeled(
            tr(if form.auth == SshAuthKind::Password {
                "connections-password-label"
            } else {
                "connections-sftp-passphrase"
            }),
            100.0,
            input(&hint, form.secret.as_str(), |value| {
                SftpMessage::SecretChanged(value.into())
            })
            .secure(true),
        ));
    }
    content = content.push(fields);
    if let Some(key) = form.error_key {
        content = content.push(error_card(tr(key)));
    }
    let mut buttons = row![iced::widget::space::horizontal()].spacing(8);
    if editing {
        buttons = buttons.push(
            button(text(tr("common-cancel")).size(12))
                .on_press_maybe(action(SftpMessage::CancelEdit))
                .style(button::secondary)
                .padding(8),
        );
    }
    buttons = buttons.push(
        button(text(tr("common-save")).size(12))
            .on_press_maybe(action(SftpMessage::Save))
            .padding(8),
    );
    container(content.push(buttons))
        .padding(16)
        .style(theme::dialog_card_style)
        .into()
}
