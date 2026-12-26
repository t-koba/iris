use super::oauth::{active_oauth_attempt, oauth_connect_task, perform_connect_oauth};
use super::*;
use crate::state::PaneLoadState;
use iris_backends::google_drive::oauth::DriveScope;

const TEST_DRIVE_CLIENT: &str = "sample-desktop.apps.googleusercontent.com";

fn drive_dialog() -> AppState {
    let mut state = AppState::default();
    state.active_dialog = Some(DialogState::ConnectCloud {
        form: CloudConnectFormState::default(),
    });
    set_cloud_provider(&mut state, CloudProvider::GoogleDrive);
    state
}

fn drive_form(state: &AppState) -> &CloudConnectFormState {
    active_cloud_form(&state.active_dialog).expect("cloud form is visible")
}

async fn drive_outputs(task: Task<Message>) -> Vec<ConnectionMessage> {
    use iced::futures::StreamExt;
    let mut stream = iced_runtime::task::into_stream(task).expect("expected Drive task");
    let mut outputs = Vec::new();
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(Message::Connection(message)) = action {
            outputs.push(message);
        }
    }
    outputs
}

#[tokio::test]
async fn drive_requires_inputs_and_rejects_malformed_client_id_without_opening_browser() {
    let mut state = drive_dialog();
    assert!(drive_form(&state).drive_client_id.is_empty());
    assert!(!drive_form(&state).can_connect());
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthClientIdChanged(
            CloudProvider::GoogleDrive,
            "not-a-client-id".into(),
        ),
    );
    cloud_display_name_changed(&mut state, "  ".into());
    assert!(!drive_form(&state).can_connect());
    cloud_display_name_changed(&mut state, "Test Drive".into());
    let form = active_cloud_form_mut(&mut state.active_dialog).unwrap();
    assert!(form.can_connect());
    let task = perform_connect_oauth(form, |_| panic!("invalid input must not open a browser"));
    assert!(!form.can_connect());
    let messages = drive_outputs(task).await;
    assert!(matches!(
        messages.as_slice(),
        [ConnectionMessage::CloudOAuthCompleted {
            persistence_approved: false,
            result: Err("connections-drive-client-id-invalid"),
            ..
        }]
    ));
    let _ = handle(&mut state, messages[0].clone());
    assert_eq!(
        drive_form(&state).error_message,
        Some(tr("connections-drive-client-id-invalid"))
    );
    assert!(state.notifications.is_empty());
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthClientIdChanged(
            CloudProvider::GoogleDrive,
            format!("  {TEST_DRIVE_CLIENT}  "),
        ),
    );
    assert!(drive_form(&state).can_connect());
    assert!(drive_form(&state).error_message.is_none());
}

#[tokio::test]
async fn one_drive_opens_public_client_authorization_and_cancels_on_provider_switch() {
    use std::time::Duration;
    use tokio::{net::TcpStream, sync::oneshot, time::timeout};
    const CLIENT: &str = "00000000-1111-2222-3333-444444444444";
    const WAIT: Duration = Duration::from_secs(5);
    let mut state = drive_dialog();
    set_cloud_provider(&mut state, CloudProvider::OneDrive);
    cloud_display_name_changed(&mut state, "Sample OneDrive".into());
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthClientIdChanged(
            CloudProvider::GoogleDrive,
            TEST_DRIVE_CLIENT.into(),
        ),
    );
    assert!(!drive_form(&state).can_connect());
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthClientIdChanged(CloudProvider::OneDrive, "not-a-guid".into()),
    );
    let task = perform_connect_oauth(
        active_cloud_form_mut(&mut state.active_dialog).unwrap(),
        |_| panic!("invalid OneDrive client ID must not open the browser"),
    );
    let outputs = timeout(WAIT, drive_outputs(task)).await.unwrap();
    assert!(matches!(
        outputs.as_slice(),
        [ConnectionMessage::CloudOAuthCompleted {
            persistence_approved: false,
            result: Err("connections-onedrive-client-id-invalid"),
            ..
        }]
    ));
    let _ = handle(&mut state, outputs[0].clone());
    assert_eq!(
        drive_form(&state).error_message,
        Some(tr("connections-onedrive-client-id-invalid"))
    );
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthClientIdChanged(
            CloudProvider::OneDrive,
            format!("  {CLIENT}  "),
        ),
    );
    let (opened, url) = oneshot::channel();
    let task = perform_connect_oauth(
        active_cloud_form_mut(&mut state.active_dialog).unwrap(),
        move |url| {
            opened.send(reqwest::Url::parse(url).unwrap()).unwrap();
            true // Do not actually open a browser or contact Microsoft.
        },
    );
    assert!(!drive_form(&state).can_connect());
    let id = drive_form(&state)
        .oauth_attempt
        .as_ref()
        .unwrap()
        .id
        .clone();
    let outputs = tokio::spawn(drive_outputs(task));
    let url = timeout(WAIT, url).await.unwrap().unwrap();
    assert_eq!(url.host_str(), Some("login.microsoftonline.com"));
    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query.get("client_id").unwrap(), CLIENT);
    assert_eq!(
        query.get("scope").unwrap(),
        "Files.ReadWrite offline_access"
    );
    assert_eq!(query.get("code_challenge_method").unwrap(), "S256");
    let redirect = reqwest::Url::parse(query.get("redirect_uri").unwrap()).unwrap();
    assert_eq!(redirect.host_str(), Some("localhost"));
    set_cloud_provider(&mut state, CloudProvider::GoogleDrive);
    let _ = handle(&mut state, ConnectionMessage::CloudOAuthReady(id));
    assert!(timeout(WAIT, outputs).await.unwrap().unwrap().is_empty());
    assert!(
        TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, redirect.port().unwrap()))
            .await
            .is_err()
    );
    assert!(drive_form(&state).oauth_attempt.is_none());
    assert!(state.notifications.is_empty());
}

#[tokio::test]
async fn drive_authorization_uses_selected_scope_and_completes_on_cancel_or_abandon() {
    use std::time::Duration;
    use tokio::{net::TcpStream, sync::oneshot, time::timeout};
    for abandon in [
        "cancel",
        "provider",
        "dialog",
        "settings",
        "browser failure",
        "decline",
    ] {
        timeout(Duration::from_secs(10), async {
            let mut state = drive_dialog();
            if abandon == "settings" {
                let _ = super::super::settings::open_settings_dialog(&mut state, SettingsSection::Connections);
                set_cloud_provider(&mut state, CloudProvider::GoogleDrive);
            }
            cloud_display_name_changed(&mut state, "Test Drive".into());
            let _ = handle(&mut state, ConnectionMessage::CloudOAuthClientIdChanged(CloudProvider::GoogleDrive, TEST_DRIVE_CLIENT.into()));
            let scope = if abandon == "provider" {
                let _ = handle(&mut state, ConnectionMessage::CloudDriveScopeChanged(DriveScope::FullDrive));
                DriveScope::FullDrive
            } else {
                DriveScope::File
            };
            let (opened, opening) = oneshot::channel();
            let form = active_cloud_form_mut(&mut state.active_dialog).unwrap();
            let task = perform_connect_oauth(form, move |url| {
                let _ = opened.send(url.to_string());
                abandon != "browser failure"
            });
            let output = tokio::spawn(drive_outputs(task));
            let url = reqwest::Url::parse(&opening.await.unwrap()).unwrap();
            let param = |name| url.query_pairs().find(|(key, _)| key == name).unwrap().1;
            assert_eq!(param("client_id"), TEST_DRIVE_CLIENT);
            assert_eq!(param("scope"), scope.as_str());
            let redirect = reqwest::Url::parse(&param("redirect_uri")).unwrap();
            assert_eq!(redirect.host_str(), Some("127.0.0.1"));
            let address = (std::net::Ipv4Addr::LOCALHOST, redirect.port().unwrap());
            match abandon {
                "browser failure" => (),
                "decline" => {
                    use tokio::io::AsyncWriteExt;
                    let mut callback = TcpStream::connect(address).await.unwrap();
                    let request = format!("GET /?error=access_denied&state={} HTTP/1.1\r\nHost: localhost\r\n\r\n", param("state"));
                    callback.write_all(request.as_bytes()).await.unwrap();
                }
                _ => {
                    let connection = TcpStream::connect(address).await.unwrap();
                    match abandon {
                        "cancel" => {
                            let _ = handle(&mut state, ConnectionMessage::CancelCloudOAuth);
                            assert!(drive_form(&state).can_connect());
                        }
                        "provider" => set_cloud_provider(&mut state, CloudProvider::S3),
                        "dialog" => {
                            let _ = super::super::dialogs::handle_dialog(&mut state, crate::messages::DialogMessage::Close);
                        }
                        "settings" => {
                            let _ = super::super::settings::handle(&mut state, crate::messages::SettingsMessage::SelectSection(SettingsSection::Appearance));
                        }
                        _ => unreachable!(),
                    }
                    drop(connection);
                }
            }
            let messages = output.await.unwrap();
            match abandon {
                "browser failure" | "decline" => {
                    let expected = if abandon == "decline" { "connections-drive-auth-rejected" } else { "connections-oauth-browser-failed" };
                    assert!(matches!(messages.as_slice(), [ConnectionMessage::CloudOAuthCompleted { persistence_approved: false, result: Err(key), .. }] if *key == expected));
                    let debug = format!("{:?}", messages[0].clone());
                    for name in ["state", "code_challenge", "redirect_uri"] {
                        assert!(!debug.contains(param(name).as_ref()));
                    }
                    let _ = handle(&mut state, messages[0].clone());
                    assert!(drive_form(&state).can_connect());
                    assert!(drive_form(&state).error_message.is_some());
                }
                _ => assert!(messages.is_empty()),
            }
        }).await.unwrap_or_else(|_| panic!("Drive task did not finish: {abandon}"));
    }
}

#[tokio::test]
async fn drive_approved_persistence_failure_after_closing_the_dialog_notifies_globally() {
    use iced::futures::{FutureExt, StreamExt};
    use iced_runtime::Action::Output;
    use std::future::ready;

    let mut state = drive_dialog();
    let id = Arc::new(());
    let (approved, approval) = watch::channel(false);
    active_cloud_form_mut(&mut state.active_dialog)
        .unwrap()
        .oauth_attempt = Some(CloudOAuthAttempt {
        id: id.clone(),
        approved,
    });
    let task = oauth_connect_task(id.clone(), approval, ready(Ok(())), |()| {
        ready(Err("connections-drive-connect-failed"))
    });
    let mut stream = iced_runtime::task::into_stream(task).expect("expected Drive task");
    let Some(Output(Message::Connection(ready @ ConnectionMessage::CloudOAuthReady(_)))) =
        stream.next().await
    else {
        panic!("expected authorization ready");
    };
    assert!(stream.next().now_or_never().is_none());
    let _ = handle(&mut state, ready);
    assert!(active_oauth_attempt(&state, &id).unwrap().is_finishing());
    let _ = super::super::dialogs::handle_dialog(&mut state, crate::messages::DialogMessage::Close);
    let Some(Output(Message::Connection(
        completed @ ConnectionMessage::CloudOAuthCompleted {
            persistence_approved: true,
            result: Err("connections-drive-connect-failed"),
            ..
        },
    ))) = stream.next().await
    else {
        panic!("expected an approved persistence failure");
    };
    let _ = handle(&mut state, completed);

    assert!(state.active_dialog.is_none());
    assert_eq!(state.notifications.len(), 1);
    let notification = &state.notifications[0];
    assert_eq!(
        notification.title,
        tr("notification-cloud-oauth-connect-failed-title")
    );
    assert_eq!(notification.message, tr("connections-drive-connect-failed"));
    assert_eq!(notification.severity, NotificationSeverity::Error);
    assert!(matches!(
        notification.actions.as_slice(),
        [NotificationAction::Dismiss]
    ));
}

#[test]
fn drive_completion_is_scoped_to_the_attempt_but_keeps_an_already_saved_account() {
    let mut state = drive_dialog();
    let form = active_cloud_form_mut(&mut state.active_dialog).unwrap();
    form.display_name = "Test Drive".into();
    form.drive_client_id = TEST_DRIVE_CLIENT.into();
    let _pending = perform_connect_oauth(form, |_| false);
    let old_id = form.oauth_attempt.as_ref().unwrap().id.clone();
    let _ = handle(&mut state, ConnectionMessage::CancelCloudOAuth);
    let form = active_cloud_form_mut(&mut state.active_dialog).unwrap();
    let _pending = perform_connect_oauth(form, |_| false);
    let id = form.oauth_attempt.as_ref().unwrap().id.clone();
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthReady(old_id.clone()),
    );
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthCompleted {
            id: old_id,
            persistence_approved: false,
            result: Err("connections-drive-auth-failed"),
        },
    );
    assert!(!active_oauth_attempt(&state, &id).unwrap().is_finishing());
    assert!(drive_form(&state).error_message.is_none());
    assert!(state.notifications.is_empty());
    let _ = handle(&mut state, ConnectionMessage::CloudOAuthReady(id.clone()));
    assert!(active_oauth_attempt(&state, &id).unwrap().is_finishing());
    set_cloud_provider(&mut state, CloudProvider::S3);
    let path = "/__iris_remote__/google-drive:0123456789abcdef0123456789abcdef".to_owned();
    let shared_path = "/__iris_remote__/google-drive-shared:0123456789abcdef0123456789abcdef";
    let locations = [path.as_str(), shared_path].map(|path| CloudSidebarLocation {
        name: "Test Drive".into(),
        path: path.into(),
    });
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudOAuthCompleted {
            id,
            persistence_approved: true,
            result: Ok(locations.to_vec()),
        },
    );
    assert_eq!(drive_form(&state).provider, CloudProvider::S3);
    let items = &group_of_kind(&mut state, SidebarGroupKind::Cloud).items;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].name, "Test Drive");
    assert_eq!(items[1].path, shared_path);
    assert_eq!(items[1].name, shared_drive_display_name("Test Drive"));
    assert!(!items[1].ejectable);
    let favorite = items[1].clone();
    cloud_backends_loaded(&mut state, locations.to_vec());
    assert_eq!(
        group_of_kind(&mut state, SidebarGroupKind::Cloud)
            .items
            .len(),
        2
    );
    add_item_to_group(&mut state, SidebarGroupKind::Favorites, favorite);
    let _ = handle(
        &mut state,
        ConnectionMessage::DisconnectCloudAccountCompleted {
            path,
            result: Ok(()),
            failure_title: String::new(),
        },
    );
    for kind in [SidebarGroupKind::Cloud, SidebarGroupKind::Favorites] {
        assert!(group_of_kind(&mut state, kind).items.is_empty());
    }
}

#[test]
fn webdav_form_uses_redacted_fields_and_enables_connect_when_ready() {
    let mut state = AppState::default();
    state.active_dialog = Some(DialogState::ConnectCloud {
        form: CloudConnectFormState::default(),
    });
    let _ = handle(
        &mut state,
        ConnectionMessage::SetCloudProvider(CloudProvider::WebDav),
    );
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudDisplayNameChanged("Archive".into()),
    );
    assert!(!active_cloud_form(&state.active_dialog)
        .unwrap()
        .can_connect());
    for (message, private_value) in [
        (
            ConnectionMessage::CloudWebDavBaseUrlChanged("https://dav.invalid/".to_owned().into()),
            "dav.invalid",
        ),
        (
            ConnectionMessage::CloudWebDavUsernameChanged("sample-user".to_owned().into()),
            "sample-user",
        ),
        (
            ConnectionMessage::CloudWebDavPasswordChanged("sample-password".to_owned().into()),
            "sample-password",
        ),
    ] {
        assert!(!format!("{message:?}").contains(private_value));
        let _ = handle(&mut state, message);
        assert!(!format!("{:?}", state.active_dialog).contains(private_value));
    }
    let form = active_cloud_form(&state.active_dialog).unwrap();
    assert!(form.can_connect());
    assert_eq!(form.webdav_password.as_str(), "sample-password");
}

#[test]
fn disconnect_completion_removes_account_root_from_all_sidebar_groups() {
    let mut state = AppState::default();
    let path = "/__iris_remote__/webdav:example".to_owned();
    let item = cloud_sidebar_item(CloudSidebarLocation {
        name: "Archive".into(),
        path: path.clone(),
    });
    for kind in [
        SidebarGroupKind::Cloud,
        SidebarGroupKind::Favorites,
        SidebarGroupKind::Custom,
    ] {
        add_item_to_group(&mut state, kind, item.clone());
    }
    let favorite_group = state
        .sidebar_groups
        .iter()
        .position(|group| group.kind == SidebarGroupKind::Favorites)
        .unwrap();
    let _ = super::super::sidebar::handle(
        &mut state,
        crate::messages::SidebarMessage::RemoveItem {
            group: favorite_group,
            item: 0,
        },
    );
    assert!(group_of_kind(&mut state, SidebarGroupKind::Favorites)
        .items
        .is_empty());
    add_item_to_group(&mut state, SidebarGroupKind::Favorites, item);
    assert_eq!(
        group_of_kind(&mut state, SidebarGroupKind::Cloud)
            .items
            .len(),
        1
    );
    let _ = handle(
        &mut state,
        ConnectionMessage::DisconnectCloudAccountCompleted {
            path,
            result: Ok(()),
            failure_title: String::new(),
        },
    );
    assert!(group_of_kind(&mut state, SidebarGroupKind::Cloud)
        .items
        .is_empty());
    assert!(group_of_kind(&mut state, SidebarGroupKind::Custom)
        .items
        .is_empty());
    assert!(group_of_kind(&mut state, SidebarGroupKind::Favorites)
        .items
        .is_empty());
}

#[test]
fn s3_endpoint_edits_require_fresh_confirmation() {
    let mut state = AppState::default();
    state.active_dialog = Some(DialogState::ConnectCloud {
        form: CloudConnectFormState::default(),
    });
    assert!(
        !active_cloud_form_mut(&mut state.active_dialog)
            .unwrap()
            .s3_conditional_writes_confirmed
    );
    let _ = handle(
        &mut state,
        ConnectionMessage::CloudS3ConditionalWritesConfirmed(true),
    );
    assert!(
        active_cloud_form_mut(&mut state.active_dialog)
            .unwrap()
            .s3_conditional_writes_confirmed
    );
    cloud_s3_endpoint_changed(&mut state, "https://other.test".into());
    assert!(
        !active_cloud_form_mut(&mut state.active_dialog)
            .unwrap()
            .s3_conditional_writes_confirmed
    );
}

fn home() -> String {
    dirs_next::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
        .to_string_lossy()
        .into_owned()
}

#[test]
fn ejecting_a_volume_moves_every_tab_inside_it_home() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/Volumes/Card/DCIM".to_string();
    state.open_tab(0);
    state.pane_mut(0).current_path = "/Users/me".to_string();
    state.pane_mut(1).current_path = "/Volumes/Card".to_string();
    state.open_tab(1);
    // Shares a string prefix with the ejected volume but is a different volume.
    state.pane_mut(1).current_path = "/Volumes/Card2".to_string();
    let _ = state.switch_tab(1, 0);

    let _ = handle(
        &mut state,
        ConnectionMessage::UnmountVolumeCompleted {
            result: Ok("/Volumes/Card".to_string()),
            failure_title: String::new(),
        },
    );

    let pane0 = state.pane_tabs(0).tabs();
    assert_eq!(
        pane0[0].current_path,
        home(),
        "inactive tab leaves the volume"
    );
    assert_eq!(pane0[1].current_path, "/Users/me");
    let pane1 = state.pane_tabs(1).tabs();
    assert_eq!(
        pane1[0].current_path,
        home(),
        "active tab of pane 1 leaves too"
    );
    assert_eq!(pane1[1].current_path, "/Volumes/Card2");
}

fn volume(name: &str) -> MountedVolume {
    MountedVolume {
        remote: None,
        name: name.to_string(),
        mount_path: std::path::PathBuf::from(format!("/media/{name}")),
        ejectable: true,
        kind: iris_platform_integration::mount::VolumeKind::Local,
    }
}

#[test]
fn mount_refresh_keeps_native_smb_connections_in_the_volumes_group() {
    let mut state = AppState::default();
    add_item_to_group(
        &mut state,
        SidebarGroupKind::Volumes,
        SidebarItem {
            name: "NAS".to_string(),
            path: "/__iris_remote__/smb:abc".to_string(),
            badge: "N".to_string(),
            badge_color: [0.5, 0.5, 0.5, 1.0],
            ejectable: false,
        },
    );

    let volumes = vec![volume("USB")];
    #[cfg(unix)]
    let volumes = {
        use std::os::unix::ffi::OsStrExt;
        let mut invalid = volume("unrepresentable");
        invalid
            .mount_path
            .push(std::ffi::OsStr::from_bytes(b"\xff"));
        let mut volumes = volumes;
        volumes.push(invalid);
        volumes
    };
    sync_mounted_volume_group(&mut state, volumes);

    let groups = &state.sidebar_groups;
    assert_eq!(groups.len(), 1);
    let names = groups[0]
        .items
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["USB", "NAS"]);
}

#[test]
fn changing_language_does_not_duplicate_system_groups() {
    crate::i18n::initialize(Some("en"));
    let mut state = AppState::default();
    state.sidebar_groups = vec![
        SidebarGroup::new(SidebarGroupKind::Places),
        SidebarGroup::new(SidebarGroupKind::Volumes),
    ];

    crate::i18n::initialize(Some("ja"));
    sync_mounted_volume_group(&mut state, vec![volume("USB")]);

    assert_eq!(state.sidebar_groups.len(), 2);
    assert_eq!(state.sidebar_groups[1].items.len(), 1);
    assert_eq!(
        state.sidebar_groups[1].display_name(),
        crate::i18n::tr("sidebar-group-volumes")
    );
    crate::i18n::initialize(None);
}

#[tokio::test]
async fn delayed_eject_failure_keeps_notification_in_launch_locale() {
    use iced::futures::StreamExt;

    crate::i18n::initialize(Some("ja-JP"));
    let expected_title = tr("notification-eject-failed-title");
    let expected_message = tr_with(
        "connections-internal-error",
        &[("error", "injected worker failure".into())],
    );
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = unmount_completion_task(async move {
        started_tx.send(()).expect("test receiver remains alive");
        release_rx.await.expect("test releases delayed operation");
        Err("injected worker failure".to_string())
    });
    let mut messages = Box::pin(async move {
        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                messages.push(message);
            }
        }
        messages
    });

    tokio::select! {
        _ = &mut messages => panic!("injected unmount operation completed before release"),
        started = started_rx => started.expect("unmount operation reached delay"),
    }
    crate::i18n::initialize(Some("en-US"));
    release_tx
        .send(())
        .expect("unmount operation is still waiting");
    let completion = messages
        .await
        .into_iter()
        .find(|message| {
            matches!(
                message,
                Message::Connection(ConnectionMessage::UnmountVolumeCompleted { .. })
            )
        })
        .expect("unmount completion");
    let Message::Connection(completion) = completion else {
        panic!("expected connection completion");
    };
    let mut state = AppState::default();
    let _ = handle(&mut state, completion);

    assert_eq!(state.notifications.len(), 1);
    let notification = &state.notifications[0];
    assert_eq!(notification.title, expected_title);
    assert_eq!(notification.message, expected_message);
    assert_eq!(notification.severity, NotificationSeverity::Error);
    assert!(matches!(
        notification.actions.as_slice(),
        [NotificationAction::Dismiss]
    ));
    crate::i18n::initialize(None);
}

#[test]
fn failed_eject_reports_a_notification_and_keeps_the_listing() {
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "/Volumes/Card".to_string();
    state.pane_mut(0).load_state = PaneLoadState::Loaded;

    let _ = handle(
        &mut state,
        ConnectionMessage::UnmountVolumeCompleted {
            result: Err("busy".to_string()),
            failure_title: tr("notification-eject-failed-title"),
        },
    );

    assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].message, "busy");
}
