use crate::config::{self, SavedSftpLocation};
use crate::i18n::tr;
use crate::messages::{Message, SftpMessage};
use crate::remote_transport::SshAuthKind;
use crate::runtime::app_runtime;
use crate::state::{
    AppState, DialogState, NotificationSeverity, SettingsSection, SftpLocationForm,
};
use iced::Task;

pub(super) fn handle(state: &mut AppState, message: SftpMessage) -> Task<Message> {
    // Completion can arrive after the dialog is closed. Only one mutation can be in flight.
    let message = match message {
        SftpMessage::Saved(result) => {
            if let Ok(location) = result {
                if let Some(old) = state
                    .saved_sftp_locations
                    .iter_mut()
                    .find(|old| old.id == location.id)
                {
                    app_runtime().unregister_sftp_location(old);
                    *old = location;
                } else {
                    state.saved_sftp_locations.push(location);
                }
                if let Some(form) = settings_form(&mut state.active_dialog) {
                    *form = SftpLocationForm::default();
                }
            } else {
                notify_failure(state, "connections-sftp-save-failed");
            }
            state.sftp_mutation_pending = false;
            return Task::none();
        }
        SftpMessage::Removed { id, result } => {
            if result.is_ok() {
                if let Some(index) = state
                    .saved_sftp_locations
                    .iter()
                    .position(|old| old.id == id)
                {
                    let old = state.saved_sftp_locations.remove(index);
                    app_runtime().unregister_sftp_location(&old);
                }
                if let Some(form) = settings_form(&mut state.active_dialog) {
                    if form.edit_id.as_deref() == Some(&id) {
                        *form = SftpLocationForm::default();
                    }
                }
            } else {
                notify_failure(state, "connections-sftp-remove-failed");
            }
            state.sftp_mutation_pending = false;
            return Task::none();
        }
        message => message,
    };
    if state.sftp_mutation_pending || !state.layout_restored {
        return Task::none();
    }
    let Some(DialogState::Settings {
        selected_section: SettingsSection::Connections,
        sftp_form: form,
        ..
    }) = &mut state.active_dialog
    else {
        return Task::none();
    };
    let form = form.as_mut();
    form.error_key = None;
    let locations = &state.saved_sftp_locations;
    match message {
        SftpMessage::HostChanged(value) => form.host = value,
        SftpMessage::PortChanged(value) => form.port = value,
        SftpMessage::UsernameChanged(value) => form.username = value,
        SftpMessage::BasePathChanged(value) => form.base_path = value,
        SftpMessage::AuthChanged(value) => {
            if form.auth != value {
                form.auth = value;
                form.secret = Default::default();
            }
        }
        SftpMessage::IdentityFileChanged(value) => form.identity_file = value,
        SftpMessage::SecretChanged(value) => {
            if form.auth != SshAuthKind::Agent {
                form.secret = value;
            }
        }
        SftpMessage::Edit(id) => {
            if let Some(location) = locations.iter().find(|location| location.id == id) {
                *form = location.into();
            }
        }
        SftpMessage::CancelEdit => *form = SftpLocationForm::default(),
        SftpMessage::Save => {
            let old = form
                .edit_id
                .as_deref()
                .and_then(|id| locations.iter().find(|old| old.id == id));
            let location = match location_for_save(form, old) {
                Ok(location) => location,
                Err(key) => {
                    form.error_key = Some(key);
                    return Task::none();
                }
            };
            let secret = std::mem::take(&mut form.secret);
            state.sftp_mutation_pending = true;
            return Task::perform(
                async move {
                    let secret = (location.auth != SshAuthKind::Agent)
                        .then(|| secret.into_nonempty())
                        .flatten();
                    config::save_sftp_location(location, secret)
                        .await
                        .map_err(|_| ())
                },
                |result| SftpMessage::Saved(result).into(),
            );
        }
        SftpMessage::Remove(id) => {
            if locations.iter().any(|location| location.id == id) {
                state.sftp_mutation_pending = true;
                return Task::perform(
                    async move {
                        // If already absent on disk, the same local cleanup still applies.
                        let result = config::remove_sftp_location(id.clone())
                            .await
                            .map(|_| ())
                            .map_err(|_| ());
                        SftpMessage::Removed { id, result }
                    },
                    Message::from,
                );
            }
        }
        SftpMessage::Saved(_) | SftpMessage::Removed { .. } => unreachable!(),
    }
    Task::none()
}

fn settings_form(dialog: &mut Option<DialogState>) -> Option<&mut SftpLocationForm> {
    match dialog {
        Some(DialogState::Settings { sftp_form, .. }) => Some(sftp_form),
        _ => None,
    }
}

fn notify_failure(state: &mut AppState, title_key: &str) {
    state.add_notification(
        NotificationSeverity::Error,
        tr(title_key),
        tr("connections-sftp-write-failed-help"),
        vec![],
    );
}

fn location_for_save(
    form: &SftpLocationForm,
    previous: Option<&SavedSftpLocation>,
) -> Result<SavedSftpLocation, &'static str> {
    let port = form
        .port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|&port| port > 0)
        .ok_or("connections-sftp-invalid-port")?;
    let has_secret = form.auth != SshAuthKind::Agent && !form.secret.as_str().is_empty();
    let credential_ref = previous
        .filter(|old| old.auth == form.auth && !has_secret)
        .and_then(|old| old.credential_ref.clone());
    let new_password = form.auth == SshAuthKind::Password && has_secret;
    if form.auth == SshAuthKind::Password && !new_password && credential_ref.is_none() {
        return Err("connections-sftp-password-required");
    }
    let id = match previous {
        Some(old) => old.id.clone(),
        None if form.edit_id.is_none() => {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| "connections-sftp-save-failed")?;
            format!("{:032x}", u128::from_be_bytes(bytes))
        }
        None => return Err("connections-sftp-edit-missing"),
    };
    let mut location = SavedSftpLocation {
        id,
        host: form.host.trim().into(),
        port,
        username: form.username.clone(),
        base_path: form.base_path.clone(),
        auth: form.auth,
        identity_file: if form.auth == SshAuthKind::IdentityFile {
            form.identity_file.clone()
        } else {
            String::new()
        },
        // Validate a pending password using a well-formed placeholder. The save API creates
        // the real credential reference; the placeholder never leaves this function.
        credential_ref: if new_password {
            Some("pending".into())
        } else {
            credential_ref
        },
    };
    location
        .validate()
        .map_err(|_| "connections-sftp-invalid-location")?;
    if new_password {
        location.credential_ref = None;
    }
    Ok(location)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_form() -> SftpLocationForm {
        SftpLocationForm {
            host: "sftp.example.invalid".into(),
            username: "test-user".into(),
            ..SftpLocationForm::default()
        }
    }

    #[test]
    fn sftp_form_validates_endpoint_and_paths() {
        let mut form = new_form();
        form.port = "0".into();
        assert_eq!(
            location_for_save(&form, None),
            Err("connections-sftp-invalid-port")
        );
        form.port = "2222".into();
        let host = std::mem::replace(&mut form.host, "sftp://example.invalid".into());
        assert_eq!(
            location_for_save(&form, None),
            Err("connections-sftp-invalid-location")
        );
        form.host = host;
        form.base_path = "relative".into();
        assert_eq!(
            location_for_save(&form, None),
            Err("connections-sftp-invalid-location")
        );
        form.base_path = "/remote dir ".into();
        form.auth = SshAuthKind::IdentityFile;
        form.identity_file = "relative-key".into();
        assert_eq!(
            location_for_save(&form, None),
            Err("connections-sftp-invalid-location")
        );
        form.identity_file = std::env::current_dir()
            .unwrap()
            .join("test-key")
            .to_string_lossy()
            .into_owned();
        let location = location_for_save(&form, None).unwrap();
        assert_eq!(location.base_path, form.base_path);
        assert_eq!(location.identity_file, form.identity_file);
        assert_eq!(location.port, 2222);
    }

    #[test]
    fn sftp_form_retains_only_unchanged_auth_credentials() {
        let mut old = location_for_save(&new_form(), None).unwrap();
        old.auth = SshAuthKind::DefaultKey;
        old.credential_ref = Some("test-credential".into());
        let mut form = SftpLocationForm::from(&old);
        assert!(form.secret.as_str().is_empty());
        assert_eq!(location_for_save(&form, Some(&old)).unwrap(), old);
        form.auth = SshAuthKind::Password;
        assert_eq!(
            location_for_save(&form, Some(&old)),
            Err("connections-sftp-password-required")
        );

        let input = "synthetic-secret ";
        form.secret = input.to_owned().into();
        let message: Message = SftpMessage::SecretChanged(form.secret.clone()).into();
        assert!(!format!("{form:?} {message:?}").contains(input.trim()));
        let mut saved = location_for_save(&form, Some(&old)).unwrap();
        assert_eq!(saved.id, old.id);
        assert_eq!(saved.credential_ref, None);
        assert_eq!(form.secret.into_nonempty().as_deref(), Some(input));
        saved.credential_ref = Some("test-new-credential".into());
        let mut form = SftpLocationForm::from(&saved);
        assert_eq!(location_for_save(&form, Some(&saved)).unwrap(), saved);
        form.auth = SshAuthKind::Agent;
        assert_eq!(
            location_for_save(&form, Some(&saved))
                .unwrap()
                .credential_ref,
            None
        );
    }

    #[test]
    fn sftp_completions_update_saved_list_after_settings_closes() {
        let mut state = AppState::default();
        let mut location = location_for_save(&new_form(), None).unwrap();
        for path in ["/first", "/edited"] {
            location.base_path = path.into();
            state.sftp_mutation_pending = true;
            let _ = handle(&mut state, SftpMessage::Saved(Ok(location.clone())));
            assert_eq!(state.saved_sftp_locations, std::slice::from_ref(&location));
            assert!(!state.sftp_mutation_pending);
        }
        for result in [Err(()), Ok(())] {
            state.sftp_mutation_pending = true;
            let _ = handle(
                &mut state,
                SftpMessage::Removed {
                    id: location.id.clone(),
                    result,
                },
            );
            assert_eq!(state.saved_sftp_locations.is_empty(), result.is_ok());
            assert!(!state.sftp_mutation_pending);
        }
    }
}
