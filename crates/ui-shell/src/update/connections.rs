mod oauth;
mod sftp;
mod sharepoint;

use oauth::{active_oauth_attempt, oauth_connect_completed, perform_connect_oauth};
pub(super) use sftp::reload_saved_sftp_locations;

use super::helpers::navigate_pane_to_path;
use super::helpers::navigate_to_path;
use crate::i18n::{capture_locale, tr, tr_with, tr_with_locale};
use crate::messages::{ConnectionMessage, Message};
use crate::runtime::{
    app_runtime, is_shared_drive_root, shared_drive_display_name, shared_drive_root_for_account,
    CloudSidebarLocation, SmbNativeConnectRequest,
};
use crate::state::{
    parse_smb_port_input, AppState, CloudConnectFormState, CloudOAuthAttempt, CloudProvider,
    DialogState, NetworkConnectFormState, NetworkProtocol, NotificationAction,
    NotificationSeverity, SettingsSection, SidebarGroup, SidebarGroupKind, SidebarItem,
};
use iced::futures::SinkExt;
use iced::Task;
use iris_auth::credential_manager::WebDavSecret;
use iris_backends::google_drive::oauth::{
    DriveOAuth, DriveScope, OAuthError, OAuthTokens as DriveTokens,
};
use iris_backends::one_drive::oauth::{
    OAuthErrorKind, OAuthTokens as OneDriveTokens, OneDriveOAuth,
};
use iris_platform_integration::{default_app, mount::MountedVolume};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

fn unmount_completion_task(
    operation: impl Future<Output = Result<Result<String, String>, String>> + Send + 'static,
) -> Task<Message> {
    let locale = capture_locale();
    let failure_title = tr("notification-eject-failed-title");
    Task::perform(operation, move |result| {
        let result = result.unwrap_or_else(|error| {
            Err(tr_with_locale(
                locale,
                "connections-internal-error",
                &[("error", error.into())],
            ))
        });
        ConnectionMessage::UnmountVolumeCompleted {
            result,
            failure_title,
        }
        .into()
    })
}

pub fn handle(state: &mut AppState, message: ConnectionMessage) -> Task<Message> {
    match message {
        ConnectionMessage::Sftp(message) => sftp::handle(state, message),
        ConnectionMessage::SetNetworkProtocol(protocol) => {
            set_network_protocol(state, protocol);
            Task::none()
        }
        ConnectionMessage::SetCloudProvider(provider) => {
            set_cloud_provider(state, provider);
            Task::none()
        }
        ConnectionMessage::NetworkServerChanged(value) => {
            network_server_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkSmbPortChanged(value) => {
            network_smb_port_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkShareChanged(value) => {
            network_share_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkUsernameChanged(value) => {
            network_username_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkSmbDomainChanged(value) => {
            network_smb_domain_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkSmbPasswordChanged(value) => {
            network_smb_password_changed(state, value);
            Task::none()
        }
        ConnectionMessage::NetworkSmbAllowGuestChanged(value) => {
            if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
                form.smb_allow_guest = value;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CloudDisplayNameChanged(value) => {
            cloud_display_name_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudS3BucketChanged(value) => {
            cloud_s3_bucket_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudS3RegionChanged(value) => {
            cloud_s3_region_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudS3EndpointChanged(value) => {
            cloud_s3_endpoint_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudS3ConditionalWritesConfirmed(value) => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.s3_conditional_writes_confirmed = value;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CloudS3PrefixChanged(value) => {
            cloud_s3_prefix_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudPCloudClientIdChanged(value) => {
            cloud_pcloud_client_id_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudPCloudRedirectUrlChanged(value) => {
            cloud_pcloud_redirect_url_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudPCloudCallbackChanged(value) => {
            cloud_pcloud_callback_changed(state, value);
            Task::none()
        }
        ConnectionMessage::CloudOAuthClientIdChanged(provider, value) => {
            if let Some(form) = editable_oauth_form(state, provider) {
                match provider {
                    CloudProvider::GoogleDrive => form.drive_client_id = value,
                    CloudProvider::OneDrive => form.one_drive_client_id = value,
                    CloudProvider::SharePoint => form.sharepoint_client_id = value,
                    _ => return Task::none(),
                }
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CloudDriveScopeChanged(scope) => {
            if let Some(form) = editable_oauth_form(state, CloudProvider::GoogleDrive) {
                form.drive_scope = scope;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CancelCloudOAuth => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                if form
                    .oauth_attempt
                    .as_ref()
                    .is_some_and(|attempt| !attempt.is_finishing())
                {
                    form.clear_oauth();
                }
            }
            Task::none()
        }
        ConnectionMessage::CloudOAuthReady(id) => {
            if let Some(attempt) = active_oauth_attempt(state, &id) {
                attempt.approved.send_replace(true);
            }
            Task::none()
        }
        ConnectionMessage::CloudOAuthCompleted {
            id,
            persistence_approved,
            result,
        } => oauth_connect_completed(state, &id, persistence_approved, result),
        ConnectionMessage::SharePoint(message) => sharepoint::handle(state, message),
        ConnectionMessage::CloudWebDavBaseUrlChanged(value) => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.webdav_base_url = value;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CloudWebDavUsernameChanged(value) => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.webdav_username = value;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::CloudWebDavPasswordChanged(value) => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.webdav_password = value;
                form.error_message = None;
            }
            Task::none()
        }
        ConnectionMessage::StartCloudAuthorization => {
            start_cloud_authorization(state);
            Task::none()
        }
        ConnectionMessage::BrowseNetworkShares => browse_network_shares(state),
        ConnectionMessage::NetworkSharesLoaded(result) => network_shares_loaded(state, result),
        ConnectionMessage::NetworkShareSelected(share) => {
            network_share_selected(state, share);
            Task::none()
        }
        ConnectionMessage::PerformConnectNetwork => perform_connect_network(state),
        ConnectionMessage::PerformConnectCloud => perform_connect_cloud(state),
        ConnectionMessage::ConnectNetworkCompleted(result) => {
            connect_network_completed(state, result)
        }
        ConnectionMessage::ConnectCloudCompleted(result) => connect_cloud_completed(state, result),
        ConnectionMessage::DisconnectCloudAccount(path) => {
            state.context_menu = None;
            let failure_title = tr("connections-disconnect-failed");
            let not_saved = tr("connections-disconnect-not-saved");
            let guidance = app_runtime().backend_error_guidance();
            Task::perform(
                async move {
                    let account_path = path.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        app_runtime().disconnect_cloud_account(
                            Path::new(&account_path),
                            not_saved,
                            &guidance,
                        )
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    (path, result, failure_title)
                },
                |(path, result, failure_title)| {
                    ConnectionMessage::DisconnectCloudAccountCompleted {
                        path,
                        result,
                        failure_title,
                    }
                    .into()
                },
            )
        }
        ConnectionMessage::DisconnectCloudAccountCompleted {
            path,
            result,
            failure_title,
        } => {
            if let Err(message) = result {
                state.add_notification(
                    NotificationSeverity::Error,
                    failure_title,
                    message,
                    vec![NotificationAction::Dismiss],
                );
                return Task::none();
            }
            let primary = Path::new(&path);
            let shared = shared_drive_root_for_account(primary);
            let paths = std::iter::once(primary)
                .chain(shared.as_deref())
                .collect::<Vec<_>>();
            for group in &mut state.sidebar_groups {
                group
                    .items
                    .retain(|item| !paths.contains(&Path::new(&item.path)));
            }
            Task::batch([
                leave_disconnected_roots(state, &paths),
                Task::done(Message::SaveLayoutConfig),
            ])
        }
        ConnectionMessage::UnmountVolume(path) => {
            let unmount_path = path;
            unmount_completion_task(async move {
                tokio::task::spawn_blocking(move || {
                    iris_platform_integration::mount::unmount_volume(Path::new(&unmount_path))
                        .map(|_| unmount_path)
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| error.to_string())
            })
        }
        ConnectionMessage::UnmountVolumeCompleted {
            result: Ok(path), ..
        } => {
            app_runtime().unregister_mount(Path::new(&path));
            for group in &mut state.sidebar_groups {
                group.items.retain(|item| item.path != path);
            }
            leave_disconnected_roots(state, &[Path::new(&path)])
        }
        ConnectionMessage::UnmountVolumeCompleted {
            result: Err(message),
            failure_title,
        } => {
            // The volume is still mounted, so the listings stay as they are.
            state.add_notification(
                NotificationSeverity::Error,
                failure_title,
                message,
                vec![NotificationAction::Dismiss],
            );
            Task::none()
        }
    }
}

/// Moves every tab that shows the disconnected root to the home folder; active tabs reload now,
/// the others when they are next shown.
fn leave_disconnected_roots(state: &mut AppState, paths: &[&Path]) -> Task<Message> {
    let fallback = dirs_next::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
        .to_string_lossy()
        .into_owned();
    let mut active_panes = Vec::new();
    for (pane_idx, is_active, tab) in state.all_tabs_mut() {
        if !paths
            .iter()
            .any(|path| Path::new(&tab.current_path).starts_with(path))
        {
            continue;
        }
        if is_active {
            active_panes.push(pane_idx);
        } else {
            tab.set_directory_target(fallback.clone().into());
            tab.push_to_history(tab.directory_target());
        }
    }
    Task::batch(
        active_panes
            .into_iter()
            .map(|pane_idx| navigate_pane_to_path(state, pane_idx, fallback.clone()))
            .collect::<Vec<_>>(),
    )
}

pub fn set_network_protocol(state: &mut AppState, protocol: NetworkProtocol) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.protocol = protocol;
        form.available_shares = None;
        form.error_message = None;
    }
}

pub fn set_cloud_provider(state: &mut AppState, provider: CloudProvider) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        if form.provider != provider {
            form.clear_oauth();
        }
        form.provider = provider;
        form.error_message = None;
    }
}

pub fn network_server_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.server = value;
        form.available_shares = None;
        form.error_message = None;
    }
}

pub fn network_smb_port_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.smb_port_input = value;
        form.error_message = None;
    }
}

pub fn network_share_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.share_path = value;
        form.error_message = None;
    }
}

pub fn network_username_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.username = value;
        form.available_shares = None;
        form.error_message = None;
    }
}

pub fn browse_network_shares(state: &mut AppState) -> Task<Message> {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        if form.server.is_empty() {
            form.error_message = Some(tr("connections-server-required"));
            return Task::none();
        }

        form.browsing_shares = true;
        form.error_message = None;
        let protocol = form.protocol;
        let server = form.server.clone();
        let username = form.username.clone();
        let locale = capture_locale();
        return Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    iris_platform_integration::mount::list_network_shares(
                        to_mount_protocol(protocol),
                        &server,
                        if username.is_empty() {
                            None
                        } else {
                            Some(username.as_str())
                        },
                    )
                    .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| {
                    tr_with_locale(
                        locale,
                        "connections-internal-error",
                        &[("error", error.to_string().into())],
                    )
                })?
            },
            |result| ConnectionMessage::NetworkSharesLoaded(result).into(),
        );
    }

    Task::none()
}

pub fn network_shares_loaded(
    state: &mut AppState,
    result: Result<Vec<String>, String>,
) -> Task<Message> {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.browsing_shares = false;
        match result {
            Ok(shares) => {
                if shares.is_empty() {
                    form.error_message = Some(tr("connections-shares-empty"));
                    form.available_shares = None;
                } else {
                    if form.share_path.is_empty() {
                        form.share_path = shares[0].clone();
                    }
                    form.available_shares = Some(shares);
                    form.error_message = None;
                }
            }
            Err(error) => {
                form.error_message = Some(tr_with(
                    "connections-browse-shares-failed",
                    &[("error", (&error).into())],
                ));
                form.available_shares = None;
            }
        }
    }

    Task::none()
}

pub fn network_share_selected(state: &mut AppState, share: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.share_path = share;
        form.error_message = None;
    }
}

pub fn network_smb_domain_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.smb_domain = value;
        form.error_message = None;
    }
}

pub fn network_smb_password_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
        form.smb_password = value;
        form.error_message = None;
    }
}

pub fn cloud_display_name_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        if form.oauth_attempt.is_some() {
            return;
        }
        form.display_name = value;
        form.error_message = None;
    }
}

pub fn cloud_s3_bucket_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.s3_bucket = value;
        form.error_message = None;
    }
}

pub fn cloud_s3_region_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.s3_region = value;
        form.error_message = None;
    }
}

pub fn cloud_s3_endpoint_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.s3_endpoint_url = value;
        form.s3_conditional_writes_confirmed = false;
        form.error_message = None;
    }
}

pub fn cloud_s3_prefix_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.s3_prefix = value;
        form.error_message = None;
    }
}

pub fn cloud_pcloud_client_id_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.pcloud_client_id = value;
        form.error_message = None;
    }
}

pub fn cloud_pcloud_redirect_url_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.pcloud_redirect_url = value;
        form.error_message = None;
    }
}

pub fn cloud_pcloud_callback_changed(state: &mut AppState, value: String) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        form.pcloud_callback_url = value;
        form.error_message = None;
    }
}

pub fn start_cloud_authorization(state: &mut AppState) {
    if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
        if form.provider == CloudProvider::PCloud {
            match app_runtime()
                .begin_pcloud_authorization(&form.pcloud_client_id, &form.pcloud_redirect_url)
            {
                Ok(authorization) => {
                    form.pcloud_auth_url = Some(authorization.url.clone());
                    form.pcloud_auth_state = Some(authorization.state);
                    form.error_message = default_app::open_url(&authorization.url)
                        .err()
                        .map(|error| error.to_string());
                }
                Err(error) => {
                    form.error_message = Some(error);
                }
            }
        }
    }
}

pub fn perform_connect_network(state: &mut AppState) -> Task<Message> {
    if let Some(form) = active_network_form(&state.active_dialog) {
        let protocol = form.protocol;
        let server = form.server.clone();
        let share_name = form.share_path.clone();
        let username = form.username.clone();
        let display_name = format_network_display_name(&protocol, &server, &share_name);

        if protocol == NetworkProtocol::Smb {
            let Some(port) = parse_smb_port_input(&form.smb_port_input) else {
                if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
                    form.error_message = Some(tr("connections-smb-port-invalid"));
                }
                return Task::none();
            };
            if !form.smb_credentials_complete() {
                if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
                    form.error_message = Some(tr("connections-smb-credentials-incomplete"));
                }
                return Task::none();
            }
            let domain = form.smb_domain.clone();
            let password = form.smb_password.clone();
            let allow_guest = form.smb_allow_guest;
            return Task::perform(
                async move {
                    app_runtime()
                        .connect_smb_native(SmbNativeConnectRequest {
                            display_name,
                            server,
                            port,
                            share_name,
                            username: (!username.trim().is_empty()).then_some(username),
                            domain: (!domain.trim().is_empty()).then_some(domain),
                            password: (!password.is_empty()).then_some(password),
                            allow_guest,
                        })
                        .await
                        .map(network_sidebar_item)
                },
                |result| ConnectionMessage::ConnectNetworkCompleted(result).into(),
            );
        }

        let locale = capture_locale();
        return Task::perform(
            async move {
                let mounted = tokio::task::spawn_blocking(move || {
                    iris_platform_integration::mount::mount_network_share(
                        &iris_platform_integration::mount::NetworkMountRequest {
                            protocol: to_mount_protocol(protocol),
                            server,
                            share_path: share_name.clone(),
                            username: if username.is_empty() {
                                None
                            } else {
                                Some(username)
                            },
                        },
                    )
                })
                .await
                .map_err(|error| {
                    tr_with_locale(
                        locale,
                        "connections-internal-error",
                        &[("error", error.to_string().into())],
                    )
                })?
                .map_err(|error| error.to_string())?;
                let path = mounted
                    .mount_path
                    .to_str()
                    .ok_or_else(|| {
                        tr_with_locale(locale, "connections-mount-path-unsupported", &[])
                    })?
                    .to_owned();
                let _ = app_runtime()
                    .register_network_mount(&mounted.mount_path, to_mount_protocol(protocol));

                Ok(SidebarItem {
                    name: display_name,
                    path,
                    badge: "N".to_string(),
                    badge_color: [0.5, 0.5, 0.5, 1.0],
                    ejectable: false,
                })
            },
            |result| ConnectionMessage::ConnectNetworkCompleted(result).into(),
        );
    }

    Task::none()
}

fn network_sidebar_item(location: CloudSidebarLocation) -> SidebarItem {
    SidebarItem {
        name: location.name,
        path: location.path,
        badge: "N".to_string(),
        badge_color: [0.5, 0.5, 0.5, 1.0],
        ejectable: false,
    }
}

pub fn perform_connect_cloud(state: &mut AppState) -> Task<Message> {
    let cloud_form_visible = !matches!(&state.active_dialog, Some(DialogState::Settings { selected_section, .. }) if *selected_section != SettingsSection::Connections);
    let Some(form) = active_cloud_form_mut(&mut state.active_dialog) else {
        return Task::none();
    };
    let display_name = form.display_name.clone();
    let completed = |result| ConnectionMessage::ConnectCloudCompleted(result).into();
    let single = move |result: Result<CloudSidebarLocation, String>| {
        completed(result.map(|item| vec![item]))
    };
    match form.provider {
        CloudProvider::S3 => {
            let bucket = form.s3_bucket.clone();
            let region = form.s3_region.clone();
            let endpoint = (!form.s3_endpoint_url.is_empty()).then(|| form.s3_endpoint_url.clone());
            let conditional_writes = form.s3_conditional_writes_confirmed;
            let prefix = (!form.s3_prefix.is_empty()).then(|| form.s3_prefix.clone());
            Task::perform(
                async move {
                    app_runtime()
                        .connect_s3_account(
                            display_name,
                            bucket,
                            region,
                            endpoint,
                            conditional_writes,
                            prefix,
                        )
                        .await
                },
                completed,
            )
        }
        CloudProvider::PCloud => {
            let guidance = app_runtime().backend_error_guidance();
            let callback_url = form.pcloud_callback_url.clone();
            let Some(expected_state) = form.pcloud_auth_state.clone() else {
                form.error_message = Some(tr("connections-pcloud-authorize-first"));
                return Task::none();
            };
            Task::perform(
                async move {
                    app_runtime()
                        .connect_pcloud_account(
                            display_name,
                            callback_url,
                            &expected_state,
                            guidance,
                        )
                        .await
                },
                single,
            )
        }
        CloudProvider::GoogleDrive | CloudProvider::OneDrive if cloud_form_visible => {
            perform_connect_oauth(form, |url| default_app::open_url(url).is_ok())
        }
        CloudProvider::GoogleDrive | CloudProvider::OneDrive => Task::none(),
        CloudProvider::SharePoint if cloud_form_visible => {
            sharepoint::perform_connect(form, |url| default_app::open_url(url).is_ok())
        }
        CloudProvider::SharePoint => Task::none(),
        CloudProvider::WebDav => {
            let guidance = app_runtime().backend_error_guidance();
            let base_url = form.webdav_base_url.as_str().to_owned();
            let secret = WebDavSecret::new(
                form.webdav_username.as_str().to_owned(),
                form.webdav_password.as_str().to_owned(),
            );
            Task::perform(
                async move {
                    app_runtime()
                        .connect_webdav_account(display_name, base_url, secret, guidance)
                        .await
                },
                single,
            )
        }
    }
}

pub fn connect_network_completed(
    state: &mut AppState,
    result: Result<SidebarItem, String>,
) -> Task<Message> {
    match result {
        Ok(item) => {
            add_item_to_group(state, SidebarGroupKind::Volumes, item.clone());
            state.active_dialog = None;
            navigate_to_path(state, item.path)
        }
        Err(message) => {
            if let Some(form) = active_network_form_mut(&mut state.active_dialog) {
                form.error_message = Some(message);
            }
            Task::none()
        }
    }
}

pub fn connect_cloud_completed(
    state: &mut AppState,
    result: Result<Vec<CloudSidebarLocation>, String>,
) -> Task<Message> {
    match result {
        Ok(locations) => {
            let primary = locations.first().map(|item| item.path.clone());
            add_cloud_locations(state, locations);
            state.active_dialog = None;
            primary.map_or_else(Task::none, |path| navigate_to_path(state, path))
        }
        Err(message) => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.error_message = Some(message);
            }
            Task::none()
        }
    }
}

/// Replaces the OS-mounted volumes; native SMB connections in the same group are not OS mounts
/// and stay until they are disconnected.
pub fn sync_mounted_volume_group(state: &mut AppState, volumes: Vec<MountedVolume>) {
    let group = group_of_kind(state, SidebarGroupKind::Volumes);
    let native_connections = std::mem::take(&mut group.items)
        .into_iter()
        .filter(|item| app_runtime().is_virtual_display_path(&item.path));
    group.items = volumes
        .into_iter()
        .filter_map(|volume| {
            Some(SidebarItem {
                name: volume.name,
                path: volume.mount_path.into_os_string().into_string().ok()?,
                badge: "V".to_string(),
                badge_color: [0.5, 0.5, 0.5, 1.0],
                ejectable: volume.ejectable,
            })
        })
        .chain(native_connections)
        .collect();
}

pub fn cloud_backends_loaded(state: &mut AppState, locations: Vec<CloudSidebarLocation>) {
    group_of_kind(state, SidebarGroupKind::Cloud).items =
        locations.into_iter().map(cloud_sidebar_item).collect();
}

fn add_cloud_locations(state: &mut AppState, locations: Vec<CloudSidebarLocation>) {
    for item in locations.into_iter().map(cloud_sidebar_item) {
        add_item_to_group(state, SidebarGroupKind::Cloud, item);
    }
}

pub fn add_item_to_group(state: &mut AppState, kind: SidebarGroupKind, item: SidebarItem) {
    let group = group_of_kind(state, kind);
    if !group
        .items
        .iter()
        .any(|existing| existing.path == item.path)
    {
        group.items.push(item);
    }
}

/// The group of `kind`, created if missing: system groups go before the user's groups, the
/// others after them.
pub(crate) fn group_of_kind(state: &mut AppState, kind: SidebarGroupKind) -> &mut SidebarGroup {
    let index = match state
        .sidebar_groups
        .iter()
        .position(|group| group.kind == kind)
    {
        Some(index) => index,
        None => {
            let insert_at = if kind.is_system() {
                state
                    .sidebar_groups
                    .iter()
                    .position(|group| !group.is_system())
                    .unwrap_or(state.sidebar_groups.len())
            } else {
                state.sidebar_groups.len()
            };
            state
                .sidebar_groups
                .insert(insert_at, SidebarGroup::new(kind));
            insert_at
        }
    };
    &mut state.sidebar_groups[index]
}

fn active_network_form(dialog: &Option<DialogState>) -> Option<&NetworkConnectFormState> {
    match dialog {
        Some(DialogState::Settings { network_form, .. }) => Some(network_form),
        Some(DialogState::ConnectNetwork { form }) => Some(form),
        _ => None,
    }
}

fn active_network_form_mut(
    dialog: &mut Option<DialogState>,
) -> Option<&mut NetworkConnectFormState> {
    match dialog {
        Some(DialogState::Settings { network_form, .. }) => Some(network_form),
        Some(DialogState::ConnectNetwork { form }) => Some(form),
        _ => None,
    }
}

fn editable_oauth_form(
    state: &mut AppState,
    provider: CloudProvider,
) -> Option<&mut CloudConnectFormState> {
    active_cloud_form_mut(&mut state.active_dialog)
        .filter(|form| form.provider == provider && form.oauth_attempt.is_none())
}

fn active_cloud_form(dialog: &Option<DialogState>) -> Option<&CloudConnectFormState> {
    match dialog {
        Some(DialogState::Settings { cloud_form, .. }) => Some(cloud_form.as_ref()),
        Some(DialogState::ConnectCloud { form }) => Some(form),
        _ => None,
    }
}

fn active_cloud_form_mut(dialog: &mut Option<DialogState>) -> Option<&mut CloudConnectFormState> {
    match dialog {
        Some(DialogState::Settings { cloud_form, .. }) => Some(cloud_form.as_mut()),
        Some(DialogState::ConnectCloud { form }) => Some(form),
        _ => None,
    }
}

fn format_network_display_name(protocol: &NetworkProtocol, server: &str, share: &str) -> String {
    let share_clean = share.trim_start_matches('/');
    match protocol {
        NetworkProtocol::Smb => format!("{} ({})", share_clean, server),
        NetworkProtocol::Nfs => format!("{}:{}", server, share_clean),
    }
}

fn to_mount_protocol(
    protocol: NetworkProtocol,
) -> iris_platform_integration::mount::NetworkMountProtocol {
    match protocol {
        NetworkProtocol::Smb => iris_platform_integration::mount::NetworkMountProtocol::Smb,
        NetworkProtocol::Nfs => iris_platform_integration::mount::NetworkMountProtocol::Nfs,
    }
}

fn cloud_sidebar_item(location: CloudSidebarLocation) -> SidebarItem {
    SidebarItem {
        name: if is_shared_drive_root(Path::new(&location.path)) {
            shared_drive_display_name(&location.name)
        } else {
            location.name
        },
        path: location.path,
        badge: "Cl".to_string(),
        badge_color: [0.2, 0.6, 0.85, 1.0],
        ejectable: false,
    }
}

#[cfg(test)]
mod tests;
