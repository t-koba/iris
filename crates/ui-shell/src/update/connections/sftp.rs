use crate::config::{self, SavedSftpLocation};
use crate::i18n::tr;
use crate::messages::{Message, SftpMessage};
use crate::remote_transport::SshAuthKind;
use crate::runtime::app_runtime;
use crate::state::{
    AppState, DialogState, NotificationSeverity, PendingSftpOpen, SettingsSection, SftpLocationForm,
};
use iced::Task;
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(super) fn handle(state: &mut AppState, message: SftpMessage) -> Task<Message> {
    // Opens and completions do not depend on Settings being visible.
    let message = match message {
        SftpMessage::Open(id) => return open(state, id),
        SftpMessage::CancelOpen(generation) => {
            cancel_open(state, |pending| {
                Arc::ptr_eq(&pending.generation, &generation)
            });
            return Task::none();
        }
        SftpMessage::Opened { generation, result } => {
            let Some(pending) = state
                .pending_sftp_open
                .take_if(|pending| Arc::ptr_eq(&pending.generation, &generation))
            else {
                return Task::none();
            };
            if !state.sftp_open_context_matches(&pending) {
                app_runtime().cancel_sftp_connection(&pending.id, &pending.generation);
                return Task::none();
            }
            if let Ok(root) = result {
                return super::super::helpers::navigate_to_target(state, pending.pane, root.into());
            }
            state.add_notification(
                NotificationSeverity::Error,
                tr("connections-sftp-open-failed"),
                tr("connections-sftp-open-failed-help"),
                vec![],
            );
            return Task::none();
        }
        SftpMessage::Saved(result) => {
            state.sftp_mutation_pending = false;
            let Ok(location) = result else {
                notify_failure(state, "connections-sftp-save-failed");
                return Task::none();
            };
            if let Some(form) = settings_form(&mut state.active_dialog) {
                *form = SftpLocationForm::default();
            }
            if let Some(old) = state
                .saved_sftp_locations
                .iter_mut()
                .find(|old| old.id == location.id)
            {
                let old = std::mem::replace(old, location);
                return retire_locations(state, [&old]);
            }
            state.saved_sftp_locations.push(location);
            return Task::none();
        }
        SftpMessage::Removed { id, result } => {
            state.sftp_mutation_pending = false;
            if result.is_err() {
                notify_failure(state, "connections-sftp-remove-failed");
                return Task::none();
            }
            if let Some(form) = settings_form(&mut state.active_dialog) {
                if form.edit_id.as_deref() == Some(&id) {
                    *form = SftpLocationForm::default();
                }
            }
            if let Some(index) = state
                .saved_sftp_locations
                .iter()
                .position(|old| old.id == id)
            {
                let old = state.saved_sftp_locations.remove(index);
                return retire_locations(state, [&old]);
            }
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
            cancel_open(state, |pending| pending.id == location.id);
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
                cancel_open(state, |pending| pending.id == id);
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
        SftpMessage::Open(_)
        | SftpMessage::CancelOpen(_)
        | SftpMessage::Opened { .. }
        | SftpMessage::Saved(_)
        | SftpMessage::Removed { .. } => unreachable!(),
    }
    Task::none()
}

/// Whether opening `auth` must fail fast with the explicit unsupported-agent
/// message instead of starting a connection. Saved settings are never deleted
/// or mutated; this only reports before any network I/O.
pub(crate) fn agent_open_blocked_on(agent_supported: bool, auth: SshAuthKind) -> bool {
    auth == SshAuthKind::Agent && !auth.is_available_on(agent_supported)
}

fn open(state: &mut AppState, id: String) -> Task<Message> {
    open_on(state, id, cfg!(unix) || cfg!(windows))
}

/// Test hook for [`open`]: `agent_supported` stands in for
/// `cfg!(unix) || cfg!(windows)` so tests can exercise the unsupported branch
/// on any host without a live agent.
fn open_on(state: &mut AppState, id: String, agent_supported: bool) -> Task<Message> {
    if !state.can_open_saved_sftp() {
        return Task::none();
    }
    let Some(location) = state
        .saved_sftp_locations
        .iter()
        .find(|location| location.id == id)
        .cloned()
    else {
        return Task::none();
    };
    if agent_open_blocked_on(agent_supported, location.auth) {
        state.add_notification(
            NotificationSeverity::Error,
            tr("connections-sftp-open-failed"),
            tr("connections-sftp-agent-unsupported-help"),
            vec![],
        );
        return Task::none();
    }
    // A fresh login can resolve a different root. Leave stale tabs before
    // capturing the navigation target for this explicit open.
    let cleanup = if app_runtime().sftp_session_lost(&location) {
        retire_locations(state, [&location])
    } else {
        Task::none()
    };
    let generation = Arc::new(CancellationToken::new());
    let pane = state.active_pane;
    state.pending_sftp_open = Some(PendingSftpOpen {
        id,
        pane,
        tab_identity: state.pane_tabs(pane).active_tab_identity(),
        current_path: state.pane(pane).current_path.clone(),
        generation: generation.clone(),
    });
    let connect = Task::perform(
        async move {
            let result = app_runtime()
                .connect_sftp_location(location, generation.clone())
                .await
                .map(|root| root.path)
                .map_err(|_| ());
            SftpMessage::Opened { generation, result }
        },
        Message::from,
    );
    Task::batch([cleanup, connect])
}

fn cancel_open(state: &mut AppState, mut matches: impl FnMut(&PendingSftpOpen) -> bool) {
    if let Some(pending) = state.pending_sftp_open.take_if(|pending| matches(pending)) {
        app_runtime().cancel_sftp_connection(&pending.id, &pending.generation);
    }
}

/// A layout reload can also observe changed connections from another window.
pub(in crate::update) fn reload_saved_sftp_locations(
    state: &mut AppState,
    locations: Vec<SavedSftpLocation>,
) -> Task<Message> {
    if state.saved_sftp_locations == locations {
        return Task::none();
    }
    let by_id: HashMap<_, _> = locations
        .iter()
        .map(|location| (location.id.as_str(), location))
        .collect();
    let previous = std::mem::take(&mut state.saved_sftp_locations);
    let retired = previous
        .iter()
        .filter(|old| by_id.get(old.id.as_str()).copied() != Some(*old));
    let task = retire_locations(state, retired);
    state.saved_sftp_locations = locations;
    task
}

fn retire_locations<'a>(
    state: &mut AppState,
    locations: impl IntoIterator<Item = &'a SavedSftpLocation>,
) -> Task<Message> {
    let roots: Vec<_> = locations
        .into_iter()
        .filter_map(|location| {
            cancel_open(state, |pending| pending.id == location.id);
            app_runtime().unregister_sftp_location(location)
        })
        .collect();
    if roots.is_empty() {
        return Task::none();
    }
    let roots: Vec<_> = roots.iter().map(|root| root.as_path()).collect();
    super::leave_disconnected_roots(state, &roots)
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
    let new_password = form.auth == SshAuthKind::Password && has_secret;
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
        credential_ref: new_password.then(|| "pending".into()),
    };
    if !has_secret && form.auth != SshAuthKind::Agent {
        location.credential_ref = previous
            .filter(|old| {
                old.same_binding_as_form(
                    &form.host,
                    &form.port,
                    &form.username,
                    form.auth,
                    &form.identity_file,
                )
            })
            .and_then(|old| old.credential_ref.clone());
    }
    if form.auth == SshAuthKind::Password && !new_password && location.credential_ref.is_none() {
        return Err("connections-sftp-password-required");
    }
    location
        .validate()
        .map_err(|_| "connections-sftp-invalid-location")?;
    if new_password {
        location.credential_ref = None;
    }
    Ok(location)
}

#[cfg(test)]
mod tests;
