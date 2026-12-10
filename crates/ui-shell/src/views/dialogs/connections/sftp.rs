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
        content = content.push(
            row![
                text(location.display_name()).size(12).width(Length::Fill),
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
            auth_choices_for(form.auth, editing),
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
        let retained = retains_saved_credential(form, locations);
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
    if agent_unavailable_note().is_some() {
        fields = fields.push(labeled(
            String::new(),
            100.0,
            text(tr("connections-sftp-agent-unsupported"))
                .size(10)
                .color(iced::Color::from_rgb(0.95, 0.55, 0.4)),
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

/// Auth choices offered during setup on this platform, in [`SshAuthKind::ALL`] order.
/// A saved `Agent` choice being edited stays visible where unavailable so existing
/// settings are preserved; saving is still allowed and the form shows an explicit note.
fn auth_choices_for(current: SshAuthKind, editing: bool) -> Vec<AuthChoice> {
    auth_choices_on(cfg!(unix) || cfg!(windows), current, editing)
}

/// Test hook: `agent_supported` stands in for `cfg!(unix) || cfg!(windows)`;
/// only an edited saved location retains its current method when unavailable
/// on this platform.
fn auth_choices_on(agent_supported: bool, current: SshAuthKind, editing: bool) -> Vec<AuthChoice> {
    let mut choices = SshAuthKind::available_on(agent_supported)
        .iter()
        .copied()
        .map(AuthChoice)
        .collect::<Vec<_>>();
    if editing
        && !current.is_available_on(agent_supported)
        && !choices.contains(&AuthChoice(current))
    {
        choices.insert(0, AuthChoice(current));
    }
    choices
}

/// Whether the setup form must show the explicit unsupported-agent note.
fn agent_unavailable_note() -> Option<&'static str> {
    agent_unavailable_note_on(cfg!(unix) || cfg!(windows))
}

/// Test hook: `agent_supported` stands in for `cfg!(unix) || cfg!(windows)`
/// so tests can exercise the unsupported branch on any host. The note is shown
/// during setup even when Agent is not the selected method, so users know why
/// it is not offered.
fn agent_unavailable_note_on(agent_supported: bool) -> Option<&'static str> {
    (!agent_supported).then_some("connections-sftp-agent-unsupported")
}

/// Whether the form still matches the saved login/key binding, so a blank secret
/// field keeps the stored credential. Uses the same normalized decision as save
/// logic: host (trimmed), port, username, auth kind and identity-file path. A
/// base-path-only edit preserves the binding.
pub(super) fn retains_saved_credential(
    form: &SftpLocationForm,
    locations: &[SavedSftpLocation],
) -> bool {
    locations.iter().any(|location| {
        form.edit_id.as_deref() == Some(location.id.as_str())
            && location.credential_ref.is_some()
            && location.same_binding_as_form(
                &form.host,
                &form.port,
                &form.username,
                form.auth,
                &form.identity_file,
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SavedSftpLocation;

    fn saved_location() -> SavedSftpLocation {
        SavedSftpLocation {
            id: "synthetic-sftp".into(),
            host: "sftp.example.invalid".into(),
            port: 22,
            username: "test-user".into(),
            base_path: "/remote".into(),
            auth: SshAuthKind::Password,
            identity_file: String::new(),
            credential_ref: Some("synthetic-credential".into()),
        }
    }

    fn editing_form(saved: &SavedSftpLocation) -> SftpLocationForm {
        SftpLocationForm::from(saved)
    }

    #[test]
    fn sftp_hint_retains_credential_for_base_path_only_edit() {
        let saved = saved_location();
        let locations = std::slice::from_ref(&saved);
        let unchanged = editing_form(&saved);
        assert!(retains_saved_credential(&unchanged, locations));
        let mut base_path = unchanged.clone();
        base_path.base_path = "/different".into();
        assert!(
            retains_saved_credential(&base_path, locations),
            "a base-path-only edit must keep the saved-credential hint",
        );
        let mut whitespace_host = unchanged.clone();
        whitespace_host.host = format!("  {}  ", unchanged.host);
        assert!(
            retains_saved_credential(&whitespace_host, locations),
            "surrounding host whitespace is trimmed by save logic",
        );
    }

    #[test]
    fn sftp_hint_drops_credential_for_changed_login_or_key() {
        let mut saved = saved_location();
        saved.auth = SshAuthKind::IdentityFile;
        saved.identity_file = "synthetic-first-key".into();
        let locations = std::slice::from_ref(&saved);
        let unchanged = editing_form(&saved);
        assert!(retains_saved_credential(&unchanged, locations));

        let mut changed_host = unchanged.clone();
        changed_host.host = "other.example.invalid".into();
        assert!(
            !retains_saved_credential(&changed_host, locations),
            "a changed host must not promise the saved credential",
        );

        let mut changed_port = unchanged.clone();
        changed_port.port = "2223".into();
        assert!(
            !retains_saved_credential(&changed_port, locations),
            "a changed port must not promise the saved credential",
        );

        let mut changed_user = unchanged.clone();
        changed_user.username = "other-user".into();
        assert!(
            !retains_saved_credential(&changed_user, locations),
            "a changed username must not promise the saved credential",
        );

        let mut changed_auth = unchanged.clone();
        changed_auth.auth = SshAuthKind::Password;
        assert!(
            !retains_saved_credential(&changed_auth, locations),
            "a changed auth kind must not promise the saved credential",
        );

        let mut changed_key = unchanged.clone();
        changed_key.identity_file = "synthetic-second-key".into();
        assert!(
            !retains_saved_credential(&changed_key, locations),
            "a new key must not inherit the previous key passphrase",
        );

        let mut invalid_port = unchanged.clone();
        invalid_port.port = "not-a-port".into();
        assert!(
            !retains_saved_credential(&invalid_port, locations),
            "an invalid port must not promise the saved credential",
        );
    }

    #[test]
    fn new_sftp_form_uses_available_default_and_saved_agent_stays_visible() {
        assert_eq!(
            SftpLocationForm::new_for_platform(true).auth,
            SshAuthKind::Agent
        );
        let new_form = SftpLocationForm::new_for_platform(false);
        assert!(new_form.edit_id.is_none());
        assert_eq!(new_form.auth, SshAuthKind::DefaultKey);
        assert!(new_form.auth.is_available_on(false));
        let new_choices: Vec<SshAuthKind> = auth_choices_on(false, new_form.auth, false)
            .iter()
            .map(|choice| choice.0)
            .collect();
        assert_eq!(new_choices, SshAuthKind::WITHOUT_AGENT.to_vec());
        assert!(!new_choices.contains(&SshAuthKind::Agent));

        let mut saved = saved_location();
        saved.auth = SshAuthKind::Agent;
        let editing = editing_form(&saved);
        assert!(editing.edit_id.is_some());
        assert_eq!(editing.auth, SshAuthKind::Agent);
        let edit_choices: Vec<SshAuthKind> = auth_choices_on(false, editing.auth, true)
            .iter()
            .map(|choice| choice.0)
            .collect();
        assert!(edit_choices.contains(&SshAuthKind::Agent));
        assert_eq!(edit_choices[0], SshAuthKind::Agent);
    }

    #[test]
    fn sftp_auth_choices_make_agent_availability_explicit() {
        // Synthetic platform switch: `false` stands in for a build without agent
        // support so the unsupported branch is exercisable on the host without
        // a live agent.
        let supported_all: Vec<SshAuthKind> = auth_choices_on(true, SshAuthKind::Password, false)
            .iter()
            .map(|choice| choice.0)
            .collect();
        assert_eq!(supported_all, SshAuthKind::ALL.to_vec());
        assert!(agent_unavailable_note_on(true).is_none());

        let unsupported: Vec<SshAuthKind> = auth_choices_on(false, SshAuthKind::Password, false)
            .iter()
            .map(|choice| choice.0)
            .collect();
        assert_eq!(unsupported, SshAuthKind::WITHOUT_AGENT.to_vec());
        assert!(!unsupported.contains(&SshAuthKind::Agent));
        assert_eq!(
            agent_unavailable_note_on(false),
            Some("connections-sftp-agent-unsupported")
        );

        // A saved Agent location being edited stays visible where unavailable so
        // existing settings are preserved; the explicit note still shows.
        let editing_agent: Vec<SshAuthKind> = auth_choices_on(false, SshAuthKind::Agent, true)
            .iter()
            .map(|choice| choice.0)
            .collect();
        assert!(editing_agent.contains(&SshAuthKind::Agent));
        assert_eq!(editing_agent[0], SshAuthKind::Agent);
    }

    #[test]
    fn sftp_hint_requires_matching_id_and_stored_credential() {
        let saved = saved_location();
        let locations = std::slice::from_ref(&saved);
        let mut form = editing_form(&saved);
        form.edit_id = Some("other-id".into());
        assert!(!retains_saved_credential(&form, locations));

        let mut unstored = saved.clone();
        unstored.credential_ref = None;
        let unstored_locations = std::slice::from_ref(&unstored);
        assert!(!retains_saved_credential(
            &editing_form(&saved),
            unstored_locations
        ));
    }
}
