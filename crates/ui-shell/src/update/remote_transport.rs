use crate::config::{LoadedMappings, MappingChange};
use crate::i18n::tr;
use crate::messages::{Message, RemoteTransportMessage};
use crate::remote_transport::{EditField, SshAuthKind};
use crate::runtime::app_runtime;
use crate::state::{AppState, NotificationSeverity};
use iced::Task;

pub fn handle(state: &mut AppState, message: RemoteTransportMessage) -> Task<Message> {
    if state.mapping_busy && !matches!(message, RemoteTransportMessage::Changed(_)) {
        return Task::none();
    }
    match message {
        RemoteTransportMessage::Redetect => {
            state.mapping_busy = true;
            Task::perform(
                async {
                    let detected =
                        tokio::task::spawn_blocking(crate::remote_transport::seed_from_mount_table)
                            .await
                            .map_err(|_| "mount detection failed")?;
                    crate::config::change_mapping(MappingChange::Detect(detected)).await
                },
                |result| RemoteTransportMessage::Changed(result).into(),
            )
        }
        RemoteTransportMessage::AddNew => {
            add_new(state);
            Task::none()
        }
        RemoteTransportMessage::Remove(id) => change(state, MappingChange::Remove(id)),
        RemoteTransportMessage::ToggleEnabled(id) => toggle_enabled(state, id),
        RemoteTransportMessage::BeginEdit(id) => {
            begin_edit(state, id);
            Task::none()
        }
        RemoteTransportMessage::CancelEdit => {
            cancel_edit(state);
            Task::none()
        }
        RemoteTransportMessage::SaveEdit => save_edit(state),
        RemoteTransportMessage::Changed(result) => {
            state.mapping_busy = false;
            match result {
                Ok(loaded) => {
                    state.remote_transport_edit_buffer = None;
                    apply_mappings(state, loaded);
                }
                Err(error) => state.add_notification(
                    NotificationSeverity::Warning,
                    tr("notification-mapping-save-failed"),
                    error,
                    vec![],
                ),
            }
            Task::none()
        }
        RemoteTransportMessage::EditField(field, value) => {
            let Some(buffer) = &mut state.remote_transport_edit_buffer else {
                return Task::none();
            };
            match field {
                EditField::LocalPath => buffer.local_mount_path = value,
                EditField::RemoteBase => buffer.remote_base_path = value,
                EditField::Notes => buffer.notes = value,
                EditField::SshPort => replace_binding(
                    &mut buffer.ssh_port,
                    value.trim().parse().unwrap_or(0),
                    &mut buffer.ssh_password,
                ),
                EditField::Host => {
                    replace_binding(&mut buffer.host, value, &mut buffer.ssh_password)
                }
                EditField::SshUser => {
                    replace_binding(&mut buffer.ssh_username, value, &mut buffer.ssh_password)
                }
                EditField::SshIdentityFile => replace_binding(
                    &mut buffer.ssh_identity_file,
                    value,
                    &mut buffer.ssh_password,
                ),
            }
            Task::none()
        }
        RemoteTransportMessage::EditAuth(auth) => {
            if let Some(buffer) = &mut state.remote_transport_edit_buffer {
                replace_binding(&mut buffer.auth, auth, &mut buffer.ssh_password);
            }
            Task::none()
        }
        RemoteTransportMessage::EditSecret(auth, value) => {
            if let Some(buffer) = &mut state.remote_transport_edit_buffer {
                if buffer.auth == auth && auth != SshAuthKind::Agent {
                    buffer.ssh_password = value.into_nonempty().unwrap_or_default();
                }
            }
            Task::none()
        }
    }
}

pub(super) fn apply_mappings(state: &mut AppState, (mappings, warnings): LoadedMappings) {
    state.remote_transport_mappings = mappings;
    app_runtime().set_remote_transport_mappings(state.remote_transport_mappings.clone());
    for warning in warnings {
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("host", warning.host);
        args.set("error", warning.error);
        state.add_notification(
            NotificationSeverity::Warning,
            tr("notification-remote-secret-load-failed-title"),
            crate::i18n::tr_args("notification-remote-secret-load-failed-body", Some(&args)),
            vec![],
        );
    }
}

fn change(state: &mut AppState, change: MappingChange) -> Task<Message> {
    state.mapping_busy = true;
    Task::perform(crate::config::change_mapping(change), |result| {
        RemoteTransportMessage::Changed(result).into()
    })
}

pub fn add_new(state: &mut AppState) {
    state.remote_transport_edit_buffer =
        Some(crate::remote_transport::RemoteTransportMapping::new_user_defined());
}

pub fn toggle_enabled(state: &mut AppState, id: String) -> Task<Message> {
    if let Some(mapping) = state
        .remote_transport_mappings
        .iter_mut()
        .find(|mapping| mapping.id == id)
    {
        if !mapping.enabled {
            if let Err(error) = mapping.validate() {
                tracing::warn!(
                    "remote transfer validation failed before enabling: {}",
                    error
                );
                state.remote_transport_edit_buffer = Some(mapping.clone());
                return Task::none();
            }
        }

        let request = MappingChange::Toggle(mapping.clone());
        return change(state, request);
    }

    Task::none()
}

pub fn begin_edit(state: &mut AppState, id: String) {
    if let Some(mapping) = state
        .remote_transport_mappings
        .iter()
        .find(|mapping| mapping.id == id)
        .cloned()
    {
        state.remote_transport_edit_buffer = Some(mapping);
    }
}

pub fn cancel_edit(state: &mut AppState) {
    state.remote_transport_edit_buffer = None;
}

fn save_edit(state: &mut AppState) -> Task<Message> {
    if let Some(buffer) = &state.remote_transport_edit_buffer {
        if buffer.validate().is_ok() {
            let change_request =
                MappingChange::save(buffer.clone(), &state.remote_transport_mappings);
            return change(state, change_request);
        }
    }
    Task::none()
}

// A passphrase used locally must never become a remote account password.
fn replace_binding<T: Eq>(field: &mut T, value: T, secret: &mut String) {
    if *field != value {
        secret.clear();
        *field = value;
    }
}

#[test]
fn mapping_secret_stays_with_its_login_and_auth_method() {
    use RemoteTransportMessage::{EditAuth, EditField as Edit, EditSecret};
    let mut state = AppState::default();
    add_new(&mut state);
    let mut edit = |message| {
        let _ = handle(&mut state, message);
        !state
            .remote_transport_edit_buffer
            .as_ref()
            .unwrap()
            .ssh_password
            .is_empty()
    };
    let key = SshAuthKind::DefaultKey;
    let password = SshAuthKind::Password;
    let secret = EditSecret(key, String::from("test-value").into());
    edit(EditAuth(key));
    assert!(edit(secret.clone()));
    assert!(edit(Edit(EditField::RemoteBase, "/photos".into())));
    assert!(!edit(EditAuth(password)));
    assert!(!edit(secret));
    assert!(edit(EditSecret(
        password,
        String::from("test-value").into()
    )));
    assert!(!edit(Edit(EditField::Host, "other.example".into())));
}
