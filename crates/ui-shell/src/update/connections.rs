mod sftp;
mod sharepoint;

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
                let _ = app_runtime()
                    .register_network_mount(&mounted.mount_path, to_mount_protocol(protocol));

                Ok(SidebarItem {
                    name: display_name,
                    path: mounted.mount_path.to_string_lossy().to_string(),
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
                form.error_message =
                    Some("Authorize in the browser first, then paste the callback URL".to_string());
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

enum AuthorizedCloud {
    GoogleDrive(DriveTokens, DriveScope),
    OneDrive(OneDriveTokens),
}

fn perform_connect_oauth(
    form: &mut CloudConnectFormState,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Task<Message> {
    let Some(client_id) = form.oauth_client_id().filter(|_| form.can_connect()) else {
        return Task::none();
    };
    let client_id = client_id.trim().to_owned();
    let id = Arc::new(());
    let (approved, approval) = watch::channel(false);
    form.oauth_attempt = Some(CloudOAuthAttempt {
        id: id.clone(),
        approved,
    });
    form.error_message = None;
    let display_name = form.display_name.trim().to_owned();
    let provider = form.provider;
    let scope = form.drive_scope;
    let authorize = async move {
        let tokens = match provider {
            CloudProvider::GoogleDrive => {
                let oauth = DriveOAuth::new(&client_id).map_err(drive_oauth_error)?;
                let pending = oauth.begin(scope).await.map_err(drive_oauth_error)?;
                open_oauth_browser(pending.authorization_url().to_string(), open_url).await?;
                AuthorizedCloud::GoogleDrive(
                    pending.complete().await.map_err(drive_oauth_error)?,
                    scope,
                )
            }
            CloudProvider::OneDrive => {
                let oauth = OneDriveOAuth::new(&client_id)
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                let pending = oauth
                    .begin()
                    .await
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                open_oauth_browser(pending.authorization_url().to_string(), open_url).await?;
                let tokens = pending
                    .complete()
                    .await
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                if tokens.refresh_token.is_none() {
                    return Err("connections-onedrive-refresh-token-missing");
                }
                AuthorizedCloud::OneDrive(tokens)
            }
            _ => unreachable!("the selected provider has no desktop OAuth client ID"),
        };
        Ok((client_id, tokens))
    };
    oauth_connect_task(
        id,
        approval,
        authorize,
        move |(client_id, tokens)| async move {
            match tokens {
                AuthorizedCloud::GoogleDrive(tokens, scope) => app_runtime()
                    .connect_google_drive_account(display_name, client_id, scope, tokens)
                    .await
                    .map_err(|_| "connections-drive-connect-failed"),
                AuthorizedCloud::OneDrive(tokens) => app_runtime()
                    .connect_one_drive_account(display_name, client_id, tokens)
                    .await
                    .map_err(|_| "connections-onedrive-connect-failed"),
            }
        },
    )
}

async fn open_oauth_browser(
    url: String,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Result<(), &'static str> {
    if tokio::task::spawn_blocking(move || open_url(&url))
        .await
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err("connections-oauth-browser-failed")
    }
}

fn oauth_connect_task<T: Send + 'static, P>(
    id: Arc<()>,
    mut approval: watch::Receiver<bool>,
    authorize: impl Future<Output = Result<T, &'static str>> + Send + 'static,
    persist: impl FnOnce(T) -> P + Send + 'static,
) -> Task<Message>
where
    P: Future<Output = Result<Vec<CloudSidebarLocation>, &'static str>> + Send + 'static,
{
    Task::run(
        iced::stream::channel(1, async move |mut events| {
            let authorized = tokio::select! {
                biased;
                _ = approval.changed() => return, // The form dropped the sender before approval.
                result = authorize => result,
            };
            let (persistence_approved, result) = match authorized {
                Err(key) => (false, Err(key)),
                Ok(tokens) => {
                    // Only a form that still owns this attempt may approve persistence. The task
                    // keeps the tokens while waiting, and the loopback listener is already closed.
                    if events
                        .send(ConnectionMessage::CloudOAuthReady(id.clone()))
                        .await
                        .is_err()
                        || approval.wait_for(|approved| *approved).await.is_err()
                    {
                        return;
                    }
                    (true, persist(tokens).await)
                }
            };
            let _ = events
                .send(ConnectionMessage::CloudOAuthCompleted {
                    id,
                    persistence_approved,
                    result,
                })
                .await;
        }),
        Message::from,
    )
}

fn drive_oauth_error(error: OAuthError) -> &'static str {
    match error {
        OAuthError::InvalidClientId => "connections-drive-client-id-invalid",
        OAuthError::CallbackTimeout => "connections-drive-auth-timeout",
        OAuthError::AuthorizationRejected => "connections-drive-auth-rejected",
        OAuthError::ScopeMismatch => "connections-drive-scope-mismatch",
        _ => "connections-drive-auth-failed",
    }
}

fn one_drive_oauth_error(error: &OAuthErrorKind) -> &'static str {
    match error {
        OAuthErrorKind::InvalidClientId => "connections-onedrive-client-id-invalid",
        OAuthErrorKind::CallbackTimeout => "connections-onedrive-auth-timeout",
        OAuthErrorKind::AuthorizationRejected => "connections-onedrive-auth-rejected",
        OAuthErrorKind::ScopeMismatch => "connections-onedrive-scope-mismatch",
        _ => "connections-onedrive-auth-failed",
    }
}

fn oauth_connect_completed(
    state: &mut AppState,
    id: &Arc<()>,
    persistence_approved: bool,
    result: Result<Vec<CloudSidebarLocation>, &'static str>,
) -> Task<Message> {
    let active = active_oauth_attempt(state, id).is_some();
    match result {
        Ok(locations) if active => return connect_cloud_completed(state, Ok(locations)),
        Ok(locations) => {
            // Persistence was already approved. Show the saved connection without interrupting
            // the user's current dialog or navigation.
            add_cloud_locations(state, locations);
        }
        Err(key) if active => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.oauth_attempt = None;
                form.error_message = Some(tr(key));
            }
        }
        Err(key) if persistence_approved => state.add_notification(
            NotificationSeverity::Error,
            tr("notification-cloud-oauth-connect-failed-title"),
            tr(key),
            vec![NotificationAction::Dismiss],
        ),
        Err(_) => {}
    }
    Task::none()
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
        .map(|volume| SidebarItem {
            name: volume.name,
            path: volume.mount_path.to_string_lossy().to_string(),
            badge: "V".to_string(),
            badge_color: [0.5, 0.5, 0.5, 1.0],
            ejectable: volume.ejectable,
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

fn active_oauth_attempt<'a>(state: &'a AppState, id: &Arc<()>) -> Option<&'a CloudOAuthAttempt> {
    active_cloud_form(&state.active_dialog)?
        .oauth_attempt
        .as_ref()
        .filter(|attempt| Arc::ptr_eq(&attempt.id, id))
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
mod tests {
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
            ConnectionMessage::CloudOAuthClientIdChanged(
                CloudProvider::OneDrive,
                "not-a-guid".into(),
            ),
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
        let _ =
            super::super::dialogs::handle_dialog(&mut state, crate::messages::DialogMessage::Close);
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
                ConnectionMessage::CloudWebDavBaseUrlChanged(
                    "https://dav.invalid/".to_owned().into(),
                ),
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

        sync_mounted_volume_group(&mut state, vec![volume("USB")]);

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
}
