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
    let generation = Arc::new(CancellationToken::new());
    let pane = state.active_pane;
    state.pending_sftp_open = Some(PendingSftpOpen {
        id,
        pane,
        tab_identity: state.pane_tabs(pane).active_tab_identity(),
        current_path: state.pane(pane).current_path.clone(),
        generation: generation.clone(),
    });
    Task::perform(
        async move {
            let result = app_runtime()
                .connect_sftp_location(location, generation.clone())
                .await
                .map(|root| root.path)
                .map_err(|_| ());
            SftpMessage::Opened { generation, result }
        },
        Message::from,
    )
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
mod tests {
    use super::*;

    #[test]
    fn agent_open_reports_explicit_help_without_starting_a_connection() {
        // Synthetic platform switch: `false` stands in for a build without agent
        // support so the unsupported branch is exercisable on the host without
        // a live agent.
        assert!(agent_open_blocked_on(false, SshAuthKind::Agent));
        assert!(!agent_open_blocked_on(true, SshAuthKind::Agent));
        for auth in [
            SshAuthKind::DefaultKey,
            SshAuthKind::IdentityFile,
            SshAuthKind::Password,
        ] {
            assert!(!agent_open_blocked_on(false, auth));
            assert!(!agent_open_blocked_on(true, auth));
        }
        assert!(super::agent_open_blocked_on(false, SshAuthKind::Agent));
    }

    #[test]
    fn shared_saved_location_fixture_can_open_when_agent_is_unavailable() {
        use crate::test_support::saved_sftp_location;
        use iced_runtime::task::into_stream;

        let location = saved_sftp_location("synthetic-portable-open");
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());

        let task = open_on(&mut state, location.id.clone(), false);
        assert!(into_stream(task).is_some());
        let generation = state
            .pending_sftp_open
            .as_ref()
            .expect("portable fixture must reserve the open")
            .generation
            .clone();
        let _ = handle(&mut state, SftpMessage::CancelOpen(generation.clone()));
        assert!(state.pending_sftp_open.is_none());
        assert!(generation.is_cancelled());
    }

    #[test]
    fn opening_saved_agent_location_without_support_is_explicit_and_keeps_settings() {
        use crate::test_support::saved_sftp_location;
        use iced_runtime::task::into_stream;

        let mut location = saved_sftp_location("synthetic-agent-open");
        location.auth = SshAuthKind::Agent;
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());
        for locale in ["en", "ja"] {
            crate::i18n::initialize(Some(locale));
            state.pending_sftp_open = None;
            state.notifications.clear();
            let task = open_on(&mut state, location.id.clone(), false);
            assert!(
                into_stream(task).is_none(),
                "unsupported agent must not start a connection task"
            );
            assert!(
                state.pending_sftp_open.is_none(),
                "unsupported agent must not reserve a connection"
            );
            let notification = state.notifications.pop().expect("explicit failure");
            assert_eq!(notification.title, tr("connections-sftp-open-failed"));
            assert_eq!(
                notification.message,
                tr("connections-sftp-agent-unsupported-help")
            );
            // Saved settings are preserved, not deleted or mutated.
            assert_eq!(state.saved_sftp_locations, std::slice::from_ref(&location));
            assert!(state.pane(0).current_path.is_empty());
        }
        crate::i18n::initialize(None);
    }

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
    fn sftp_form_preserves_a_secret_only_for_the_same_login_identity() {
        let mut old = location_for_save(&new_form(), None).unwrap();
        old.auth = SshAuthKind::Password;
        old.credential_ref = Some("test-credential".into());

        let unchanged = SftpLocationForm::from(&old);
        assert_eq!(
            location_for_save(&unchanged, Some(&old))
                .unwrap()
                .credential_ref,
            old.credential_ref
        );
        let mut base_path = unchanged.clone();
        base_path.base_path = "/different".into();
        assert_eq!(
            location_for_save(&base_path, Some(&old))
                .unwrap()
                .credential_ref,
            old.credential_ref
        );

        for change in ["host", "port", "username"] {
            let mut changed = unchanged.clone();
            match change {
                "host" => changed.host = "other.example.invalid".into(),
                "port" => changed.port = "2223".into(),
                "username" => changed.username = "other-user".into(),
                _ => unreachable!(),
            }
            assert_eq!(
                location_for_save(&changed, Some(&old)),
                Err("connections-sftp-password-required"),
                "changing {change} must require a new password"
            );
        }

        let mut key = old;
        key.auth = SshAuthKind::IdentityFile;
        key.identity_file = std::env::current_dir()
            .unwrap()
            .join("first-key")
            .to_string_lossy()
            .into_owned();
        let form = SftpLocationForm::from(&key);
        let mut changed_key = form;
        changed_key.identity_file = std::env::current_dir()
            .unwrap()
            .join("second-key")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            location_for_save(&changed_key, Some(&key))
                .unwrap()
                .credential_ref,
            None,
            "a new key must not inherit the previous key passphrase"
        );
    }

    #[test]
    fn sftp_open_ignores_stale_completions_and_cancels_after_edit_or_remove() {
        use crate::messages::SettingsMessage;
        use crate::test_support::saved_sftp_location;
        use crate::update::update;
        use iced_runtime::task::into_stream;

        let location = saved_sftp_location("synthetic-open-race");
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());
        let start = |state: &mut AppState| {
            assert!(into_stream(handle(state, SftpMessage::Open(location.id.clone()))).is_some());
            state.pending_sftp_open.as_ref().unwrap().generation.clone()
        };
        let complete = |state: &mut AppState, generation, result| {
            assert!(
                into_stream(handle(state, SftpMessage::Opened { generation, result })).is_none()
            );
            assert!(state.pane(0).current_path.is_empty());
            assert!(state.notifications.is_empty());
        };

        let first = start(&mut state);
        assert!(into_stream(handle(&mut state, SftpMessage::Open(location.id.clone()))).is_none());
        let _ = handle(&mut state, SftpMessage::CancelOpen(first.clone()));
        assert!(first.is_cancelled());
        let edited = start(&mut state);
        let _ = handle(&mut state, SftpMessage::CancelOpen(first.clone()));
        complete(&mut state, first, Ok("/__iris_remote__/sftp:stale".into()));
        assert!(Arc::ptr_eq(
            &state.pending_sftp_open.as_ref().unwrap().generation,
            &edited
        ));
        assert!(!edited.is_cancelled());

        let _ = update(&mut state, SettingsMessage::Open.into());
        let _ = update(
            &mut state,
            SettingsMessage::SelectSection(SettingsSection::Connections).into(),
        );
        let _ = handle(&mut state, SftpMessage::Edit(location.id.clone()));
        assert!(into_stream(handle(&mut state, SftpMessage::Save)).is_some());
        assert!(edited.is_cancelled());
        complete(&mut state, edited, Err(()));
        let _ = handle(&mut state, SftpMessage::Saved(Ok(location.clone())));

        let removed = start(&mut state);
        assert!(
            into_stream(handle(&mut state, SftpMessage::Remove(location.id.clone()))).is_some()
        );
        assert!(removed.is_cancelled());
        let _ = handle(
            &mut state,
            SftpMessage::Removed {
                id: location.id.clone(),
                result: Ok(()),
            },
        );
        complete(
            &mut state,
            removed,
            Ok("/__iris_remote__/sftp:removed".into()),
        );
        assert!(state.pending_sftp_open.is_none());
        assert!(into_stream(handle(&mut state, SftpMessage::Open(location.id))).is_none());
    }

    #[test]
    fn pending_sftp_open_is_cancelled_when_its_tab_changes() {
        use crate::messages::TabMessage;
        use crate::test_support::saved_sftp_location;
        use crate::update::update;

        let location = saved_sftp_location("synthetic-tab-switch");
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());
        state.pane_mut(0).current_path = "/tab-a".into();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tab-b".into();
        state.switch_tab(0, 0);

        let _open = update(&mut state, SftpMessage::Open(location.id.clone()).into());
        let generation = state.pending_sftp_open.as_ref().unwrap().generation.clone();
        let _switch = update(&mut state, TabMessage::Switch { pane: 0, tab: 1 }.into());
        assert!(state.pending_sftp_open.is_none());
        assert!(generation.is_cancelled());
        assert_eq!(state.pane_tabs(0).active_index(), 1);
        assert_eq!(state.pane(0).current_path, "/tab-b");

        let _late_completion = update(
            &mut state,
            SftpMessage::Opened {
                generation,
                result: Ok("/__iris_remote__/sftp:stale".into()),
            }
            .into(),
        );
        assert_eq!(state.pane(0).current_path, "/tab-b");
    }

    #[test]
    fn pending_sftp_open_is_cancelled_when_its_tab_is_closed_at_same_path() {
        use crate::messages::TabMessage;
        use crate::test_support::saved_sftp_location;
        use crate::update::update;
        use std::sync::Arc;

        let location = saved_sftp_location("synthetic-close-same-path");
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());
        state.pane_mut(0).current_path = "/same-path".into();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/same-path".into();
        state.switch_tab(0, 0);
        assert_eq!(state.pane_tabs(0).tabs()[0].current_path, "/same-path");
        assert_eq!(state.pane_tabs(0).tabs()[1].current_path, "/same-path");

        let _open = update(&mut state, SftpMessage::Open(location.id.clone()).into());
        let original_tab = state.pane_tabs(0).active_tab_identity();
        let generation = state.pending_sftp_open.as_ref().unwrap().generation.clone();
        let _close = update(&mut state, TabMessage::Close { pane: 0, tab: 0 }.into());
        assert!(state.pending_sftp_open.is_none());
        assert!(generation.is_cancelled());
        assert_eq!(state.pane_tabs(0).active_index(), 0);
        assert_eq!(state.pane(0).current_path, "/same-path");
        assert!(!Arc::ptr_eq(
            &state.pane_tabs(0).active_tab_identity(),
            &original_tab
        ));

        let _late_completion = update(
            &mut state,
            SftpMessage::Opened {
                generation,
                result: Ok("/__iris_remote__/sftp:stale".into()),
            }
            .into(),
        );
        assert_eq!(state.pane(0).current_path, "/same-path");
    }

    #[tokio::test]
    async fn sftp_open_failure_only_surfaces_generic_localized_text() {
        use crate::test_support::saved_sftp_location;
        use iced::futures::StreamExt;
        use iced_runtime::{task::into_stream, Action};

        let mut location = saved_sftp_location("synthetic-failure");
        // Invalid before any credential lookup or I/O.
        location.port = 0;
        let mut state = AppState::default();
        state.layout_restored = true;
        state.saved_sftp_locations.push(location.clone());
        for locale in ["en", "ja"] {
            crate::i18n::initialize(Some(locale));
            let mut task =
                into_stream(handle(&mut state, SftpMessage::Open(location.id.clone()))).unwrap();
            let Some(Action::Output(Message::Connection(
                crate::messages::ConnectionMessage::Sftp(
                    message @ SftpMessage::Opened {
                        result: Err(()), ..
                    },
                ),
            ))) = task.next().await
            else {
                panic!("expected a generic SFTP open failure");
            };
            let _ = handle(&mut state, message);
            let notification = state.notifications.pop().unwrap();
            assert_eq!(notification.title, tr("connections-sftp-open-failed"));
            assert_eq!(
                notification.message,
                tr("connections-sftp-open-failed-help")
            );
            assert!(state.pending_sftp_open.is_none());
            assert!(state.pane(0).current_path.is_empty());
        }
        crate::i18n::initialize(None);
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
