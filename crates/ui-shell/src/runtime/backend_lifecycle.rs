pub(super) mod google_drive;
pub(super) mod oauth;
pub(super) mod one_drive;
pub(super) mod sftp;
pub(super) mod sharepoint;

use super::*;
use iris_auth::credential_manager::WebDavSecret;
use iris_backends::webdav::{WebDavAdapter, WebDavBaseUrl, WebDavCredentials};
use iris_core_domain::types::error::AuthErrorDetail;
use std::future::Future;

mod cloud_accounts;

/// A pCloud authorization URL and the state that binds its callback to this attempt.
pub struct PCloudAuthorization {
    pub url: String,
    pub state: String,
}

impl AppRuntime {
    /// The GUI initializes the runtime on the UI thread before launching its startup tasks.
    pub(super) fn initialize() -> Arc<Self> {
        #[cfg(test)]
        let runtime = {
            let data_dir = tempfile::tempdir().unwrap_or_else(|error| {
                panic!("failed to create isolated test runtime directory: {error}")
            });
            let path = data_dir.path().to_owned();
            Self::initialize_storage(Some(&path), Some(data_dir))
        };
        #[cfg(not(test))]
        let runtime = Self::initialize_at(runtime_data_dir().as_deref());

        // Only Unix mount tables identify NFS routes before the first navigation.
        // Windows drive letters are listed by the background sidebar subscription.
        #[cfg(all(not(test), unix))]
        if let Ok(volumes) = iris_platform_integration::mount::list_mounted_volumes() {
            runtime.sync_mounted_backends(&volumes);
        }
        runtime
    }

    #[cfg(test)]
    pub(crate) fn initialize_in(data_dir: &Path) -> Arc<Self> {
        Self::initialize_at(Some(data_dir))
    }

    fn initialize_at(data_dir: Option<&Path>) -> Arc<Self> {
        let temporary_dir = if data_dir.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("iris-cache-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            builder.tempdir().ok()
        } else {
            None
        };
        Self::initialize_storage(data_dir, temporary_dir)
    }

    fn initialize_storage(
        data_dir: Option<&Path>,
        temporary_dir: Option<tempfile::TempDir>,
    ) -> Arc<Self> {
        let credentials = Arc::new(CredentialManager::new());
        Self::initialize_with_oauth_stores(
            data_dir,
            temporary_dir,
            credentials.clone(),
            credentials.clone(),
            credentials,
        )
    }

    fn initialize_with_oauth_stores(
        persistent_dir: Option<&Path>,
        temporary_dir: Option<tempfile::TempDir>,
        drive_secrets: Arc<dyn OAuthSecretStore<GoogleDriveSecret>>,
        one_drive_secrets: Arc<dyn OAuthSecretStore<OneDriveSecret>>,
        sharepoint_secrets: Arc<dyn OAuthSecretStore<SharePointSecret>>,
    ) -> Arc<Self> {
        let event_bus = Arc::new(EventBus::new(1024));
        let mut registry = BackendRegistry::new();
        let local_backend_id = BackendId("local".to_string());
        let local_adapter = Arc::new(LocalFsAdapter::new(
            default_local_root(),
            local_backend_id.clone(),
        ));
        registry.register(local_backend_id, local_adapter);

        if let Some(dir) = persistent_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        let (job_store, job_store_failure) =
            match persistent_dir {
                Some(dir) => match JobStore::open(&dir.join("jobs.sqlite3")) {
                    Ok(store) => (Arc::new(store), None),
                    Err(error) => (
                        Arc::new(JobStore::open_in_memory().unwrap_or_else(|error| {
                            panic!("failed to open in-memory job store: {error}")
                        })),
                        Some(format!("Could not open the job journal: {error}")),
                    ),
                },
                None => (
                    Arc::new(JobStore::open_in_memory().unwrap_or_else(|error| {
                        panic!("failed to open in-memory job store: {error}")
                    })),
                    Some("No persistent job journal is available.".to_string()),
                ),
            };
        let job_manager = Arc::new(JobManager::new(
            Arc::clone(&event_bus),
            ConcurrencyLimits::default(),
        ));
        let thumbnail_cache_dir = persistent_dir
            .map(|dir| dir.join("thumbnail-cache"))
            .or_else(|| {
                temporary_dir
                    .as_ref()
                    .map(|dir| dir.path().join("thumbnail-cache"))
            });
        let catalog_repository = persistent_dir
            .filter(|_| !cfg!(test))
            .and_then(|dir| CatalogRepository::open(&dir.join("catalog.sqlite3")).ok())
            .map_or_else(
                || match thumbnail_cache_dir.as_deref() {
                    Some(dir) => CatalogRepository::open_in_memory_with_thumbnail_cache_dir(dir),
                    None => CatalogRepository::open_in_memory(),
                },
                Ok,
            )
            .unwrap_or_else(|error| panic!("failed to open catalog repository: {error}"));
        let catalog = Arc::new(Mutex::new(catalog_repository));

        let runtime = Arc::new(Self {
            event_bus,
            registry: Mutex::new(registry),
            backend_error_guidance: Mutex::new(Arc::new(BackendErrorGuidance::localized())),
            registered_backends: Mutex::new(Vec::new()),
            sftp_connection_generations: Mutex::new(HashMap::new()),
            persistent_dir: persistent_dir.map(Path::to_owned),
            cloud_accounts_lock: tokio::sync::Mutex::new(()),
            drive_secrets,
            one_drive_secrets,
            sharepoint_secrets,
            job_store,
            job_store_failure: Mutex::new(job_store_failure),
            job_manager,
            drive_overwrites: drive_overwrite::DriveOverwrites::default(),
            active_transfers: Mutex::new(HashMap::new()),
            transfer_jobs: Mutex::new(HashMap::new()),
            catalog,
            map_tile_cache_writes: AtomicU64::new(0),
            session_cache: if persistent_dir.is_some() || temporary_dir.is_some() {
                SessionCache::new().ok()
            } else {
                None
            },
            cache_encryption_policy: Mutex::new(CacheEncryptionPolicy::Auto),
            direct_thumbnail: Mutex::default(),
            thumbnail_cache_writes: AtomicU64::new(0),
            // Test runtimes must explicitly supply an isolated shared cache.
            #[cfg(target_os = "linux")]
            shared_thumbnail_base: if cfg!(test) {
                None
            } else {
                shared_thumbnail_cache::cache_base_dir()
            },
            known_remote_paths: Mutex::new(HashMap::new()),
            negative_path_cache: Mutex::new(NegativePathCache::default()),
            remote_transport_mappings: Mutex::new(Vec::new()),
            temporary_dir: Mutex::new(temporary_dir),
            #[cfg(windows)]
            retained_moves: Mutex::new(HashMap::new()),
        });
        for dir in runtime.cache_directories() {
            let _ = std::fs::create_dir_all(dir);
        }
        runtime
    }

    pub fn set_remote_transport_mappings(
        &self,
        mappings: Vec<crate::remote_transport::RemoteTransportMapping>,
    ) {
        *self
            .remote_transport_mappings
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = mappings;
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<DomainEvent> {
        self.event_bus.subscribe()
    }

    pub fn set_cache_encryption_policy(&self, policy: CacheEncryptionPolicy) {
        *self
            .cache_encryption_policy
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = policy;
    }

    fn cloud_accounts_path(&self) -> Option<PathBuf> {
        self.persistent_dir
            .as_ref()
            .map(|dir| dir.join("cloud-accounts.json"))
    }

    pub(super) fn cache_dir(&self, name: &str) -> Option<PathBuf> {
        if let Some(path) = &self.persistent_dir {
            return Some(path.join(name));
        }
        self.temporary_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|dir| dir.path().join(name))
    }

    fn cache_storage(&self) -> impl Iterator<Item = (StorageCategory, PathBuf)> + '_ {
        [
            (StorageCategory::Thumbnail, "thumbnail-cache"),
            (StorageCategory::Thumbnail, "open-cache"),
            (StorageCategory::Tile, "map-tiles"),
        ]
        .into_iter()
        .filter_map(|(category, name)| Some((category, self.cache_dir(name)?)))
    }

    pub fn cache_directories(&self) -> Vec<PathBuf> {
        self.cache_storage().map(|(_, path)| path).collect()
    }

    pub fn storage_directories(&self) -> Vec<(StorageCategory, PathBuf)> {
        let mut dirs: Vec<_> = self.cache_storage().collect();
        if let Some(log_dir) = crate::observability::log_dir() {
            dirs.push((StorageCategory::Log, log_dir));
        }
        if let Some(config_dir) = crate::config::config_dir_for_storage() {
            dirs.push((StorageCategory::Quarantine, config_dir));
        }
        dirs
    }

    pub fn sync_mounted_backends(&self, volumes: &[MountedVolume]) {
        let active_mounts: HashSet<(PathBuf, VolumeKind)> = volumes
            .iter()
            .filter(|volume| matches!(volume.kind, VolumeKind::Smb | VolumeKind::Nfs))
            .map(|volume| (volume.mount_path.clone(), volume.kind))
            .collect();

        let stale_mounts: Vec<PathBuf> = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|backend| matches!(backend.kind, VolumeKind::Smb | VolumeKind::Nfs))
            .filter(|backend| !active_mounts.contains(&(backend.root_path.clone(), backend.kind)))
            .map(|backend| backend.root_path.clone())
            .collect();

        for mount_path in stale_mounts {
            self.unregister_mount(&mount_path);
        }

        for volume in volumes {
            self.register_volume_backend(volume);
        }
    }
}

fn open_cloud_accounts_lock(config_path: &Path) -> std::io::Result<std::fs::File> {
    let path = config_path.with_extension("lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn webdav_credential_loader(
    id: &BackendId,
    load_secret: impl Fn(&str) -> Result<WebDavSecret, CredentialError> + Send + Sync + 'static,
) -> impl Fn() -> Result<WebDavCredentials, BackendError> + Send + Sync + 'static {
    let credential_id = id.0.clone();
    move || stored_webdav_credentials(load_secret(&credential_id))
}

fn stored_webdav_credentials(
    secret: Result<WebDavSecret, CredentialError>,
) -> Result<WebDavCredentials, BackendError> {
    let repair_required = || BackendError::CredentialRepairRequired {
        message: "invalid saved WebDAV credentials".into(),
    };
    // Backend errors are logged by the normal operation guidance. Do not forward
    // credential-store details, which may contain keys or credential values.
    let (username, password) = secret
        .map_err(|error| match error {
            CredentialError::NotFound { .. } => BackendError::Auth(AuthErrorDetail {
                message: "saved WebDAV credentials not found".into(),
                is_token_expired: false,
            }),
            CredentialError::StoreInitializationFailed => {
                BackendError::CredentialStoreInitializationFailed
            }
            CredentialError::StoreUnavailable { .. } => BackendError::CredentialStoreUnavailable {
                message: "could not access saved WebDAV credentials".into(),
            },
            CredentialError::InvalidSavedCredential { .. } => repair_required(),
            _ => BackendError::Internal(Box::new(std::io::Error::other(
                "could not load saved WebDAV credentials",
            ))),
        })?
        .into_parts();
    WebDavCredentials::basic(&username, &password).map_err(|_| repair_required())
}

#[cfg(test)]
#[path = "../../../backends/src/webdav/loopback.rs"]
mod webdav_loopback;

#[cfg(test)]
mod tests;
