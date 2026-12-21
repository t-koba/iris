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

        #[cfg(not(test))]
        runtime.refresh_mounted_backends();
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
        let job_store = Arc::new(
            persistent_dir
                .and_then(|dir| JobStore::open(&dir.join("jobs.sqlite3")).ok())
                .map_or_else(JobStore::open_in_memory, Ok)
                .unwrap_or_else(|error| panic!("failed to open job store: {}", error)),
        );
        let job_manager = Arc::new(JobManager::new(
            Arc::clone(&job_store),
            Arc::clone(&event_bus),
            ConcurrencyLimits::default(),
        ));
        let catalog_repository = persistent_dir
            .filter(|_| !cfg!(test))
            .and_then(|dir| CatalogRepository::open(&dir.join("catalog.sqlite3")).ok())
            .map_or_else(CatalogRepository::open_in_memory, Ok)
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
            job_manager,
            drive_overwrites: drive_overwrite::DriveOverwrites::default(),
            active_transfers: Mutex::new(HashMap::new()),
            active_transfer_progress: Mutex::new(HashMap::new()),
            catalog,
            map_tile_cache_writes: AtomicU64::new(0),
            session_cache: if persistent_dir.is_some() || temporary_dir.is_some() {
                SessionCache::new().ok()
            } else {
                None
            },
            cache_encryption_policy: Mutex::new(CacheEncryptionPolicy::Auto),
            direct_thumbnail: Mutex::default(),
            thumbnail_tasks: Mutex::new(HashMap::new()),
            thumbnail_cache_writes: AtomicU64::new(0),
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
            (StorageCategory::Index, "index"),
            (StorageCategory::Tile, "map-tiles"),
        ]
        .into_iter()
        .filter_map(|(category, name)| Some((category, self.cache_dir(name)?)))
    }

    pub fn cache_directories(&self) -> Vec<PathBuf> {
        self.cache_storage().map(|(_, path)| path).collect()
    }

    pub fn filter_index_cache_path(&self, root: &Path, show_hidden: bool) -> Option<PathBuf> {
        let root = root.to_string_lossy();
        let hidden_mode = if show_hidden {
            "include-hidden"
        } else {
            "hide-hidden"
        };
        let hash = short_config_hash(&["filter-index-v1", hidden_mode, &root]);
        Some(self.cache_dir("index")?.join(format!("{hash}.idx")))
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

    pub fn refresh_mounted_backends(&self) {
        let Ok(volumes) = list_mounted_volumes() else {
            return;
        };

        self.sync_mounted_backends(&volumes);
    }

    pub fn sync_mounted_backends(&self, volumes: &[MountedVolume]) {
        let active_mounts: HashSet<PathBuf> = volumes
            .iter()
            .filter(|volume| matches!(volume.kind, VolumeKind::Smb | VolumeKind::Nfs))
            .map(|volume| volume.mount_path.clone())
            .collect();

        let stale_mounts: Vec<PathBuf> = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|backend| matches!(backend.kind, VolumeKind::Smb | VolumeKind::Nfs))
            .filter(|backend| !active_mounts.contains(&backend.root_path))
            .map(|backend| backend.root_path.clone())
            .collect();

        for volume in volumes {
            self.register_volume_backend(volume);
        }

        for mount_path in stale_mounts {
            self.unregister_mount(&mount_path);
        }
    }

    pub async fn restore_cloud_backends(&self) -> Vec<CloudSidebarLocation> {
        if self.persistent_dir.is_none() {
            return Vec::new();
        };
        let _accounts = self.cloud_accounts_lock.lock().await;
        let mut configs = self.load_cloud_accounts().unwrap_or_default();
        // The catalog namespace is reserved for views derived from a saved account.
        configs.retain(|config| !cloud_account_backend_id(config).starts_with(SHARED_DRIVE_PREFIX));
        let configured_backend_ids = configs
            .iter()
            .flat_map(|config| {
                let shared = match config {
                    CloudAccountConfig::GoogleDrive(account) => {
                        account.configured_shared_backend_id()
                    }
                    _ => None,
                };
                std::iter::once(cloud_account_backend_id(config).to_owned())
                    .chain(shared.map(|id| id.0))
            })
            .collect::<HashSet<_>>();
        let mut locations = Vec::new();
        for config in configs {
            if let Ok(account_locations) = self.register_cloud_account(config, false).await {
                locations.extend(account_locations);
            }
        }
        let stale_cloud_roots = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|backend| is_cloud_backend_id(&backend.backend_id))
            .filter(|backend| !configured_backend_ids.contains(&backend.backend_id.0))
            .map(|backend| backend.root_path.clone())
            .collect::<Vec<_>>();
        for root_path in stale_cloud_roots {
            self.unregister_mount(&root_path);
        }
        locations
    }

    pub(crate) async fn connect_s3_account(
        self: &Arc<Self>,
        display_name: String,
        bucket: String,
        region: String,
        endpoint_url: Option<String>,
        custom_endpoint_conditional_writes_confirmed: bool,
        prefix: Option<String>,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let backend_id = BackendId(format!(
            "s3:{}",
            short_config_hash(&[
                bucket.as_str(),
                region.as_str(),
                endpoint_url.as_deref().unwrap_or_default(),
                prefix.as_deref().unwrap_or_default(),
            ])
        ));
        let config = CloudAccountConfig::S3 {
            backend_id: backend_id.0,
            display_name,
            bucket,
            region,
            endpoint_url,
            custom_endpoint_conditional_writes_confirmed,
            prefix,
        };
        let locations = self.register_cloud_account(config.clone(), true).await?;
        self.mutate_cloud_accounts(move |runtime| {
            runtime.publish_cloud_accounts(runtime.stage_cloud_account_replacement(config)?)?;
            Ok(locations)
        })
        .await
    }

    pub(crate) async fn connect_webdav_account(
        self: &Arc<Self>,
        display_name: String,
        base_url: String,
        secret: WebDavSecret,
        guidance: Arc<BackendErrorGuidance>,
    ) -> Result<CloudSidebarLocation, String> {
        let base_url = base_url.trim().to_owned();
        let base = WebDavBaseUrl::parse(&base_url).map_err(|error| error.to_string())?;
        // Each saved account gets an opaque identity independent of its credentials,
        // including when multiple accounts use the same collection URL.
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|error| error.to_string())?;
        let backend_id = BackendId(format!("webdav:{:032x}", u128::from_be_bytes(id)));
        let (username, password) = secret.into_parts();
        let credentials =
            WebDavCredentials::basic(&username, &password).map_err(|error| error.to_string())?;
        let adapter = WebDavAdapter::new(backend_id.clone(), base, credentials)
            .map_err(|error| error.to_string())?;
        adapter
            .connect()
            .await
            .map_err(|error| guidance.format_backend(error))?;

        self.mutate_cloud_accounts(move |runtime| {
            let mut configs = runtime.load_cloud_accounts()?;
            configs.push(CloudAccountConfig::WebDav {
                backend_id: backend_id.0.clone(),
                display_name: display_name.clone(),
                base_url,
            });
            let pending = runtime.stage_cloud_accounts(&configs)?;
            let manager = CredentialManager::new();
            manager
                .save_webdav_secret(&backend_id.0, &WebDavSecret::new(username, password))
                .map_err(|error| guidance.format_credential(error))?;
            if let Err(error) = runtime.publish_cloud_accounts(pending) {
                manager
                    .delete_webdav_secret(&backend_id.0)
                    .map_err(|cleanup_error| {
                        format!("{error}: {}", guidance.format_credential(cleanup_error))
                    })?;
                return Err(error);
            }
            Ok(runtime.register_webdav_backend(backend_id, display_name, adapter))
        })
        .await
    }

    pub(crate) fn disconnect_cloud_account(
        &self,
        path: &Path,
        not_saved: String,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        self.remove_cloud_account(path, |config| {
            let manager = CredentialManager::new();
            match config {
                CloudAccountConfig::S3 { .. } => Ok(()), // S3 uses external credentials.
                CloudAccountConfig::GoogleDrive(account) => {
                    return self.delete_google_drive_secret(&account.backend_id)
                }
                CloudAccountConfig::OneDrive(account) => {
                    return self
                        .one_drive_secrets
                        .delete(&account.backend_id)
                        .map_err(|_| "could not delete the OneDrive secret".into());
                }
                CloudAccountConfig::SharePoint(account) => {
                    return self
                        .sharepoint_secrets
                        .delete(&account.backend_id)
                        .map_err(|_| "could not delete the SharePoint secret".into());
                }
                CloudAccountConfig::PCloud {
                    backend_id,
                    account_id,
                    ..
                } => manager.delete_token(backend_id, account_id),
                CloudAccountConfig::WebDav { backend_id, .. } => {
                    manager.delete_webdav_secret(backend_id)
                }
            }
            .map_err(|error| guidance.format_credential(error))
        })?
        .then_some(())
        .ok_or(not_saved)
    }

    fn remove_cloud_account(
        &self,
        path: &Path,
        delete_secret: impl FnOnce(&CloudAccountConfig) -> Result<(), String>,
    ) -> Result<bool, String> {
        let Some(backend_id) =
            cloud_backend_id_for_root(path).filter(|id| !is_shared_drive_backend_id(id))
        else {
            return Ok(false);
        };
        let _accounts = self.lock_cloud_accounts()?;
        let mut configs = self.load_cloud_accounts()?;
        let original = configs.clone();
        let mut removed = None;
        configs.retain(|config| {
            if cloud_account_backend_id(config) == backend_id.0 {
                if removed.is_none() {
                    removed = Some(config.clone());
                }
                false
            } else {
                true
            }
        });
        let Some(removed) = removed else {
            return Ok(false);
        };
        // Stage both states before side effects. If credential deletion fails after the
        // new config is published, restore the saved account so it remains usable.
        let pending = self.stage_cloud_accounts(&configs)?;
        let rollback = self.stage_cloud_accounts(&original)?;
        self.publish_cloud_accounts(pending)?;
        if let Err(error) = delete_secret(&removed) {
            return match self.publish_cloud_accounts(rollback) {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(format!(
                    "{error}; unable to restore saved account configuration: {rollback_error}"
                )),
            };
        }
        self.unregister_cloud_account_roots(path);
        Ok(true)
    }

    fn unregister_cloud_account_roots(&self, path: &Path) {
        self.unregister_mount(path);
        if let Some(shared) = shared_drive_root_for_account(path) {
            self.unregister_mount(&shared);
        }
    }

    /// Starts one pCloud authorization attempt. The returned state binds the
    /// pasted callback to this attempt: the implicit flow has no client secret
    /// or PKCE, so state is the only CSRF binding between them.
    pub fn begin_pcloud_authorization(
        &self,
        client_id: &str,
        redirect_url: &str,
    ) -> Result<PCloudAuthorization, String> {
        if client_id.trim().is_empty() {
            return Err("pCloud client_id is required".to_string());
        }
        if redirect_url.trim().is_empty() {
            return Err("redirect URL is required".to_string());
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| error.to_string())?;
        let state = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(PCloudAuthorization {
            url: format!(
                "https://my.pcloud.com/oauth2/authorize?response_type=token&client_id={}&redirect_uri={}&state={}",
                url_encode_component(client_id.trim()),
                url_encode_component(redirect_url.trim()),
                url_encode_component(&state),
            ),
            state,
        })
    }

    pub(crate) async fn connect_pcloud_account(
        self: &Arc<Self>,
        display_name: String,
        callback_url: String,
        expected_state: &str,
        guidance: Arc<BackendErrorGuidance>,
    ) -> Result<CloudSidebarLocation, String> {
        let token_response = parse_pcloud_callback(&callback_url)?;
        if token_response.state.as_deref() != Some(expected_state) {
            return Err(
                "pCloud callback does not match this authorization; authorize again".to_string(),
            );
        }
        let api_base = PCloudApiClient::canonical_api_base(&token_response.api_base)
            .map_err(str::to_owned)?
            .to_string();
        let backend_id = BackendId(format!("pcloud:{}", token_response.account_id));
        let token = TokenSet {
            access_token: token_response.access_token,
        };
        let validation_token = token.access_token.clone();
        let validation_backend_id = backend_id.clone();
        let validation_api_base = api_base.clone();
        self.commit_validated_pcloud_account(
            backend_id,
            display_name,
            token_response.account_id,
            api_base,
            move |transfer_idle_timeout_secs, max_list_folder_json_bytes| async move {
                let adapter = PCloudAdapter::new_with_base_and_limits(
                    validation_token,
                    validation_backend_id,
                    validation_api_base,
                    StdDuration::from_secs(transfer_idle_timeout_secs),
                    max_list_folder_json_bytes,
                )
                .map_err(str::to_owned)?;
                adapter.connect().await.map_err(|error| error.to_string())?;
                Ok(())
            },
            move |backend_id, account_id| {
                CredentialManager::new()
                    .save_token(backend_id, account_id, &token)
                    .map_err(|error| guidance.format_credential(error))
            },
        )
        .await
    }

    async fn snapshot_pcloud_limits(
        self: &Arc<Self>,
        backend_id: String,
        account_id: String,
    ) -> Result<Option<(u64, usize)>, String> {
        let runtime = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            runtime.pcloud_limits_under_lock(&backend_id, &account_id)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn pcloud_limits_under_lock(
        &self,
        backend_id: &str,
        account_id: &str,
    ) -> Result<Option<(u64, usize)>, String> {
        let _accounts = self.lock_cloud_accounts()?;
        Self::find_pcloud_limits(&self.load_cloud_accounts()?, backend_id, account_id)
    }

    fn find_pcloud_limits(
        configs: &[CloudAccountConfig],
        backend_id: &str,
        account_id: &str,
    ) -> Result<Option<(u64, usize)>, String> {
        let mut matches = configs
            .iter()
            .filter(|config| cloud_account_backend_id(config) == backend_id);
        let Some(config) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("multiple saved cloud accounts share the pCloud account ID".to_string());
        }
        match config {
            CloudAccountConfig::PCloud {
                backend_id: id,
                account_id: saved_account_id,
                transfer_idle_timeout_secs,
                max_list_folder_json_bytes,
                ..
            } if id == backend_id && saved_account_id == account_id => Ok(Some((
                *transfer_idle_timeout_secs,
                *max_list_folder_json_bytes,
            ))),
            _ => Err("saved cloud account does not match the pCloud account ID".to_string()),
        }
    }

    async fn commit_validated_pcloud_account<V, Fut>(
        self: &Arc<Self>,
        backend_id: BackendId,
        display_name: String,
        account_id: String,
        api_base: String,
        validate: V,
        save_token: impl FnOnce(&str, &str) -> Result<(), String> + Send + 'static,
    ) -> Result<CloudSidebarLocation, String>
    where
        V: FnOnce(u64, usize) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let previous_pcloud_limits = self
            .snapshot_pcloud_limits(backend_id.0.clone(), account_id.clone())
            .await?;
        let (transfer_idle_timeout_secs, max_list_folder_json_bytes) = previous_pcloud_limits
            .unwrap_or((
                DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
            ));
        validate(transfer_idle_timeout_secs, max_list_folder_json_bytes).await?;
        let adapter = PCloudAdapter::new_with_stored_credentials_and_limits(
            backend_id.clone(),
            account_id.clone(),
            api_base.clone(),
            StdDuration::from_secs(transfer_idle_timeout_secs),
            max_list_folder_json_bytes,
        )
        .map_err(str::to_owned)?;
        self.mutate_cloud_accounts(move |runtime| {
            let configs = runtime.load_cloud_accounts()?;
            if Self::find_pcloud_limits(&configs, &backend_id.0, &account_id)?
                != previous_pcloud_limits
            {
                return Err(
                    "pCloud account settings changed during sign-in; please try again".to_string(),
                );
            }
            let pending = runtime.stage_cloud_account_replacement(CloudAccountConfig::PCloud {
                backend_id: backend_id.0.clone(),
                display_name: display_name.clone(),
                account_id: account_id.clone(),
                api_base,
                transfer_idle_timeout_secs,
                max_list_folder_json_bytes,
            })?;
            save_token(&backend_id.0, &account_id)?;
            runtime.publish_cloud_accounts(pending)?;
            Ok(runtime.register_pcloud_backend(backend_id, display_name, adapter))
        })
        .await
    }

    pub async fn connect_smb_native(
        &self,
        request: SmbNativeConnectRequest,
    ) -> Result<CloudSidebarLocation, String> {
        let SmbNativeConnectRequest {
            display_name,
            server,
            port,
            share_name,
            username,
            domain,
            password,
            allow_guest,
        } = request;
        let server = server.trim().to_string();
        let share_name = share_name
            .trim()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();
        if server.is_empty() {
            return Err(crate::i18n::tr("connections-server-required"));
        }
        if share_name.is_empty() {
            return Err(crate::i18n::tr("connections-share-required"));
        }

        let port_text = port.to_string();
        let backend_id = BackendId(format!(
            "smb:{}",
            short_config_hash(&[
                server.as_str(),
                port_text.as_str(),
                share_name.as_str(),
                username.as_deref().unwrap_or_default(),
                domain.as_deref().unwrap_or_default(),
            ])
        ));
        let adapter = Arc::new(SmbAdapter::new(
            SmbConnectionConfig {
                server,
                port,
                share_name: share_name.clone(),
                username,
                domain,
                password,
                workstation: None,
                allow_guest,
                actor: Default::default(),
                listing: Default::default(),
            },
            backend_id.clone(),
        ));
        adapter.connect().await.map_err(|error| error.to_string())?;
        let display_name = if display_name.trim().is_empty() {
            share_name
        } else {
            display_name
        };
        Ok(self.register_remote_backend(
            backend_id,
            display_name,
            StableId(String::new()),
            VolumeKind::OtherNetwork,
            adapter,
        ))
    }

    pub fn register_network_mount(
        &self,
        mount_path: &Path,
        protocol: NetworkMountProtocol,
    ) -> Result<BackendId, String> {
        let volume = MountedVolume {
            name: mount_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| mount_path.to_string_lossy().to_string()),
            mount_path: mount_path.to_path_buf(),
            ejectable: true,
            kind: match protocol {
                NetworkMountProtocol::Smb => VolumeKind::Smb,
                NetworkMountProtocol::Nfs => VolumeKind::Nfs,
            },
        };
        self.register_volume_backend(&volume)
            .ok_or_else(|| "failed to register mounted backend".to_string())
    }

    pub fn unregister_mount(&self, mount_path: &Path) {
        self.take_registered_backend(|backend| backend.root_path == mount_path);
    }

    /// Removes the first registered backend matching `matches` with everything remembered
    /// for it: its adapter, its OAuth token and its remote path index.
    ///
    /// The lookup and removal happen in one critical section, so a concurrent removal
    /// cannot make the selected entry stale.
    fn take_registered_backend(
        &self,
        matches: impl FnMut(&RegisteredBackend) -> bool,
    ) -> Option<RegisteredBackend> {
        let backend = {
            let mut backends = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let index = backends.iter().position(matches)?;
            backends.remove(index)
        };
        if let Some(revoker) = &backend.oauth_token_revoker {
            revoker.revoke();
        }
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&backend.backend_id);
        self.known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&backend.backend_id);
        Some(backend)
    }

    async fn register_cloud_account(
        &self,
        config: CloudAccountConfig,
        verify_s3: bool,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        match config {
            CloudAccountConfig::GoogleDrive(account) => self
                .restore_google_drive_account(account)
                .await
                .map_err(|error| error.to_string()),
            CloudAccountConfig::OneDrive(account) => self
                .restore_one_drive_account(account)
                .await
                .map_err(|error| error.to_string()),
            CloudAccountConfig::SharePoint(account) => self
                .restore_sharepoint_account(account)
                .await
                .map_err(|error| error.to_string()),
            CloudAccountConfig::S3 {
                backend_id,
                display_name,
                bucket,
                region,
                endpoint_url,
                custom_endpoint_conditional_writes_confirmed,
                prefix,
            } => {
                let backend_id = BackendId(backend_id);
                let adapter = Arc::new(S3Adapter::new(
                    S3Config {
                        bucket,
                        prefix: prefix.clone(),
                        endpoint_url: endpoint_url.clone(),
                        custom_endpoint_conditional_writes_confirmed,
                        region,
                    },
                    backend_id.clone(),
                ));
                if verify_s3 {
                    adapter.connect().await.map_err(|error| error.to_string())?;
                }
                Ok(vec![self.register_remote_backend(
                    backend_id,
                    display_name,
                    StableId(prefix.unwrap_or_default()),
                    VolumeKind::OtherNetwork,
                    adapter,
                )])
            }
            CloudAccountConfig::WebDav {
                backend_id,
                display_name,
                base_url,
            } => {
                let backend_id = BackendId(backend_id);
                Ok(vec![self.restore_webdav_account(
                    backend_id,
                    display_name,
                    &base_url,
                    |id, base| {
                        let load = webdav_credential_loader(&id, |id| {
                            CredentialManager::new().load_webdav_secret(id)
                        });
                        WebDavAdapter::with_credential_loader(id, base, load)
                    },
                )])
            }
            CloudAccountConfig::PCloud {
                backend_id,
                display_name,
                account_id,
                api_base,
                transfer_idle_timeout_secs,
                max_list_folder_json_bytes,
            } => {
                let backend_id = BackendId(backend_id);
                let adapter = PCloudAdapter::new_with_stored_credentials_and_limits(
                    backend_id.clone(),
                    account_id,
                    api_base,
                    StdDuration::from_secs(transfer_idle_timeout_secs),
                    max_list_folder_json_bytes,
                )
                .map_err(str::to_owned)?;
                Ok(vec![self.register_pcloud_backend(
                    backend_id,
                    display_name,
                    adapter,
                )])
            }
        }
    }

    fn register_pcloud_backend(
        &self,
        backend_id: BackendId,
        display_name: String,
        adapter: PCloudAdapter,
    ) -> CloudSidebarLocation {
        self.register_remote_backend(
            backend_id,
            display_name,
            StableId("folder:0".to_string()),
            VolumeKind::OtherNetwork,
            Arc::new(adapter),
        )
    }

    fn restore_webdav_account(
        &self,
        backend_id: BackendId,
        display_name: String,
        base_url: &str,
        build: impl FnOnce(BackendId, WebDavBaseUrl) -> Result<WebDavAdapter, BackendError>,
    ) -> CloudSidebarLocation {
        // The watcher also sees our own save; don't discard the verified live session.
        let registered = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend_id)
            .is_some();
        let build_adapter = || build(backend_id.clone(), WebDavBaseUrl::parse(base_url).ok()?).ok();
        if let Some(adapter) = (!registered).then(build_adapter).flatten() {
            return self.register_webdav_backend(backend_id, display_name, adapter);
        }
        CloudSidebarLocation {
            name: display_name,
            path: virtual_root_path(&backend_id)
                .to_string_lossy()
                .into_owned(),
        }
    }

    fn register_webdav_backend(
        &self,
        backend_id: BackendId,
        display_name: String,
        adapter: WebDavAdapter,
    ) -> CloudSidebarLocation {
        self.register_remote_backend(
            backend_id,
            display_name,
            StableId(String::new()),
            VolumeKind::OtherNetwork,
            Arc::new(adapter),
        )
    }

    pub(super) fn register_remote_backend(
        &self,
        backend_id: BackendId,
        display_name: String,
        root_stable_id: StableId,
        kind: VolumeKind,
        adapter: Arc<dyn BackendAdapter>,
    ) -> CloudSidebarLocation {
        self.register_remote_backend_entry(
            RegisteredBackend {
                root_path: virtual_root_path(&backend_id),
                backend_id,
                display_name,
                root_stable_id,
                kind,
                oauth_client: None,
                oauth_token_revoker: None,
            },
            adapter,
        )
    }

    fn register_remote_backend_entry(
        &self,
        entry: RegisteredBackend,
        adapter: Arc<dyn BackendAdapter>,
    ) -> CloudSidebarLocation {
        let location = CloudSidebarLocation {
            name: entry.display_name.clone(),
            path: entry.root_path.to_string_lossy().into_owned(),
        };
        let mut backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = backends
            .iter()
            .position(|backend| backend.backend_id == entry.backend_id)
        {
            let existing = &backends[index];
            let same_provider = existing
                .oauth_token_revoker
                .as_ref()
                .zip(entry.oauth_token_revoker.as_ref())
                .is_some_and(|(old, new)| old.same_provider(new));
            if !same_provider {
                if let Some(revoker) = &existing.oauth_token_revoker {
                    revoker.revoke();
                }
            }
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .register(entry.backend_id.clone(), adapter);
            backends[index] = entry;
        } else {
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .register(entry.backend_id.clone(), adapter);
            backends.push(entry);
        }
        location
    }

    async fn mutate_cloud_accounts<T: Send + 'static>(
        self: &Arc<Self>,
        mutate: impl FnOnce(&Self) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let runtime = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _accounts = runtime.lock_cloud_accounts()?;
            mutate(&runtime)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn lock_cloud_accounts(
        &self,
    ) -> Result<(std::fs::File, tokio::sync::MutexGuard<'_, ()>), String> {
        // Always acquire the local lock first. Drop the OS handle first to release it;
        // never unlink the lock file, since another process may already have it open.
        let accounts = self.cloud_accounts_lock.blocking_lock();
        let lock_file = self
            .open_cloud_accounts_lock()
            .map_err(|error| error.to_string())?;
        lock_file.lock().map_err(|error| error.to_string())?;
        Ok((lock_file, accounts))
    }

    fn open_cloud_accounts_lock(&self) -> std::io::Result<std::fs::File> {
        // The config itself is replaced atomically, so lock a persistent sibling file.
        open_cloud_accounts_lock(&self.cloud_accounts_path().ok_or_else(|| {
            std::io::Error::other(
                "Cannot save cloud account changes without a per-user data directory",
            )
        })?)
    }

    fn stage_cloud_account_replacement(
        &self,
        config: CloudAccountConfig,
    ) -> Result<tempfile::NamedTempFile, String> {
        let mut configs = self.load_cloud_accounts()?;
        let backend_id = cloud_account_backend_id(&config);
        configs.retain(|existing| cloud_account_backend_id(existing) != backend_id);
        configs.push(config);
        self.stage_cloud_accounts(&configs)
    }

    fn stage_cloud_accounts(
        &self,
        configs: &[CloudAccountConfig],
    ) -> Result<tempfile::NamedTempFile, String> {
        let parent = self
            .persistent_dir
            .as_deref()
            .ok_or("No per-user data directory")?;
        let mut pending =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
        serde_json::to_writer_pretty(pending.as_file_mut(), configs)
            .map_err(|error| error.to_string())?;
        pending
            .as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        Ok(pending)
    }

    fn publish_cloud_accounts(&self, pending: tempfile::NamedTempFile) -> Result<(), String> {
        pending
            .persist(
                self.cloud_accounts_path()
                    .ok_or("No per-user data directory")?,
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn load_cloud_accounts(&self) -> Result<Vec<CloudAccountConfig>, String> {
        let path = self
            .cloud_accounts_path()
            .ok_or("No per-user data directory")?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }

    pub(super) fn remember_remote_object(&self, object: &ObjectRef, relative_path: &str) {
        self.remember_remote_object_with_context(object, relative_path, false);
    }

    pub(super) fn remember_listed_remote_object(&self, object: &ObjectRef, relative_path: &str) {
        self.remember_remote_object_with_context(object, relative_path, true);
    }

    fn remember_remote_object_with_context(
        &self,
        object: &ObjectRef,
        relative_path: &str,
        authoritative_context: bool,
    ) {
        if let Some(parent) = &object.parent_stable_id {
            let mut known = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let paths = known.entry(object.key.backend_id.clone()).or_default();
            if authoritative_context {
                paths.remember_listed(
                    relative_path,
                    &object.key.stable_id,
                    parent,
                    object.context.as_ref(),
                );
            } else {
                paths.remember(
                    relative_path,
                    &object.key.stable_id,
                    parent,
                    object.context.as_ref(),
                );
            }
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
