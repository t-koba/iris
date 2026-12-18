mod backend_lifecycle;
mod directory;
mod dnd;
mod drive_local_move;
pub(crate) mod drive_overwrite;
pub(crate) mod drive_transfer_move;
mod fileops_dispatch;
mod jobs_bridge;
mod map_tiles;
mod negative_cache;
mod path_routing;
mod remote_paths;
mod remote_shortcuts;
mod retained_move;
#[cfg(target_os = "linux")]
pub(crate) mod shared_thumbnail_cache;
mod thumbnail_bridge;
mod transfer_driver;
mod transfer_verify;

use backend_lifecycle::google_drive::DriveAccount;
use backend_lifecycle::oauth::{OAuthSecretStore, TokenRevoker};
use backend_lifecycle::one_drive::OneDriveAccount;
use backend_lifecycle::sharepoint::SharePointAccount;
pub use backend_lifecycle::sharepoint::{
    SharePointChoice, SharePointDiscovery, SharePointPage, SharePointPickerSession,
};
pub(crate) use fileops_dispatch::local_list_entry;
pub use fileops_dispatch::CreatedFolder;
#[cfg(windows)]
pub(crate) use retained_move::prepare_retained_proposal;
pub use thumbnail_bridge::ThumbnailGenerationError;
#[cfg(test)]
pub(crate) use transfer_driver::tests::{
    install_cancel_after_destination_write, install_post_resolution_pause, remove_pause_hook,
};

use crate::input::dnd::DndOperation;
use crate::state::{CacheEncryptionPolicy, PendingFileItem};
use dnd::forced_dnd_operation;
use iris_auth::credential_manager::{
    CredentialError, CredentialManager, GoogleDriveSecret, OneDriveSecret, SharePointSecret,
};
use iris_auth::token::TokenSet;
use iris_backends::localfs::adapter::LocalFsAdapter;
use iris_backends::localfs::stable_id::get_stable_id as get_local_stable_id;
use iris_backends::pcloud::adapter::PCloudAdapter;
use iris_backends::pcloud::api_client::{
    PCloudApiClient, DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
    DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
};
use iris_backends::registry::BackendRegistry;
use iris_backends::s3::adapter::{
    S3Adapter, S3Config, S3_CUSTOM_ENDPOINT_CONDITIONAL_WRITES_UNCONFIRMED,
};
use iris_backends::smb::adapter::SmbAdapter;
use iris_backends::smb::connection::SmbConnectionConfig;
use iris_catalog::repository::{
    CachedDirectoryEntry, CachedObject, CatalogRepository, DirectorySnapshot, ThumbnailEntry,
};
use iris_catalog::session_cache::SessionCache;
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::event::{DomainEvent, EventBus};
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::metadata::MetadataLevel;
use iris_core_domain::types::metadata::MetadataResult;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{ExactMove, MoveEndpoint};
use iris_core_domain::types::options::{
    ConflictResolution, CopyOptions, DeleteMode, ExactMoveOptions, MoveOptions,
};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskKind, TaskState};
use iris_jobstore::repository::{PersistedJob, PersistedTask};
use iris_jobstore::writer_task::JobStore;
use iris_path_service::{
    expand_home_path, is_boot_volume_path, join_display_path, normalize_local_path,
    normalize_relative_display_path, parse_pcloud_callback, same_filesystem, sanitize_file_name,
    short_config_hash, url_encode_component,
};
use iris_platform_integration::default_app;
use iris_platform_integration::mount::{
    list_mounted_volumes, MountedVolume, NetworkMountProtocol, VolumeKind,
};
use iris_platform_integration::path::{numbered_sibling_path, unique_sibling_path};
use iris_thumb_preview::encoded::probe_encoded_image_bytes;
use iris_thumb_preview::metadata::ImageMetadata;
use iris_thumb_preview::pipeline::{DirectThumbnailLimits, ThumbnailPipeline};
use iris_transfer::executor::{
    client_relay_copy, delete_source_after_verify, move_via_copy_with_verify_and_control,
    CopyRelayOptions, MoveCopyOptions, ResumableTransferContext, TransferControl, TransferResult,
};
use iris_transfer::job_manager::{ConcurrencyLimits, JobManager};
use iris_transfer::method_selector::{
    select_copy_method, select_move_method, CopyMethod, MoveMethod,
};
use negative_cache::{NegativeCacheKind, NegativePathCache};
use remote_paths::KnownRemotePaths;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration as StdDuration, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::{sleep, Duration};
use tokio_util::sync::CancellationToken;

// Internal completion marker, distinct from formatted backend errors.
pub(crate) const STALE_TRANSFER_DISPATCH: &str =
    "transfer dispatch superseded by a newer cancel generation";

#[derive(Clone, Debug)]
pub struct TransferItemOutcome {
    pub bytes_completed: u64,
    /// Whether the item changed its destination. A skipped item transfers no bytes but must
    /// not be recorded for Undo; an empty file copies zero bytes and still is applied.
    pub applied: bool,
    /// The authoritative installed path for an applied completion, including when it equals
    /// the requested destination. `None` means no install path is known.
    pub installed_path: Option<String>,
    pub(crate) exact_move: Option<Box<ExactMove>>,
    /// Whether Iris owns the installed item well enough to put it in the Undo journal. A
    /// folder merged into a pre-existing destination is applied but not owned as a whole.
    pub undoable: bool,
}

/// Authoritative destination-write knowledge carried by a canceled transfer. Only `NoWrite`
/// licenses replaying a journal entry: every other state leaves the journal outcome unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TransferWriteOutcome {
    /// No destination write was possible before the cancellation was observed.
    #[default]
    NoWrite,
    /// A write may have happened; the destination and journal outcome are ambiguous.
    MayHaveWritten,
    /// A destination was installed, with its authoritative path when one is known.
    Applied { installed_path: Option<String> },
}

/// Failure of one pending item. Cancellation is a settlement of that item, not proof that
/// nothing was written, so it carries the write evidence gathered by the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferFailure {
    Error(String),
    Canceled(TransferWriteOutcome),
}

impl TransferFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Error(error) => error,
            Self::Canceled(_) => "transfer canceled",
        }
    }

    pub fn is_cancellation(&self) -> bool {
        matches!(self, Self::Canceled(_)) || self.message() == "transfer canceled"
    }
}

impl std::fmt::Display for TransferFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl From<String> for TransferFailure {
    fn from(error: String) -> Self {
        Self::Error(error)
    }
}

impl From<&str> for TransferFailure {
    fn from(error: &str) -> Self {
        Self::Error(error.to_string())
    }
}

/// Owns an in-progress directory snapshot generation. Dropping it before completion
/// reclaims its staging rows so a cancelled listing cannot leave permanent cache debris.
pub struct DirectorySnapshotWrite {
    backend_id: BackendId,
    dir_stable_id: StableId,
    generation: u64,
    catalog: Arc<Mutex<CatalogRepository>>,
    completed: bool,
}

impl Drop for DirectorySnapshotWrite {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut catalog = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Err(error) = catalog.abandon_snapshot_generation(
            &self.backend_id.0,
            &self.dir_stable_id.0,
            self.generation,
        ) {
            tracing::warn!(
                backend_id = self.backend_id.0,
                dir_stable_id_hash = %iris_core_domain::observability::path_hash(&self.dir_stable_id.0),
                "failed to abandon directory snapshot generation: {error}"
            );
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum OAuthClient {
    GoogleDrive(String, iris_backends::google_drive::oauth::DriveScope),
    OneDrive(String),
    SharePoint {
        client_id: String,
        site_id: String,
        drive_id: String,
        library_name: String,
    },
}

#[derive(Clone)]
struct RegisteredBackend {
    oauth_client: Option<OAuthClient>,
    oauth_token_revoker: Option<TokenRevoker>,
    backend_id: BackendId,
    root_path: PathBuf,
    kind: VolumeKind,
    display_name: String,
    root_stable_id: StableId,
}

#[derive(Clone)]
struct ResolvedBackend {
    backend_id: BackendId,
    root_path: PathBuf,
    kind: VolumeKind,
    root_stable_id: StableId,
    adapter: Arc<dyn BackendAdapter>,
}

#[derive(Clone, Debug)]
pub struct CloudSidebarLocation {
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct SmbNativeConnectRequest {
    pub display_name: String,
    pub server: String,
    pub port: u16,
    pub share_name: String,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<String>,
    pub allow_guest: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageCategory {
    Thumbnail,
    Index,
    Tile,
    Log,
    Quarantine,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
enum CloudAccountConfig {
    S3 {
        backend_id: String,
        display_name: String,
        bucket: String,
        region: String,
        endpoint_url: Option<String>,
        #[serde(default)]
        custom_endpoint_conditional_writes_confirmed: bool,
        prefix: Option<String>,
    },
    #[serde(rename = "webdav")]
    WebDav {
        backend_id: String,
        display_name: String,
        base_url: String,
    },
    GoogleDrive(DriveAccount),
    #[serde(rename = "onedrive")]
    OneDrive(OneDriveAccount),
    #[serde(rename = "sharepoint")]
    SharePoint(SharePointAccount),
    PCloud {
        backend_id: String,
        display_name: String,
        account_id: String,
        api_base: String,
        #[serde(default = "default_pcloud_transfer_idle_timeout_secs")]
        transfer_idle_timeout_secs: u64,
        #[serde(default = "default_pcloud_max_list_folder_json_bytes")]
        max_list_folder_json_bytes: usize,
    },
}

fn default_pcloud_transfer_idle_timeout_secs() -> u64 {
    DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS
}

fn default_pcloud_max_list_folder_json_bytes() -> usize {
    DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES
}

#[derive(Clone, Debug)]
pub struct ConflictMetadata {
    pub(crate) drive_target: Option<ObjectRef>,
    pub source: ObjectRef,
    pub destination_path: String,
    pub source_size: u64,
    pub destination_size: u64,
    pub source_mtime: Option<SystemTime>,
    pub destination_mtime: Option<SystemTime>,
}

#[derive(Default)]
struct ActiveJobProgress {
    committed_bytes: u64,
    task_bytes: HashMap<TaskId, u64>,
}

struct TrackedThumbnailTask {
    abort_handle: AbortHandle,
    cancel_token: CancellationToken,
}

pub struct AppRuntime {
    event_bus: Arc<EventBus>,
    registry: Mutex<BackendRegistry>,
    backend_error_guidance: Mutex<Arc<BackendErrorGuidance>>,
    registered_backends: Mutex<Vec<RegisteredBackend>>,
    sftp_connection_generations: Mutex<HashMap<String, Arc<CancellationToken>>>,
    persistent_dir: Option<PathBuf>,
    drive_secrets: Arc<dyn OAuthSecretStore<GoogleDriveSecret>>,
    one_drive_secrets: Arc<dyn OAuthSecretStore<OneDriveSecret>>,
    sharepoint_secrets: Arc<dyn OAuthSecretStore<SharePointSecret>>,
    cloud_accounts_lock: tokio::sync::Mutex<()>,
    job_store: Arc<JobStore>,
    job_manager: Arc<JobManager>,
    drive_overwrites: drive_overwrite::DriveOverwrites,
    active_transfers: Mutex<HashMap<u64, Arc<TransferControl>>>,
    active_transfer_progress: Mutex<HashMap<u64, ActiveJobProgress>>,
    catalog: Arc<Mutex<CatalogRepository>>,
    map_tile_cache_writes: AtomicU64,
    session_cache: Option<SessionCache>,
    cache_encryption_policy: Mutex<CacheEncryptionPolicy>,
    direct_thumbnail: Mutex<DirectThumbnailLimits>,
    thumbnail_tasks: Mutex<HashMap<String, TrackedThumbnailTask>>,
    thumbnail_cache_writes: AtomicU64,
    known_remote_paths: Mutex<KnownRemotePaths>,
    negative_path_cache: Mutex<NegativePathCache>,
    /// User-configured remote transfer mappings (SMB/NFS mount -> SSH/rsync).
    remote_transport_mappings: Mutex<Vec<crate::remote_transport::RemoteTransportMapping>>,
    temporary_dir: Mutex<Option<tempfile::TempDir>>,
    /// Windows-only one-time retained Move proposals keyed by prompt/job identity.
    /// The non-Clone proposal stays here; `DialogState` only holds review strings.
    #[cfg(windows)]
    retained_moves: Mutex<HashMap<JobId, iris_transfer::executor::RetainedMoveProposal>>,
}

impl AppRuntime {
    /// The catalog behind its lock. A poisoned lock still yields the guard:
    /// every catalog operation is atomic on its own, so the data is consistent.
    fn catalog(&self) -> std::sync::MutexGuard<'_, CatalogRepository> {
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Apply the selected locale and refresh the guidance on the UI thread.
    pub(crate) fn set_ui_locale(&self, locale: Option<&str>) {
        crate::i18n::initialize(locale);
        let guidance = Arc::new(BackendErrorGuidance::localized());
        *self
            .backend_error_guidance
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = guidance;
    }

    /// Capture the current guidance on the UI thread before launching a task.
    pub(crate) fn backend_error_guidance(&self) -> Arc<BackendErrorGuidance> {
        self.backend_error_guidance
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Returns the in-memory cancellation generation for a job.
    pub fn cancel_generation(&self, job_id: &JobId) -> u64 {
        self.job_manager.cancel_generation(job_id)
    }

    #[cfg(test)]
    pub(crate) fn track_running_job_for_test(&self, job_id: JobId, total_files: u64) {
        self.job_manager
            .track_job(job_id, JobState::Running, total_files, None, vec![]);
    }
}

static APP_RUNTIME: OnceLock<Arc<AppRuntime>> = OnceLock::new();
const REMOTE_SOURCE_METADATA_CACHE_TTL: StdDuration = StdDuration::from_secs(300);
const NEGATIVE_PATH_CACHE_TTL: StdDuration = StdDuration::from_secs(3);
const DIRECTORY_SNAPSHOT_FAST_PATH_TTL: StdDuration = StdDuration::from_secs(30);

pub fn app_runtime() -> &'static Arc<AppRuntime> {
    APP_RUNTIME.get_or_init(AppRuntime::initialize)
}

/// Release process-lifetime temporary state before the GUI exits. The runtime is held in a
/// static, so its `Drop` cannot run on normal shutdown.
pub fn shutdown() {
    if let Some(runtime) = APP_RUNTIME.get() {
        runtime.shutdown();
    }
}

#[cfg(test)]
thread_local! {
    static TEST_JOBS_RUNTIME: std::cell::RefCell<Option<Arc<AppRuntime>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with the Jobs-UI move-record Tasks bound to `runtime`.
///
/// `update::jobs::handle` resolves its Check/Confirm runtime once per dispatch
/// and captures the `Arc` in the returned `Task`, so polling the task after
/// this returns keeps working. Thread-local and held only across a
/// synchronous `handle` call (never across `.await`), so the override stays
/// invisible to tests on other threads and cannot leak across Tokio worker
/// threads.
///
/// Windows-only like its sole caller: the Jobs-UI discard lifecycle that
/// needs an isolated move-record store only runs there.
#[cfg(all(test, windows))]
pub(crate) fn with_test_jobs_runtime<R>(runtime: &Arc<AppRuntime>, f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_JOBS_RUNTIME.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_JOBS_RUNTIME.with(|slot| *slot.borrow_mut() = Some(runtime.clone()));
    let _guard = Guard;
    f()
}

/// Runtime a Jobs-UI move-record Task dispatch should run against: the
/// test-bound isolated runtime when one is installed, otherwise the
/// process-global runtime.
#[cfg(test)]
pub(crate) fn test_jobs_runtime() -> Option<Arc<AppRuntime>> {
    TEST_JOBS_RUNTIME.with(|slot| slot.borrow().clone())
}

impl AppRuntime {
    fn shutdown(&self) {
        self.drive_overwrites.shutdown();
        if let Some(cache) = &self.session_cache {
            cache.shutdown();
        }
        self.temporary_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

/// Snapshot user-facing translations before async work; workers must not consult their own
/// thread-local locale for a message intended for the UI.
pub(crate) struct BackendErrorGuidance {
    auth: String,
    store_initialization: String,
    store_unavailable: String,
    repair: String,
    network_timeout: String,
    network: String,
    source_listing_may_be_stale: String,
    not_found: String,
    permission: String,
    storage_full: String,
    conditional_writes_required: String,
    unsupported: String,
    drive_source_move_unsupported: String,
    drive_existing_target_move_unsupported: String,
    cross_backend_move_unsupported: String,
    conflict: String,
    internal: String,
}

impl BackendErrorGuidance {
    fn localized() -> Self {
        use crate::i18n::tr;
        Self {
            auth: tr("backend-error-auth"),
            store_initialization: tr("backend-error-credential-store-initialization"),
            store_unavailable: tr("backend-error-credential-store"),
            repair: tr("backend-error-credential-repair"),
            network_timeout: tr("backend-error-network-timeout"),
            network: tr("backend-error-network"),
            source_listing_may_be_stale: tr("backend-error-source-listing-may-be-stale"),
            not_found: tr("backend-error-not-found"),
            permission: tr("backend-error-permission"),
            storage_full: tr("backend-error-storage-full"),
            conditional_writes_required: tr("connections-s3-conditional-writes-required"),
            unsupported: tr("backend-error-unsupported"),
            drive_source_move_unsupported: tr("backend-error-drive-source-move-unsupported"),
            drive_existing_target_move_unsupported: tr(
                "backend-error-drive-existing-target-move-unsupported",
            ),
            cross_backend_move_unsupported: tr("backend-error-cross-backend-move-unsupported"),
            conflict: tr("backend-error-conflict"),
            internal: tr("backend-error-internal"),
        }
    }

    fn format_credential(&self, error: CredentialError) -> String {
        match error {
            CredentialError::NotFound { .. } => &self.auth,
            CredentialError::StoreInitializationFailed => &self.store_initialization,
            CredentialError::StoreUnavailable { .. } => &self.store_unavailable,
            CredentialError::InvalidSavedCredential { .. } => &self.repair,
            other => return other.to_string(),
        }
        .clone()
    }

    fn format_backend(&self, error: BackendError) -> String {
        tracing::debug!(error = %error, "backend operation failed");
        match error {
            BackendError::Auth(_) => &self.auth,
            BackendError::CredentialStoreInitializationFailed => &self.store_initialization,
            BackendError::CredentialStoreUnavailable { .. } => &self.store_unavailable,
            BackendError::CredentialRepairRequired { .. } => &self.repair,
            BackendError::Network(detail) if detail.is_timeout => &self.network_timeout,
            BackendError::Network(_) => &self.network,
            BackendError::SourceListingMayBeStale { .. } => &self.source_listing_may_be_stale,
            BackendError::NotFound { .. } => &self.not_found,
            BackendError::PermissionDenied { .. } => &self.permission,
            BackendError::StorageFull => &self.storage_full,
            BackendError::Unsupported { operation }
                if operation == S3_CUSTOM_ENDPOINT_CONDITIONAL_WRITES_UNCONFIRMED =>
            {
                &self.conditional_writes_required
            }
            BackendError::Unsupported { .. } => &self.unsupported,
            BackendError::Conflict { .. } => &self.conflict,
            BackendError::Internal(_) => &self.internal,
        }
        .clone()
    }
}

/// Creates a local directory unless it exists; returns the result of `mkdir`.
async fn create_local_directory_if_missing(
    resolved: &ResolvedBackend,
    path: &Path,
) -> Result<Option<ObjectRef>, String> {
    if tokio::fs::metadata(path).await.is_ok() {
        return Ok(None);
    }

    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent", path.display()))?;
    let parent_ref = ObjectRef {
        context: None,
        local_path_is_lossy: parent.to_str().is_none(),
        key: ObjectKey {
            backend_id: resolved.backend_id.clone(),
            stable_id: get_local_stable_id(parent)
                .unwrap_or_else(|_| StableId(parent.to_string_lossy().to_string())),
        },
        parent_stable_id: None,
        display_path: parent
            .strip_prefix(&resolved.root_path)
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .to_string(),
    };
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no final component", path.display()))?;
    resolved
        .adapter
        .mkdir(&parent_ref, name)
        .await
        .map(Some)
        .map_err(|error| error.to_string())
}

// Verification is read-only and may be dropped; the subsequent irreversible delete is not.
async fn verify_before_move_delete<T>(
    control: &TransferControl,
    verification: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let cancel_token = control.cancel_token();
    let verified = tokio::select! {
        biased;
        () = cancel_token.cancelled() => return Err("transfer canceled".to_string()),
        result = verification => result?,
    };
    if cancel_token.is_cancelled() {
        return Err("transfer canceled".to_string());
    }
    Ok(verified)
}

fn relay_transfer_error(error: BackendError, guidance: &BackendErrorGuidance) -> String {
    if matches!(&error, BackendError::SourceListingMayBeStale { .. }) {
        return guidance.source_listing_may_be_stale.clone();
    }
    // BackendError's Display prefixes Internal errors, while the job driver recognizes
    // this bare cancellation marker. Normalize only the adapter's exact representation.
    if let BackendError::Internal(inner) = &error {
        if inner.downcast_ref::<std::io::Error>().is_some_and(|error| {
            error.kind() == std::io::ErrorKind::Interrupted
                && error.to_string() == "transfer canceled"
        }) {
            return "transfer canceled".to_string();
        }
    }
    error.to_string()
}

async fn wait_if_paused_or_canceled(control: &TransferControl) -> Result<(), String> {
    let mut pause_rx = control.pause_receiver();
    while *pause_rx.borrow() {
        if control.cancel_token().is_cancelled() {
            return Err("transfer canceled".to_string());
        }
        pause_rx
            .changed()
            .await
            .map_err(|_| "pause control channel closed".to_string())?;
    }

    if control.cancel_token().is_cancelled() {
        return Err("transfer canceled".to_string());
    }

    Ok(())
}

/// Interpret a no-follow local metadata probe: only NotFound establishes absence.
fn directory_entry_exists(metadata: std::io::Result<std::fs::Metadata>) -> Result<bool, String> {
    match metadata {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn resolve_destination_path(
    requested_dst: &Path,
    resolution: &ConflictResolution,
) -> Result<PathBuf, String> {
    if !directory_entry_exists(std::fs::symlink_metadata(requested_dst))? {
        return Ok(requested_dst.to_path_buf());
    }

    match resolution {
        ConflictResolution::Overwrite | ConflictResolution::Skip => Ok(requested_dst.to_path_buf()),
        ConflictResolution::Rename => {
            let mut index = 1u64;
            loop {
                let candidate = numbered_sibling_path(requested_dst, index);
                if !directory_entry_exists(std::fs::symlink_metadata(&candidate))? {
                    return Ok(candidate);
                }
                index += 1;
            }
        }
        ConflictResolution::Fail => Err(format!(
            "destination already exists: {}",
            requested_dst.display()
        )),
    }
}

#[cfg(not(test))]
fn runtime_data_dir() -> Option<PathBuf> {
    dirs_next::data_local_dir()
        .or_else(dirs_next::config_dir)
        .map(|dir| dir.join("iris"))
}

#[cfg(windows)]
fn default_local_root() -> PathBuf {
    local_backend_for_path(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\"))).1
}

#[cfg(not(windows))]
fn default_local_root() -> PathBuf {
    PathBuf::from("/")
}

#[cfg(windows)]
fn local_backend_for_path(path: &Path) -> (BackendId, PathBuf) {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return (BackendId("local".to_string()), PathBuf::from(r"C:\"));
    };

    let disk = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            format!("{}:\\", char::from(letter))
        }
        _ => String::from(r"C:\"),
    };
    let root_path = PathBuf::from(&disk);
    (BackendId(format!("local:{}", disk)), root_path)
}
enum RsyncStrategy {
    Ssh,
}

impl RsyncStrategy {
    fn remote_spec(
        &self,
        map: &crate::remote_transport::RemoteTransportMapping,
        local: &Path,
    ) -> Option<String> {
        match self {
            Self::Ssh => map.rsync_ssh_spec_for(local),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
        }
    }
}

async fn rsync_binary_available() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    if let Some(&cached) = CACHE.get() {
        return cached;
    }
    #[cfg(target_os = "windows")]
    let locator = ("where", "rsync.exe");
    #[cfg(not(target_os = "windows"))]
    let locator = ("which", "rsync");
    let available = tokio::process::Command::new(locator.0)
        .arg(locator.1)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    let _ = CACHE.set(available);
    available
}

async fn sum_transferred_bytes(items: &[PendingFileItem]) -> u64 {
    let mut total = 0u64;
    for item in items {
        let src = Path::new(&item.source.display_path);
        if let Ok(meta) = tokio::fs::metadata(src).await {
            total += meta.len();
        }
    }
    total
}

fn persisted_task_id(job_id: &JobId, task_index: usize) -> TaskId {
    TaskId(job_id.0.saturating_mul(1_000_000) + task_index as u64 + 1)
}

/// Bytes of the regular files under `path`, for progress totals. Symlinks are not followed, so a
/// link back to an ancestor cannot make the walk endless.
fn path_total_bytes(path: &Path) -> Option<u64> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_dir() {
        return Some(if metadata.is_file() {
            metadata.len()
        } else {
            0
        });
    }

    let mut total = 0u64;
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        total = total.saturating_add(path_total_bytes(&entry.path())?);
    }
    Some(total)
}

/// Checks a local directory copy before its source is deleted; runs on the blocking pool because
/// it walks both trees and may hash every file.
async fn verify_directory_mirror(
    src: &Path,
    dst: &Path,
    high_risk_path: bool,
) -> Result<(), String> {
    let (src, dst) = (src.to_path_buf(), dst.to_path_buf());
    tokio::task::spawn_blocking(move || verify_path_mirror(&src, &dst, high_risk_path))
        .await
        .map_err(|error| format!("verify task failed: {error}"))?
}

fn verify_path_mirror(src: &Path, dst: &Path, high_risk_path: bool) -> Result<(), String> {
    // A recreated link must point where the original pointed; its target is not part of the copy.
    let is_link = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
    };
    if is_link(src) && is_link(dst) {
        let src_target = std::fs::read_link(src).map_err(|error| error.to_string())?;
        let dst_target = std::fs::read_link(dst).map_err(|error| error.to_string())?;
        if src_target != dst_target {
            return Err(format!(
                "verify failed: link target mismatch src={} dst={}",
                src.display(),
                dst.display()
            ));
        }
        return Ok(());
    }

    let src_meta = std::fs::metadata(src).map_err(|error| error.to_string())?;
    let dst_meta = std::fs::metadata(dst).map_err(|error| error.to_string())?;

    if src_meta.is_dir() != dst_meta.is_dir() {
        return Err(format!(
            "verify failed: type mismatch src={} dst={}",
            src.display(),
            dst.display()
        ));
    }

    if src_meta.is_file() {
        if src_meta.len() != dst_meta.len() {
            return Err(format!(
                "verify failed: size mismatch src={} dst={}",
                src.display(),
                dst.display()
            ));
        }

        // Equal mtimes are expected because copies carry the source's, but a destination may
        // round it (FAT keeps 2 s, exFAT 10 ms), so a difference is settled by content.
        let mtime_differs = match (src_meta.modified(), dst_meta.modified()) {
            (Ok(src_mtime), Ok(dst_mtime)) => src_mtime != dst_mtime,
            _ => false,
        };
        if (high_risk_path || mtime_differs) && hash_path(src)? != hash_path(dst)? {
            return Err(format!(
                "verify failed: content mismatch src={} dst={}",
                src.display(),
                dst.display()
            ));
        }
        return Ok(());
    }

    let src_children = read_dir_map(src)?;
    let dst_children = read_dir_map(dst)?;
    if src_children.len() != dst_children.len() {
        return Err(format!(
            "verify failed: directory child count mismatch src={} dst={}",
            src.display(),
            dst.display()
        ));
    }

    for (name, src_child) in src_children {
        let Some(dst_child) = dst_children.get(&name) else {
            return Err(format!(
                "verify failed: missing destination child '{}' under {}",
                name.to_string_lossy(),
                dst.display()
            ));
        };
        verify_path_mirror(&src_child, dst_child, high_risk_path)?;
    }

    Ok(())
}

fn read_dir_map(path: &Path) -> Result<HashMap<std::ffi::OsString, PathBuf>, String> {
    let mut entries = HashMap::new();
    for entry in std::fs::read_dir(path).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        entries.insert(entry.file_name(), entry.path());
    }
    Ok(entries)
}

fn hash_path(path: &Path) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn backend_type_from_id(backend_id: &BackendId) -> String {
    backend_id
        .0
        .split(':')
        .next()
        .unwrap_or(backend_id.0.as_str())
        .to_string()
}

const SFTP_BACKEND_PREFIX: &str = "sftp:";
const REMOTE_ROOT_MARKER: &str = "__iris_remote__";

/// Saved locations reconnect on demand; their runtime paths cannot be restored from layout.
pub(crate) fn is_sftp_display_path(path: &str) -> bool {
    use std::path::Component::{Normal, RootDir};
    let mut components = Path::new(path).components();
    components.next() == Some(RootDir)
        && components.next() == Some(Normal(REMOTE_ROOT_MARKER.as_ref()))
        && matches!(components.next(), Some(Normal(id)) if id.to_str().is_some_and(|id| id.starts_with(SFTP_BACKEND_PREFIX)))
}

fn virtual_root_path(backend_id: &BackendId) -> PathBuf {
    PathBuf::from("/")
        .join(REMOTE_ROOT_MARKER)
        .join(&backend_id.0)
}

pub(crate) fn cloud_backend_id_for_root(path: &Path) -> Option<BackendId> {
    use std::path::Component;
    let mut components = path.components();
    if components.next()? != Component::RootDir
        || components.next()?.as_os_str() != REMOTE_ROOT_MARKER
    {
        return None;
    }
    let Component::Normal(id) = components.next()? else {
        return None;
    };
    let id = BackendId(id.to_str()?.to_owned());
    (is_cloud_backend_id(&id) && path.as_os_str() == virtual_root_path(&id).as_os_str())
        .then_some(id)
}

fn cloud_account_backend_id(config: &CloudAccountConfig) -> &str {
    match config {
        CloudAccountConfig::S3 { backend_id, .. }
        | CloudAccountConfig::PCloud { backend_id, .. }
        | CloudAccountConfig::WebDav { backend_id, .. } => backend_id,
        CloudAccountConfig::GoogleDrive(account) => &account.backend_id,
        CloudAccountConfig::OneDrive(account) => &account.backend_id,
        CloudAccountConfig::SharePoint(account) => &account.backend_id,
    }
}

const ONE_DRIVE_PREFIX: &str = "onedrive:";
const SHAREPOINT_PREFIX: &str = "sharepoint:";
const GOOGLE_DRIVE_PREFIX: &str = "google-drive:";
const SHARED_DRIVE_PREFIX: &str = "google-drive-shared:";

fn drive_account_suffix(id: &str) -> Option<&str> {
    oauth_account_suffix(id, GOOGLE_DRIVE_PREFIX)
}

fn oauth_account_suffix<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    id.strip_prefix(prefix)
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn shared_drive_backend_id(account_id: &str) -> Option<BackendId> {
    drive_account_suffix(account_id).map(|id| BackendId(format!("{SHARED_DRIVE_PREFIX}{id}")))
}

fn is_shared_drive_backend_id(id: &BackendId) -> bool {
    id.0.starts_with(SHARED_DRIVE_PREFIX)
}

pub(crate) fn is_google_drive_backend_id(id: &BackendId) -> bool {
    id.0.starts_with(GOOGLE_DRIVE_PREFIX) || is_shared_drive_backend_id(id)
}

fn is_cloud_backend_id(backend_id: &BackendId) -> bool {
    is_google_drive_backend_id(backend_id)
        || oauth_account_suffix(&backend_id.0, ONE_DRIVE_PREFIX).is_some()
        || oauth_account_suffix(&backend_id.0, SHAREPOINT_PREFIX).is_some()
        || matches!(
            backend_id.0.split_once(':'),
            Some(("s3" | "pcloud" | "webdav", _))
        )
}

pub(crate) fn shared_drive_root_for_account(path: &Path) -> Option<PathBuf> {
    let account_id = cloud_backend_id_for_root(path)?;
    shared_drive_backend_id(&account_id.0).map(|id| virtual_root_path(&id))
}

pub(crate) fn is_shared_drive_root(path: &Path) -> bool {
    cloud_backend_id_for_root(path).is_some_and(|id| is_shared_drive_backend_id(&id))
}

pub(crate) fn shared_drive_display_name(account: &str) -> String {
    crate::i18n::tr_with(
        "connections-drive-shared-location",
        &[("account", account.into())],
    )
}

#[cfg(test)]
mod credential_error_guidance_tests {
    use super::*;

    #[test]
    fn credential_store_initialization_and_access_failures_route_to_distinct_guidance() {
        use crate::i18n::{initialize, translations_of};
        let restart = translations_of("backend-error-credential-store-initialization");
        let retry = translations_of("backend-error-credential-store");
        assert_eq!(restart.len(), 2);
        assert_eq!(retry.len(), 2);
        assert!(restart[0].contains("Restore your system credential manager"));
        assert!(restart[0].contains("restart Iris"));
        assert!(retry[0].contains("try again"));
        assert!(!retry[0].contains("restart Iris"));

        for (i, locale) in ["en", "ja"].into_iter().enumerate() {
            initialize(Some(locale));
            let guidance = BackendErrorGuidance::localized();
            assert_ne!(restart[i], retry[i]);
            assert_eq!(
                guidance.format_credential(CredentialError::StoreInitializationFailed),
                restart[i]
            );
            assert_eq!(
                guidance.format_backend(BackendError::CredentialStoreInitializationFailed),
                restart[i]
            );
            assert_eq!(
                guidance.format_credential(CredentialError::StoreUnavailable {
                    message: "store locked".into(),
                }),
                retry[i]
            );
            assert_eq!(
                guidance.format_backend(BackendError::CredentialStoreUnavailable {
                    message: "store locked".into(),
                }),
                retry[i]
            );
        }
    }

    #[test]
    fn stale_source_listing_guidance_is_localized_and_captured_before_worker_execution() {
        use crate::i18n::{initialize, translations_of};

        let messages = translations_of("backend-error-source-listing-may-be-stale");
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("Refresh the source folder"));
        assert!(messages[0].contains("listing may be out of date"));
        assert!(messages[1].contains("フォルダーを更新"));

        for (index, (ui_locale, worker_locale)) in
            [("en", "ja"), ("ja", "en")].into_iter().enumerate()
        {
            initialize(Some(ui_locale));
            let expected = crate::i18n::tr("backend-error-source-listing-may-be-stale");
            let direct_guidance = BackendErrorGuidance::localized();
            assert_eq!(
                direct_guidance.format_backend(BackendError::SourceListingMayBeStale {
                    detail: "synthetic HTTP 400".into(),
                }),
                expected
            );
            let guidance = BackendErrorGuidance::localized();
            let actual = std::thread::spawn(move || {
                initialize(Some(worker_locale));
                relay_transfer_error(
                    BackendError::SourceListingMayBeStale {
                        detail: "synthetic HTTP 400".into(),
                    },
                    &guidance,
                )
            })
            .join()
            .unwrap();
            assert_eq!(actual, expected, "locale index {index}");
        }
    }

    #[test]
    fn captured_credential_guidance_is_independent_of_worker_locale() {
        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let expected = crate::i18n::tr("backend-error-credential-store-initialization");
            let guidance = BackendErrorGuidance::localized();
            let actual = std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                guidance.format_credential(CredentialError::StoreInitializationFailed)
            })
            .join()
            .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn known_credential_failures_use_specific_localized_guidance() {
        let guidance = BackendErrorGuidance::localized();
        assert_eq!(
            guidance.format_credential(CredentialError::InvalidSavedCredential {
                message: "bad data".into(),
            }),
            crate::i18n::tr("backend-error-credential-repair")
        );
        assert_eq!(
            guidance.format_credential(CredentialError::NotFound {
                key: "pcloud:account".into(),
            }),
            crate::i18n::tr("backend-error-auth")
        );
        assert_eq!(
            guidance.format_backend(BackendError::CredentialRepairRequired {
                message: "invalid token data".into(),
            }),
            crate::i18n::tr("backend-error-credential-repair")
        );
    }
}

#[cfg(test)]
mod move_cancellation_tests {
    use super::*;

    #[test]
    fn relay_transfer_cancellation_maps_to_driver_marker_only() {
        for (kind, message, expected) in [
            (
                std::io::ErrorKind::Interrupted,
                "transfer canceled",
                "transfer canceled",
            ),
            (
                std::io::ErrorKind::Other,
                "transfer canceled",
                "internal error: transfer canceled",
            ),
            (
                std::io::ErrorKind::Interrupted,
                "another interruption",
                "internal error: another interruption",
            ),
        ] {
            let error = BackendError::Internal(Box::new(std::io::Error::new(kind, message)));
            let guidance = BackendErrorGuidance::localized();
            assert_eq!(relay_transfer_error(error, &guidance), expected);
        }
    }

    #[tokio::test]
    async fn move_verification_guard_wakes_on_cancellation() {
        let control = TransferControl::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let control = control.clone();
            async move {
                verify_before_move_delete(&control, async {
                    started_tx.send(()).unwrap();
                    std::future::pending::<Result<(), String>>().await
                })
                .await
            }
        });
        started_rx.await.unwrap();
        control.cancel();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            Err("transfer canceled".to_string())
        );
    }

    #[tokio::test]
    async fn move_verification_guard_rechecks_and_preserves_uncancelled_results() {
        let control = TransferControl::new();
        assert_eq!(
            verify_before_move_delete(&control, async { Ok(()) }).await,
            Ok(())
        );
        assert_eq!(
            verify_before_move_delete(&control, async { Err::<(), _>("mismatch".to_string()) })
                .await,
            Err("mismatch".to_string())
        );
        assert_eq!(
            verify_before_move_delete(&control, async {
                control.cancel();
                Ok(())
            })
            .await,
            Err("transfer canceled".to_string())
        );
    }
}

#[cfg(test)]
mod cloud_config_tests {
    use super::{
        CloudAccountConfig, DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
        DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
    };

    #[test]
    fn pcloud_idle_timeout_has_a_safe_legacy_default_and_round_trips() {
        let mut saved = serde_json::json!({
            "provider": "p_cloud", "backend_id": "pcloud:test", "display_name": "Test",
            "account_id": "account", "api_base": "https://api.pcloud.com"
        });
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        assert!(matches!(
            config,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
                ..
            }
        ));

        saved["transfer_idle_timeout_secs"] = 7.into();
        saved["max_list_folder_json_bytes"] = 8_388_608usize.into();
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        assert!(matches!(
            config,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8_388_608,
                ..
            }
        ));
        let round_trip: CloudAccountConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(matches!(
            round_trip,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8_388_608,
                ..
            }
        ));
    }

    #[test]
    fn s3_confirmation_defaults_closed_and_round_trips() {
        let mut saved = serde_json::json!({
            "provider": "s3", "backend_id": "s3:test", "display_name": "Test",
            "bucket": "archive", "region": "us-east-1", "endpoint_url": "https://s3.test",
            "prefix": null
        });
        for confirmed in [false, true] {
            if confirmed {
                saved["custom_endpoint_conditional_writes_confirmed"] = true.into();
            }
            let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
            assert!(matches!(&config, CloudAccountConfig::S3 {
                custom_endpoint_conditional_writes_confirmed, ..
            } if *custom_endpoint_conditional_writes_confirmed == confirmed));
            let round_trip: CloudAccountConfig =
                serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
            assert!(matches!(round_trip, CloudAccountConfig::S3 {
                custom_endpoint_conditional_writes_confirmed, ..
            } if custom_endpoint_conditional_writes_confirmed == confirmed));
        }
        saved["custom_endpoint_conditional_writes_confirmed"] = "true".into();
        assert!(serde_json::from_value::<CloudAccountConfig>(saved).is_err());
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod native_path_tests {
    use super::*;

    #[test]
    fn native_name_directory_mirror_keeps_distinct_keys() {
        use std::os::unix::ffi::OsStringExt;
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let native = std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec());
        let alias = std::ffi::OsString::from("native-\u{fffd}.txt");
        for dir in [src.path(), dst.path()] {
            std::fs::write(dir.join(&native), b"A").unwrap();
            std::fs::write(dir.join(&alias), b"replacement sibling B").unwrap();
            let entries = read_dir_map(dir).unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[&native], dir.join(&native));
            assert_eq!(entries[&alias], dir.join(&alias));
        }
        verify_path_mirror(src.path(), dst.path(), true).unwrap();
        // Same display labels and entry count, but not the same native name.
        let other = std::ffi::OsString::from_vec(b"native-\xfe.txt".to_vec());
        std::fs::rename(dst.path().join(&native), dst.path().join(other)).unwrap();
        assert!(verify_path_mirror(src.path(), dst.path(), true)
            .unwrap_err()
            .contains("missing destination child"));
    }
}
