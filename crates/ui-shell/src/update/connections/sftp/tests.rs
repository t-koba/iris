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
        assert!(into_stream(handle(state, SftpMessage::Opened { generation, result })).is_none());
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
    assert!(into_stream(handle(&mut state, SftpMessage::Remove(location.id.clone()))).is_some());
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
        let Some(Action::Output(Message::Connection(crate::messages::ConnectionMessage::Sftp(
            message @ SftpMessage::Opened {
                result: Err(()), ..
            },
        )))) = task.next().await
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
