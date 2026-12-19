use crate::config::SavedSftpLocation;
use crate::remote_transport::SshAuthKind;
use crate::runtime::{SharePointChoice, SharePointPage, SharePointPickerSession};
use iris_backends::google_drive::oauth::DriveScope;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum CacheEncryptionPolicy {
    Never,
    Always,
    Auto,
}

pub const DEFAULT_NOTIFICATION_TIMEOUT_SECS: u64 = 7;
pub const MAX_NOTIFICATION_TIMEOUT_SECS: u64 = 120;

pub fn normalize_notification_timeout_secs(secs: u64) -> u64 {
    secs.min(MAX_NOTIFICATION_TIMEOUT_SECS)
}

pub fn parse_notification_timeout_input_secs(value: &str) -> Option<u64> {
    let secs = value.trim().parse::<u64>().ok()?;
    (secs <= MAX_NOTIFICATION_TIMEOUT_SECS).then_some(secs)
}

pub fn notification_timeout_input_from_secs(secs: u64) -> String {
    secs.to_string()
}

impl CacheEncryptionPolicy {
    pub fn i18n_key(self) -> &'static str {
        match self {
            CacheEncryptionPolicy::Never => "cache-encryption-policy-never",
            CacheEncryptionPolicy::Always => "cache-encryption-policy-always",
            CacheEncryptionPolicy::Auto => "cache-encryption-policy-auto",
        }
    }

    pub const ALL: [CacheEncryptionPolicy; 3] = [
        CacheEncryptionPolicy::Auto,
        CacheEncryptionPolicy::Always,
        CacheEncryptionPolicy::Never,
    ];
}

impl std::fmt::Display for CacheEncryptionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::i18n::tr(self.i18n_key()))
    }
}

/// What a sidebar group holds; groups are found by kind, never by their (translated) name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGroupKind {
    /// Home, Desktop, ... (filled at start-up).
    Places,
    /// Mounted volumes (kept in sync with the OS).
    Volumes,
    /// Connected cloud storage.
    Cloud,
    /// Created by "Add to favorites".
    Favorites,
    /// Created by the user.
    Custom,
}

impl SidebarGroupKind {
    /// System groups are filled by the app: their items are not saved, they cannot be renamed
    /// or reordered, and their names follow the UI language.
    pub fn is_system(self) -> bool {
        matches!(self, Self::Places | Self::Volumes)
    }

    pub fn default_name_key(self) -> &'static str {
        match self {
            Self::Places => "sidebar-group-places",
            Self::Volumes => "sidebar-group-volumes",
            Self::Cloud => "sidebar-group-cloud",
            Self::Favorites => "sidebar-group-favorites",
            Self::Custom => "sidebar-new-group",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SidebarGroup {
    pub name: String,
    pub collapsed: bool,
    pub items: Vec<SidebarItem>,
    pub kind: SidebarGroupKind,
}

impl SidebarGroup {
    /// An empty group named in the current UI language.
    pub fn new(kind: SidebarGroupKind) -> Self {
        Self {
            name: crate::i18n::tr(kind.default_name_key()),
            collapsed: false,
            items: Vec::new(),
            kind,
        }
    }

    pub fn is_system(&self) -> bool {
        self.kind.is_system()
    }

    /// System groups are always shown in the current language; others keep the stored name.
    pub fn display_name(&self) -> String {
        if self.is_system() {
            crate::i18n::tr(self.kind.default_name_key())
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone, Debug)]
pub struct SidebarItem {
    pub name: String,
    pub path: String,
    pub badge: String,
    pub badge_color: [f32; 4],
    pub ejectable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudProvider {
    S3,
    PCloud,
    GoogleDrive,
    OneDrive,
    SharePoint,
    WebDav,
}

impl CloudProvider {
    pub const ALL: [CloudProvider; 6] = [
        Self::S3,
        Self::PCloud,
        Self::GoogleDrive,
        Self::OneDrive,
        Self::SharePoint,
        Self::WebDav,
    ];

    pub fn label(self) -> &'static str {
        match self {
            CloudProvider::S3 => "S3",
            CloudProvider::PCloud => "pCloud",
            CloudProvider::GoogleDrive => "Google Drive",
            CloudProvider::OneDrive => "OneDrive",
            CloudProvider::SharePoint => "SharePoint",
            CloudProvider::WebDav => "WebDAV",
        }
    }
}

impl std::fmt::Display for CloudProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkProtocol {
    Smb,
    Nfs,
}

impl NetworkProtocol {
    pub const ALL: [NetworkProtocol; 2] = [NetworkProtocol::Smb, NetworkProtocol::Nfs];

    pub fn label(self) -> &'static str {
        match self {
            NetworkProtocol::Smb => "SMB",
            NetworkProtocol::Nfs => "NFS",
        }
    }
}

impl std::fmt::Display for NetworkProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label())
    }
}

pub const DEFAULT_SMB_PORT_INPUT: &str = "445";

pub fn parse_smb_port_input(value: &str) -> Option<u16> {
    let port = value.trim().parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    Appearance,
    Cache,
    Shortcuts,
    Diagnostics,
    Connections,
    RemoteTransfer,
}

impl SettingsSection {
    pub fn i18n_key(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "settings-section-appearance",
            SettingsSection::Cache => "settings-section-cache",
            SettingsSection::Shortcuts => "settings-section-shortcuts",
            SettingsSection::Diagnostics => "settings-section-diagnostics",
            SettingsSection::Connections => "settings-section-connections",
            SettingsSection::RemoteTransfer => "settings-section-remote-transfer",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NetworkConnectFormState {
    pub protocol: NetworkProtocol,
    pub server: String,
    pub smb_port_input: String,
    pub share_path: String,
    pub username: String,
    pub smb_domain: String,
    pub smb_password: String,
    pub smb_allow_guest: bool,
    pub error_message: Option<String>,
    pub available_shares: Option<Vec<String>>,
    pub browsing_shares: bool,
}

impl Default for NetworkConnectFormState {
    fn default() -> Self {
        Self {
            protocol: NetworkProtocol::Smb,
            server: String::new(),
            smb_port_input: DEFAULT_SMB_PORT_INPUT.to_string(),
            share_path: String::new(),
            username: String::new(),
            smb_domain: String::new(),
            smb_password: String::new(),
            smb_allow_guest: false,
            error_message: None,
            available_shares: None,
            browsing_shares: false,
        }
    }
}

impl NetworkConnectFormState {
    pub fn can_connect(&self) -> bool {
        !self.server.trim().is_empty()
            && !self.share_path.trim().is_empty()
            && (self.protocol != NetworkProtocol::Smb
                || (parse_smb_port_input(&self.smb_port_input).is_some()
                    && self.smb_credentials_complete()))
    }

    pub fn smb_credentials_complete(&self) -> bool {
        let has_identity = !self.username.trim().is_empty()
            || !self.smb_domain.trim().is_empty()
            || !self.smb_password.is_empty();
        (has_identity && !self.username.trim().is_empty() && !self.smb_password.is_empty())
            || (!has_identity && self.smb_allow_guest)
    }
}

/// Input for the OS credential store, not part of a saved location or log message.
#[derive(Clone, Default)]
pub struct SftpSecret(String);

impl From<String> for SftpSecret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl SftpSecret {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn into_nonempty(self) -> Option<String> {
        (!self.0.is_empty()).then_some(self.0)
    }
}

impl std::fmt::Debug for SftpSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, Debug)]
pub struct SftpLocationForm {
    pub(crate) edit_id: Option<String>,
    pub(crate) host: String,
    pub(crate) port: String,
    pub(crate) username: String,
    pub(crate) base_path: String,
    pub(crate) auth: SshAuthKind,
    pub(crate) identity_file: String,
    pub(crate) secret: SftpSecret,
    pub(crate) error_key: Option<&'static str>,
}

impl Default for SftpLocationForm {
    fn default() -> Self {
        Self::new_for_platform(cfg!(unix) || cfg!(windows))
    }
}

impl SftpLocationForm {
    /// New-form defaults use the first authentication method supported on the platform.
    pub(crate) fn new_for_platform(agent_supported: bool) -> Self {
        let auth = SshAuthKind::available_on(agent_supported)
            .first()
            .copied()
            .expect("SFTP must have an available authentication method");
        Self {
            edit_id: None,
            host: String::new(),
            port: "22".into(),
            username: String::new(),
            base_path: "/".into(),
            auth,
            identity_file: String::new(),
            secret: SftpSecret::default(),
            error_key: None,
        }
    }
}

impl From<&SavedSftpLocation> for SftpLocationForm {
    fn from(location: &SavedSftpLocation) -> Self {
        Self {
            edit_id: Some(location.id.clone()),
            host: location.host.clone(),
            port: location.port.to_string(),
            username: location.username.clone(),
            base_path: location.base_path.clone(),
            auth: location.auth,
            identity_file: location.identity_file.clone(),
            secret: SftpSecret::default(),
            error_key: None,
        }
    }
}

/// WebDAV form/message input may contain credentials, even in a URL before validation.
#[derive(Clone, Default)]
pub struct WebDavInput(String);

impl From<String> for WebDavInput {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl WebDavInput {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for WebDavInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, Debug)]
pub struct CloudOAuthAttempt {
    pub(crate) id: Arc<()>,
    // Dropping the form-side sender cancels authorization. Approval allows the task
    // to persist the account, after which it must report the result even if this form closes.
    pub(crate) approved: watch::Sender<bool>,
}

impl CloudOAuthAttempt {
    pub fn is_finishing(&self) -> bool {
        *self.approved.borrow()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SharePointPicker {
    pub session: Arc<SharePointPickerSession>,
    pub query: String,
    pub sites: Option<SharePointPage>,
    pub site: Option<SharePointChoice>,
    pub libraries: Option<SharePointPage>,
    pub library: Option<SharePointChoice>,
    pub loading: bool,
}

impl SharePointPicker {
    pub fn new(session: Arc<SharePointPickerSession>) -> Self {
        Self {
            session,
            query: String::new(),
            sites: None,
            site: None,
            libraries: None,
            library: None,
            loading: false,
        }
    }

    pub fn clear_site(&mut self) {
        self.site = None;
        self.libraries = None;
        self.library = None;
    }

    pub fn selection(&self) -> Option<(&SharePointChoice, &SharePointChoice)> {
        if self.loading {
            return None;
        }
        Some((self.site.as_ref()?, self.library.as_ref()?))
    }
}

#[derive(Clone, Debug)]
pub struct CloudConnectFormState {
    pub provider: CloudProvider,
    pub display_name: String,
    pub s3_bucket: String,
    pub s3_region: String,
    pub s3_endpoint_url: String,
    pub s3_conditional_writes_confirmed: bool,
    pub s3_prefix: String,
    pub pcloud_client_id: String,
    pub pcloud_redirect_url: String,
    pub pcloud_callback_url: String,
    pub pcloud_auth_url: Option<String>,
    pub pcloud_auth_state: Option<String>,
    pub drive_client_id: String,
    pub one_drive_client_id: String,
    pub sharepoint_client_id: String,
    pub(crate) sharepoint_picker: Option<Box<SharePointPicker>>,
    pub drive_scope: DriveScope,
    pub oauth_attempt: Option<CloudOAuthAttempt>,
    pub webdav_base_url: WebDavInput,
    pub webdav_username: WebDavInput,
    pub webdav_password: WebDavInput,
    pub error_message: Option<String>,
}

impl Default for CloudConnectFormState {
    fn default() -> Self {
        Self {
            provider: CloudProvider::S3,
            display_name: String::new(),
            s3_bucket: String::new(),
            s3_region: String::new(),
            s3_endpoint_url: String::new(),
            s3_conditional_writes_confirmed: false,
            s3_prefix: String::new(),
            pcloud_client_id: String::new(),
            pcloud_redirect_url: "http://127.0.0.1/iris-pcloud".to_string(),
            pcloud_callback_url: String::new(),
            pcloud_auth_url: None,
            pcloud_auth_state: None,
            drive_client_id: String::new(),
            one_drive_client_id: String::new(),
            sharepoint_client_id: String::new(),
            sharepoint_picker: None,
            drive_scope: DriveScope::File,
            oauth_attempt: None,
            webdav_base_url: WebDavInput::default(),
            webdav_username: WebDavInput::default(),
            webdav_password: WebDavInput::default(),
            error_message: None,
        }
    }
}

impl CloudConnectFormState {
    pub(crate) fn clear_oauth(&mut self) {
        self.oauth_attempt = None;
        if self.sharepoint_picker.take().is_some() {
            self.error_message = None;
        }
    }

    pub(crate) fn oauth_client_id(&self) -> Option<&str> {
        match self.provider {
            CloudProvider::GoogleDrive => Some(&self.drive_client_id),
            CloudProvider::OneDrive => Some(&self.one_drive_client_id),
            CloudProvider::SharePoint => Some(&self.sharepoint_client_id),
            _ => None,
        }
    }

    pub fn can_connect(&self) -> bool {
        !self.display_name.is_empty()
            && match self.provider {
                CloudProvider::S3 => !self.s3_bucket.is_empty() && !self.s3_region.is_empty(),
                CloudProvider::PCloud => {
                    !self.pcloud_client_id.is_empty()
                        && !self.pcloud_redirect_url.is_empty()
                        && !self.pcloud_callback_url.is_empty()
                }
                CloudProvider::GoogleDrive | CloudProvider::OneDrive => {
                    self.oauth_attempt.is_none()
                        && !self.display_name.trim().is_empty()
                        && self
                            .oauth_client_id()
                            .is_some_and(|id| !id.trim().is_empty())
                }
                CloudProvider::SharePoint => match &self.sharepoint_picker {
                    Some(picker) => picker.selection().is_some(),
                    None => {
                        self.oauth_attempt.is_none()
                            && !self.display_name.trim().is_empty()
                            && !self.sharepoint_client_id.trim().is_empty()
                    }
                },
                CloudProvider::WebDav => {
                    !self.webdav_base_url.as_str().trim().is_empty()
                        && !self.webdav_username.as_str().is_empty()
                }
            }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarDropTarget {
    BeforeGroup(usize),
    ItemPosition { group: usize, position: usize },
}
