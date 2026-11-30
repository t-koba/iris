use super::helpers::navigate_to_path;
use super::pane::navigate_pane_to_path;
use crate::i18n::{capture_locale, tr, tr_with, tr_with_locale};
use crate::messages::{ConnectionMessage, Message};
use crate::runtime::{app_runtime, CloudSidebarLocation, SmbNativeConnectRequest};
use crate::state::{
    parse_smb_port_input, AppState, CloudConnectFormState, CloudProvider, DialogState,
    NetworkConnectFormState, NetworkProtocol, NotificationAction, NotificationSeverity,
    SidebarGroup, SidebarGroupKind, SidebarItem,
};
use iced::Task;
use iris_platform_integration::mount::MountedVolume;
use std::future::Future;
use std::path::Path;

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
            leave_unmounted_volume(state, Path::new(&path))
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

/// Moves every tab that shows the ejected volume to the home folder; active tabs reload now,
/// the others when they are next shown.
fn leave_unmounted_volume(state: &mut AppState, mount_path: &Path) -> Task<Message> {
    let fallback = dirs_next::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
        .to_string_lossy()
        .into_owned();
    let mut active_panes = Vec::new();
    for (pane_idx, is_active, tab) in state.all_tabs_mut() {
        if !Path::new(&tab.current_path).starts_with(mount_path) {
            continue;
        }
        if is_active {
            active_panes.push(pane_idx);
        } else {
            tab.current_path = fallback.clone();
            tab.push_to_history(fallback.clone());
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
                Ok(url) => {
                    form.pcloud_auth_url = Some(url.clone());
                    form.error_message = iris_platform_integration::default_app::open_url(&url)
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
    if let Some(form) = active_cloud_form(&state.active_dialog) {
        let provider = form.provider;
        let display_name = form.display_name.clone();
        let s3_bucket = form.s3_bucket.clone();
        let s3_region = form.s3_region.clone();
        let s3_endpoint_url = form.s3_endpoint_url.clone();
        let s3_conditional_writes_confirmed = form.s3_conditional_writes_confirmed;
        let s3_prefix = form.s3_prefix.clone();
        let pcloud_callback_url = form.pcloud_callback_url.clone();
        // Capture localized credential messages on the UI thread before entering Task::perform;
        // async workers have their own thread-local locale and may migrate between threads.
        let guidance = app_runtime().backend_error_guidance();
        return Task::perform(
            async move {
                match provider {
                    CloudProvider::S3 => app_runtime()
                        .connect_s3_account(
                            display_name,
                            s3_bucket,
                            s3_region,
                            (!s3_endpoint_url.is_empty()).then_some(s3_endpoint_url),
                            s3_conditional_writes_confirmed,
                            (!s3_prefix.is_empty()).then_some(s3_prefix),
                            &guidance,
                        )
                        .await
                        .map(cloud_sidebar_item),
                    CloudProvider::PCloud => app_runtime()
                        .connect_pcloud_account(display_name, pcloud_callback_url, &guidance)
                        .await
                        .map(cloud_sidebar_item),
                }
            },
            |result| ConnectionMessage::ConnectCloudCompleted(result).into(),
        );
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
    result: Result<SidebarItem, String>,
) -> Task<Message> {
    match result {
        Ok(item) => {
            add_item_to_group(state, SidebarGroupKind::Cloud, item.clone());
            state.active_dialog = None;
            navigate_to_path(state, item.path)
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

pub fn cloud_backends_loaded(state: &mut AppState, items: Vec<SidebarItem>) {
    group_of_kind(state, SidebarGroupKind::Cloud).items = items;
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
        name: location.name,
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
