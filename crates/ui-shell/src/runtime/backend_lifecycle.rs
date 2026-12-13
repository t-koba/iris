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
    pub(super) fn initialize_in(data_dir: &Path) -> Arc<Self> {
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
            self.unregister_cloud_root(&root_path);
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
        self.unregister_cloud_root(path);
        if let Some(shared) = shared_drive_root_for_account(path) {
            self.unregister_cloud_root(&shared);
        }
    }

    fn unregister_cloud_root(&self, path: &Path) {
        self.unregister_mount(path);
        if let Some(id) = cloud_backend_id_for_root(path) {
            self.known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&id);
        }
    }

    pub fn begin_pcloud_authorization(
        &self,
        client_id: &str,
        redirect_url: &str,
    ) -> Result<String, String> {
        if client_id.trim().is_empty() {
            return Err("pCloud client_id is required".to_string());
        }
        if redirect_url.trim().is_empty() {
            return Err("redirect URL is required".to_string());
        }
        Ok(format!(
            "https://my.pcloud.com/oauth2/authorize?response_type=token&client_id={}&redirect_uri={}",
            url_encode_component(client_id.trim()),
            url_encode_component(redirect_url.trim())
        ))
    }

    pub(crate) async fn connect_pcloud_account(
        self: &Arc<Self>,
        display_name: String,
        callback_url: String,
        guidance: Arc<BackendErrorGuidance>,
    ) -> Result<CloudSidebarLocation, String> {
        let token_response = parse_pcloud_callback(&callback_url)?;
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
        let mut registered_backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = registered_backends
            .iter()
            .position(|backend| backend.root_path == mount_path)
        {
            let backend = registered_backends.remove(index);
            let backend_id = backend.backend_id;
            if let Some(revoker) = backend.oauth_token_revoker {
                revoker.revoke();
            }
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&backend_id);
        }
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
mod tests {
    use super::*;
    use crate::i18n::{initialize, tr};

    #[tokio::test]
    async fn missing_user_root_keeps_only_private_caches_on_disk() {
        let runtime = AppRuntime::initialize_at(None);
        let root = runtime
            .cache_dir("index")
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        assert!(!runtime.job_store.is_file_backed());
        assert!(runtime
            .cache_directories()
            .iter()
            .all(|dir| dir.starts_with(&root) && dir.is_dir()));
        assert!(runtime.restore_cloud_backends().await.is_empty());
        let result = runtime.mutate_cloud_accounts(|_| Ok(())).await;
        assert!(result.unwrap_err().contains("per-user"));
        assert!(std::fs::read_dir(&root)
            .unwrap()
            .all(|entry| entry.unwrap().path().is_dir()));
        let retained = runtime.clone();
        runtime.shutdown();
        retained.shutdown();
        assert!(!root.exists());
        assert!(retained.cache_directories().is_empty());
    }

    #[tokio::test]
    async fn missing_user_root_and_temp_keeps_local_browsing() {
        let runtime = AppRuntime::initialize_storage(None, None);
        assert!(!runtime.job_store.is_file_backed());
        assert!(runtime.session_cache.is_none());
        assert!(runtime.cache_directories().is_empty());
        assert!(runtime.cloud_accounts_path().is_none());
        assert!(runtime.mutate_cloud_accounts(|_| Ok(())).await.is_err());
        let local = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("photo.jpg"), []).unwrap();
        assert!(runtime
            .filter_index_cache_path(local.path(), false)
            .is_none());
        let resolved = runtime.resolve_backend(local.path());
        let dir = runtime
            .object_ref_for_path(local.path(), &resolved)
            .unwrap();
        let entries = runtime
            .list_directory_children(&dir, &resolved)
            .await
            .unwrap();
        assert_eq!(entries[0].name, "photo.jpg");
        runtime.shutdown();
    }

    #[test]
    fn test_runtime_initializers_use_isolated_temporary_storage() {
        let first = AppRuntime::initialize();
        let second = AppRuntime::initialize();
        assert_ne!(first.persistent_dir, second.persistent_dir);
        for rt in [&first, &second, app_runtime()] {
            let root = rt
                .temporary_dir
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .path()
                .to_owned();
            assert!(rt.cloud_accounts_path().unwrap().starts_with(&root));
            assert!(rt
                .cache_directories()
                .iter()
                .all(|path| path.starts_with(&root)));
        }
    }

    #[tokio::test]
    async fn webdav_rejects_unsafe_input_before_network_or_persistence() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let guidance = runtime.backend_error_guidance();
        for (url, username, expected) in [
            ("http://dav.invalid/", "user", "HTTPS collection URL"),
            (
                "https://userinfo:secret@dav.invalid/",
                "user",
                "HTTPS collection URL",
            ),
            ("https://dav.invalid/", "invalid:name", "Basic credentials"),
        ] {
            let error = match runtime
                .connect_webdav_account(
                    "Work files".into(),
                    url.into(),
                    WebDavSecret::new(username.into(), "secret".into()),
                    Arc::clone(&guidance),
                )
                .await
            {
                Ok(_) => panic!("invalid WebDAV form connected"),
                Err(error) => error,
            };
            assert!(error.contains(expected));
            assert!(!error.contains("secret") && !error.contains("invalid:name"));
        }
        assert!(!runtime.cloud_accounts_path().unwrap().exists());
    }

    #[tokio::test]
    async fn webdav_restores_saved_account_and_retries_credentials_on_access() {
        initialize(Some("en"));
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let saved = serde_json::json!({
            "provider": "webdav",
            "backend_id": "webdav:stable-id",
            "display_name": "Work files",
            "base_url": "https://dav.invalid/team/",
        });
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        seed_accounts(&runtime, &[config]);
        let bytes = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!([saved])
        );
        let mut configs = runtime.load_cloud_accounts().unwrap();
        let CloudAccountConfig::WebDav {
            backend_id,
            display_name,
            base_url,
        } = configs.pop().unwrap()
        else {
            panic!("wrong provider");
        };
        let backend_id = BackendId(backend_id);
        let calls = Arc::new(AtomicU64::new(0));
        let location = runtime.restore_webdav_account(
            backend_id.clone(),
            display_name,
            &base_url,
            |id, base| {
                let calls = Arc::clone(&calls);
                let load = webdav_credential_loader(&id, move |id| {
                    assert_eq!(id, "webdav:stable-id");
                    match calls.fetch_add(1, Ordering::Relaxed) {
                        0 | 1 => Err(CredentialError::StoreUnavailable {
                            message: format!("synthetic store locked: {id}"),
                        }),
                        2 => Err(CredentialError::StoreInitializationFailed),
                        3 => Err(CredentialError::InvalidSavedCredential {
                            message: "synthetic credential contents".into(),
                        }),
                        4 => Ok(WebDavSecret::new(
                            "invalid:username".into(),
                            "synthetic".into(),
                        )),
                        5 => Err(CredentialError::NotFound { key: id.into() }),
                        _ => panic!("unexpected credential load"),
                    }
                });
                WebDavAdapter::with_credential_loader(id, base, load)
            },
        );
        assert_eq!(location.name, "Work files");
        let root = Path::new(&location.path);
        assert_eq!(root, virtual_root_path(&backend_id));
        let resolved = runtime.resolve_backend(root);
        assert_eq!(resolved.backend_id, backend_id);
        assert_eq!(resolved.root_stable_id, StableId(String::new()));
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let dir = runtime.object_ref_for_display_path(root, true).unwrap();
        let error = resolved.adapter.list_names(&dir, None).await.unwrap_err();
        assert!(matches!(
            error,
            BackendError::CredentialStoreUnavailable { .. }
        ));
        assert!(!error.to_string().contains(&backend_id.0));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let guidance = runtime.backend_error_guidance();
        for (i, message) in [
            "backend-error-credential-store",
            "backend-error-credential-store-initialization",
            "backend-error-credential-repair",
            "backend-error-credential-repair",
            "backend-error-auth",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                runtime
                    .read_directory_entries(&location.path, false, None, &guidance)
                    .await
                    .unwrap_err(),
                tr(message),
            );
            assert_eq!(calls.load(Ordering::Relaxed), i as u64 + 2);
            assert_eq!(runtime.resolve_backend(root).backend_id, backend_id);
        }
    }

    #[tokio::test]
    async fn webdav_restored_listing_discovers_conditional_rename() {
        use super::webdav_loopback::*;

        const MOVE_ALLOWED: &str = "Allow: PROPFIND, MOVE, COPY\r\nAccept-Ranges: bytes\r\n";
        for (options_status, allow, move_status) in [
            (200, MOVE_ALLOWED, Some(201)),
            (200, MOVE_ALLOWED, Some(405)),
            (200, "Allow: PROPFIND\r\n", None),
            (503, MOVE_ALLOWED, None),
        ] {
            let server = Loopback::new().await;
            let temp = tempfile::tempdir().unwrap();
            let runtime = AppRuntime::initialize_in(temp.path());
            let loads = Arc::new(AtomicU64::new(0));
            let location = runtime.restore_webdav_account(
                BackendId("webdav:loopback".into()),
                "Test files".into(),
                &format!("{}/team/", server.origin),
                |id, base| {
                    let loads = Arc::clone(&loads);
                    let load = webdav_credential_loader(&id, move |id| {
                        assert_eq!(id, "webdav:loopback");
                        loads.fetch_add(1, Ordering::Relaxed);
                        Ok(WebDavSecret::new("synthetic".into(), "app-pass".into()))
                    });
                    let builder = reqwest::Client::builder()
                        .no_proxy()
                        .tls_certs_only([reqwest::Certificate::from_pem(TEST_CA).unwrap()]);
                    WebDavAdapter::with_credential_loader_for_test(id, base, load, builder)
                },
            );
            let adapter = runtime.resolve_backend(Path::new(&location.path)).adapter;
            assert!(!adapter.capabilities().can_rename);
            assert_eq!(loads.load(Ordering::Relaxed), 0);
            server.assert_idle().await;

            let guidance = runtime.backend_error_guidance();
            let document = xml(&format!(
                "{}{}",
                resource("/team/", COLLECTION),
                resource("/team/old.txt", "<resourcetype/>")
            ));
            let (entries, (mut options, _)) = bounded(
                async {
                    runtime
                        .read_directory_entries(&location.path, false, None, &guidance)
                        .await
                        .unwrap()
                },
                async {
                    let (mut socket, request) = server.accept("PROPFIND /team/").await;
                    assert_eq!(request.header("depth"), Some("1"));
                    request.body(&mut socket).await;
                    response(&mut socket, 207, "", document.as_bytes()).await;
                    server.accept("OPTIONS /team/").await
                },
            )
            .await;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "old.txt");
            let rename =
                || runtime.rename_object(&entries[0].object_ref, "new name.txt", &guidance);
            // The listing is usable while OPTIONS is held, but rename must fail closed.
            assert!(!adapter.capabilities().can_rename);
            let error = tokio::time::timeout(DEADLINE, rename())
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.contains("does not allow rename"));
            server.assert_idle().await;

            response(&mut options, options_status, allow, b"").await;
            if move_status.is_some() {
                wait_for_webdav_rename(adapter.as_ref()).await;
            }
            let caps = adapter.capabilities();
            assert_eq!(caps.can_rename, move_status.is_some());
            assert_eq!(caps.can_server_side_copy, caps.can_rename);
            assert_eq!(caps.can_range_read, caps.can_rename);

            if let Some(status) = move_status {
                bounded(
                    async {
                        let result = rename().await;
                        if status == 201 {
                            result.unwrap();
                            let path = Path::new(&location.path).join("new name.txt");
                            assert!(runtime
                                .remote_directory_target(path.to_str().unwrap())
                                .unwrap_err()
                                .contains("Incomplete remote listing"));
                        } else {
                            assert_eq!(result.unwrap_err(), guidance.unsupported);
                            assert!(!adapter.capabilities().can_rename);
                        }
                    },
                    async {
                        let (mut socket, request) = server.accept("MOVE /team/old.txt").await;
                        let destination = format!("{}/team/new%20name.txt", server.origin);
                        assert_eq!(request.header("destination"), Some(destination.as_str()));
                        assert_eq!(request.header("overwrite"), Some("F"));
                        response(&mut socket, status, "", b"").await;
                    },
                )
                .await;
            } else {
                let error = tokio::time::timeout(DEADLINE, rename())
                    .await
                    .unwrap()
                    .unwrap_err();
                assert!(error.contains("does not allow rename"));
            }
            server.assert_idle().await;
            assert_eq!(loads.load(Ordering::Relaxed), 1);
        }
    }

    async fn wait_for_webdav_rename(adapter: &dyn BackendAdapter) {
        tokio::time::timeout(webdav_loopback::DEADLINE, async {
            while !adapter.capabilities().can_rename {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("OPTIONS did not establish WebDAV rename");
    }

    fn restore_webdav_loopback(runtime: &AppRuntime, base_url: &str) -> CloudSidebarLocation {
        runtime.restore_webdav_account(
            BackendId("webdav:loopback".into()),
            "Test files".into(),
            base_url,
            |id, base| {
                let load = webdav_credential_loader(&id, |_| {
                    Ok(WebDavSecret::new("synthetic".into(), "app-pass".into()))
                });
                let builder = reqwest::Client::builder().no_proxy().tls_certs_only([
                    reqwest::Certificate::from_pem(webdav_loopback::TEST_CA).unwrap(),
                ]);
                WebDavAdapter::with_credential_loader_for_test(id, base, load, builder)
            },
        )
    }

    async fn webdav_transfer_listing(
        runtime: &AppRuntime,
        server: &webdav_loopback::Loopback,
        allow: &str,
    ) -> (CloudSidebarLocation, ObjectRef) {
        use super::webdav_loopback::*;
        let location = restore_webdav_loopback(runtime, &format!("{}/", server.origin));
        let (entries, ()) = bounded(
            runtime.read_directory_entries(
                &location.path,
                false,
                None,
                &runtime.backend_error_guidance(),
            ),
            async {
                let document = xml(&format!(
                    "{}{}{}",
                    resource("/", COLLECTION),
                    resource("/source.txt", "<resourcetype/>"),
                    resource("/taken.txt", "<resourcetype/>"),
                ));
                let (mut socket, request) = server.accept("PROPFIND /").await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
                let (mut socket, _) = server.accept("OPTIONS /").await;
                response(&mut socket, 200, allow, b"").await;
            },
        )
        .await;
        let source = entries
            .unwrap()
            .into_iter()
            .find(|entry| entry.name == "source.txt")
            .unwrap();
        (location, source.object_ref)
    }

    // Model the name before the mutation. A 412 at the mutation simulates a late arrival.
    async fn webdav_preflight_stat(server: &webdav_loopback::Loopback, path: &str, exists: bool) {
        use super::webdav_loopback::*;
        let (mut socket, request) = server.accept(&format!("PROPFIND {path}")).await;
        assert_eq!(request.header("depth"), Some("0"));
        request.body(&mut socket).await;
        if exists {
            let document = xml(&resource(path, "<resourcetype/>"));
            response(&mut socket, 207, "", document.as_bytes()).await;
        } else {
            response(&mut socket, 404, "", b"").await;
        }
    }

    #[tokio::test]
    async fn webdav_transfer_native_skip_and_rename_never_replace_a_destination() {
        use super::webdav_loopback::*;
        use ConflictResolution::{Rename, Skip};

        // Rejected native mutations never alter the source. Move without conditional
        // source removal is refused before trying a COPY fallback.
        for (resolution, requested, target, can_move, is_move, method, unsupported_move) in [
            (Skip, "taken.txt", "", true, true, None, false),
            (
                Skip,
                "new.txt",
                "/new.txt",
                true,
                true,
                Some(("MOVE", 412)),
                false,
            ),
            (
                Rename,
                "taken.txt",
                "/taken%20%281%29.txt",
                true,
                false,
                Some(("COPY", 412)),
                false,
            ),
            (
                Rename,
                "taken.txt",
                "/taken%20%281%29.txt",
                false,
                true,
                None,
                true,
            ),
            (
                Rename,
                "taken.txt",
                "/taken%20%281%29.txt",
                true,
                true,
                Some(("MOVE", 201)),
                false,
            ),
        ] {
            let server = Loopback::new().await;
            let temp = tempfile::tempdir().unwrap();
            let runtime = AppRuntime::initialize_in(temp.path());
            let allow = if can_move {
                "Allow: PROPFIND, COPY, MOVE\r\n"
            } else {
                "Allow: PROPFIND, COPY\r\n"
            };
            let (location, source) = webdav_transfer_listing(&runtime, &server, allow).await;
            let root = Path::new(&location.path);
            let adapter = runtime.resolve_backend(root).adapter;
            tokio::time::timeout(DEADLINE, async {
                loop {
                    let caps = adapter.capabilities();
                    if caps.can_server_side_copy && caps.can_rename == can_move {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let item = PendingFileItem {
                source,
                destination_path: root.join(requested).to_string_lossy().into_owned(),
                installed_path: None,
                undoable: true,
            };
            let id = JobId(9_901_101);
            runtime
                .persist_pending_job(
                    &id,
                    "WebDAV conflict",
                    std::slice::from_ref(&item),
                    is_move,
                    false,
                )
                .unwrap();

            let (result, ()) = bounded(
                Arc::clone(&runtime).apply_pending_item(
                    id.clone(),
                    0,
                    item,
                    is_move,
                    resolution,
                    0,
                ),
                async {
                    if requested == "taken.txt" {
                        webdav_preflight_stat(&server, "/taken.txt", true).await;
                    }
                    if !target.is_empty() {
                        webdav_preflight_stat(&server, target, false).await;
                    }
                    if let Some((method, status)) = method {
                        let (mut socket, request) =
                            server.accept(&format!("{method} /source.txt")).await;
                        let destination = format!("{}{target}", server.origin);
                        assert_eq!(request.header("destination"), Some(destination.as_str()));
                        assert_eq!(request.header("overwrite"), Some("F"));
                        response(&mut socket, status, "", b"").await;
                        if status == 201 {
                            webdav_preflight_stat(&server, target, true).await;
                        }
                    }
                },
            )
            .await;
            let state = match method {
                Some((_, 201)) => {
                    let outcome = result.unwrap();
                    assert!(outcome.applied);
                    assert_eq!(
                        outcome.installed_path,
                        Some(root.join("taken (1).txt").to_string_lossy().into_owned())
                    );
                    TaskState::Completed
                }
                Some(_) => {
                    let error = result.unwrap_err();
                    assert!(error.message().contains("conflict:"), "{error}");
                    TaskState::Failed
                }
                None if unsupported_move => {
                    let error = result.unwrap_err();
                    assert!(
                        error.message().contains("does not support that operation"),
                        "{error}"
                    );
                    TaskState::Failed
                }
                None => {
                    assert!(!result.unwrap().applied);
                    TaskState::Skipped
                }
            };
            assert_eq!(runtime.persisted_task_state(&id, 0), Some(state));
            // No retry with another name, overwrite, or DELETE of the source.
            server.assert_idle().await;
        }
    }

    #[tokio::test]
    async fn webdav_local_moves_fail_closed_and_copies_keep_source_on_late_conflict() {
        use super::webdav_loopback::*;

        for (directory, is_move) in [(false, true), (true, true), (false, false)] {
            let server = Loopback::new().await;
            let temp = tempfile::tempdir().unwrap();
            let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
            let (location, _) =
                webdav_transfer_listing(&runtime, &server, "Allow: PROPFIND, PUT, MKCOL\r\n").await;
            let source = temp.path().join("source");
            let contents = if directory {
                std::fs::create_dir(&source).unwrap();
                source.join("child.txt")
            } else {
                source.clone()
            };
            std::fs::write(&contents, b"source content").unwrap();
            let item = PendingFileItem {
                source: ObjectRef {
                    display_path: source.to_string_lossy().into_owned(),
                    ..runtime.object_ref_for_display_path(&source, false).unwrap()
                },
                destination_path: Path::new(&location.path)
                    .join("new")
                    .to_string_lossy()
                    .into_owned(),
                installed_path: None,
                undoable: true,
            };
            let id = JobId(9_901_102);
            runtime
                .persist_pending_job(
                    &id,
                    "WebDAV transfer conflict",
                    std::slice::from_ref(&item),
                    is_move,
                    false,
                )
                .unwrap();

            let resolution = ConflictResolution::Skip;
            let (result, ()) = bounded(
                Arc::clone(&runtime).apply_pending_item(
                    id.clone(),
                    0,
                    item,
                    is_move,
                    resolution,
                    0,
                ),
                async {
                    webdav_preflight_stat(&server, "/new", false).await;
                    if is_move {
                        server.assert_idle().await;
                    } else {
                        let (mut socket, request) = server.accept("PUT /new").await;
                        assert_eq!(request.header("if-none-match"), Some("*"));
                        assert_eq!(request.body(&mut socket).await, b"source content");
                        response(&mut socket, 412, "", b"").await;
                    }
                },
            )
            .await;
            let error = result.unwrap_err();
            assert!(
                if is_move {
                    error.message().contains("does not support")
                        || error.message().contains("cannot safely remove this source")
                } else {
                    error.message().contains("conflict:")
                },
                "{error}"
            );
            assert_eq!(
                runtime.persisted_task_state(&id, 0),
                Some(TaskState::Failed)
            );
            assert_eq!(std::fs::read(&contents).unwrap(), b"source content");
            server.assert_idle().await;
        }
    }

    #[tokio::test]
    async fn webdav_uncached_upload_preserves_listed_parent_wire_path() {
        use super::webdav_loopback::*;

        let server = Loopback::new().await;
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let location = restore_webdav_loopback(&runtime, &format!("{}/", server.origin));
        let root = Path::new(&location.path);
        let adapter = runtime.resolve_backend(root).adapter;
        let guidance = runtime.backend_error_guidance();
        let mut stored = Vec::new();

        let cases = [
            (
                "",
                "/",
                "team:files",
                "/team:files/",
                "report.txt",
                "/team:files/report.txt",
            ),
            (
                "team:files",
                "/team:files/",
                "drafts %2F ready",
                "/team:files/drafts%20%252F%20ready/",
                "100% report.txt",
                "/team:files/drafts%20%252F%20ready/100%25%20report.txt",
            ),
        ];
        for (dir, dir_wire, parent_name, parent_wire, child_name, target) in cases {
            let dir_path = root.join(dir);
            let dir_display = dir_path.to_str().unwrap();
            let parent_path = dir_path.join(parent_name);
            let document = xml(&format!(
                "{}{}",
                resource(dir_wire, COLLECTION),
                resource(parent_wire, COLLECTION),
            ));
            let (entries, ()) = bounded(
                runtime.read_directory_entries(dir_display, false, None, &guidance),
                async {
                    let (mut socket, request) =
                        server.accept(&format!("PROPFIND {dir_wire}")).await;
                    assert_eq!(request.header("depth"), Some("1"));
                    request.body(&mut socket).await;
                    response(&mut socket, 207, "", document.as_bytes()).await;
                    if dir.is_empty() {
                        let (mut socket, _) = server.accept("OPTIONS /").await;
                        response(&mut socket, 200, "Allow: PROPFIND, PUT\r\n", b"").await;
                    }
                },
            )
            .await;
            let entries = entries.unwrap();
            assert_eq!(entries.len(), 1);
            assert!(entries[0].is_dir);
            assert_eq!(Path::new(&entries[0].object_ref.display_path), parent_path);
            let parent_id = runtime.stable_id_for_path(&parent_path);
            assert_eq!(parent_id.0, parent_wire.trim_start_matches('/'));

            let (listing, ()) = bounded(
                runtime.read_directory_object(&entries[0].object_ref, false, None, &guidance),
                async {
                    let mut contents = resource(parent_wire, COLLECTION);
                    if dir.is_empty() {
                        contents.push_str(&resource(cases[1].3, COLLECTION));
                    }
                    let document = xml(&contents);
                    let (mut socket, request) =
                        server.accept(&format!("PROPFIND {parent_wire}")).await;
                    assert_eq!(request.header("depth"), Some("1"));
                    request.body(&mut socket).await;
                    response(&mut socket, 207, "", document.as_bytes()).await;
                },
            )
            .await;
            assert_eq!(listing.unwrap().len(), usize::from(dir.is_empty()));

            let upload = runtime
                .object_ref_for_display_path(&parent_path.join(child_name), false)
                .unwrap();
            assert_eq!(
                upload.display_path,
                [dir, parent_name, child_name]
                    .join("/")
                    .trim_start_matches('/')
            );
            let (result, ()) = bounded(
                adapter.write_object(
                    &upload,
                    child_name.as_bytes().to_vec(),
                    ConflictResolution::Fail,
                ),
                async {
                    let (mut socket, request) = server.accept(&format!("PUT {target}")).await;
                    assert_eq!(request.header("if-none-match"), Some("*"));
                    let body = request.body(&mut socket).await;
                    stored.push((request.target, body));
                    response(&mut socket, 201, "", b"").await;
                },
            )
            .await;
            result.unwrap();
            assert_eq!(upload.parent_stable_id, Some(parent_id));
        }
        assert_eq!(
            stored,
            cases.map(|(_, _, _, _, name, target)| (target.to_owned(), name.as_bytes().to_vec()))
        );
        server.assert_idle().await;
    }

    #[tokio::test]
    async fn webdav_uncached_upload_and_conditional_rename_use_decoded_names() {
        use super::webdav_loopback::*;

        const MOVE_ALLOWED: &str = "Allow: PROPFIND, MOVE\r\n";
        let server = Loopback::new().await;
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let location = restore_webdav_loopback(&runtime, &format!("{}/team/", server.origin));
        let adapter = runtime.resolve_backend(Path::new(&location.path)).adapter;
        let root = Path::new(&location.path);
        let nested = root.join("nested %");
        let nested_path = nested.join("child dir");
        let guidance = runtime.backend_error_guidance();
        for (path, wire, child) in [
            (root, "/team/", "/team/nested%20%25/"),
            (
                &nested,
                "/team/nested%20%25/",
                "/team/nested%20%25/child%20dir/",
            ),
        ] {
            let (listing, ()) = bounded(
                runtime.read_directory_entries(path.to_str().unwrap(), false, None, &guidance),
                async {
                    let document = xml(&format!(
                        "{}{}",
                        resource(wire, COLLECTION),
                        resource(child, COLLECTION)
                    ));
                    let (mut socket, request) = server.accept(&format!("PROPFIND {wire}")).await;
                    assert_eq!(request.header("depth"), Some("1"));
                    request.body(&mut socket).await;
                    response(&mut socket, 207, "", document.as_bytes()).await;
                    if path == root {
                        let (mut socket, _) = server.accept("OPTIONS /team/").await;
                        response(&mut socket, 200, MOVE_ALLOWED, b"").await;
                    }
                },
            )
            .await;
            assert_eq!(listing.unwrap().len(), 1);
        }
        let document = xml(&format!(
            "{}{}",
            resource("/team/nested%20%25/child%20dir/", COLLECTION),
            resource(
                "/team/nested%20%25/child%20dir/old%20%25%20source.txt",
                "<resourcetype/>"
            )
        ));
        let (entries, ()) = bounded(
            async {
                runtime
                    .read_directory_entries(nested_path.to_str().unwrap(), false, None, &guidance)
                    .await
                    .unwrap()
            },
            async {
                let (mut socket, request) = server
                    .accept("PROPFIND /team/nested%20%25/child%20dir/")
                    .await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
            },
        )
        .await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "old % source.txt");
        assert_eq!(
            entries[0].object_ref.key.stable_id.0,
            "nested%20%25/child%20dir/old%20%25%20source.txt"
        );

        let upload_path = nested_path.join("100% report.txt");
        let upload = runtime
            .object_ref_for_display_path(&upload_path, false)
            .unwrap();
        assert_eq!(
            upload.key.stable_id.0,
            "nested%20%25/child%20dir/100%25%20report.txt"
        );
        assert_eq!(upload.display_path, "nested %/child dir/100% report.txt");
        let upload_target = "/team/nested%20%25/child%20dir/100%25%20report.txt";
        let mut stored = std::collections::HashMap::new();
        let (_, ()) = bounded(
            async {
                adapter
                    .write_object(
                        &upload,
                        b"synthetic upload".to_vec(),
                        ConflictResolution::Fail,
                    )
                    .await
                    .unwrap()
            },
            async {
                let (mut socket, request) = server.accept(&format!("PUT {upload_target}")).await;
                assert_eq!(request.target, upload_target);
                assert_eq!(request.header("if-none-match"), Some("*"));
                let payload = request.body(&mut socket).await;
                stored.insert(request.target, payload);
                response(&mut socket, 201, "", b"").await;
            },
        )
        .await;
        assert_eq!(
            stored.get(upload_target).map(Vec::as_slice),
            Some(&b"synthetic upload"[..])
        );
        wait_for_webdav_rename(adapter.as_ref()).await;
        let source_target = "/team/nested%20%25/child%20dir/old%20%25%20source.txt";
        let destination_target = "/team/nested%20%25/child%20dir/new%20%25%20destination.txt";
        let source_contents = b"synthetic rename source";
        stored.insert(source_target.to_owned(), source_contents.to_vec());
        let rename =
            runtime.rename_object(&entries[0].object_ref, "new % destination.txt", &guidance);
        bounded(
            async {
                rename.await.unwrap();
            },
            async {
                let (mut socket, request) = server.accept(&format!("MOVE {source_target}")).await;
                assert_eq!(request.target, source_target);
                let destination = format!("{}{}", server.origin, destination_target);
                assert_eq!(request.header("destination"), Some(destination.as_str()));
                assert_eq!(request.header("overwrite"), Some("F"));
                let stored_source = stored.remove(&request.target).expect("source exists");
                assert!(stored
                    .insert(destination_target.to_owned(), stored_source)
                    .is_none());
                response(&mut socket, 201, "", b"").await;
            },
        )
        .await;
        let renamed_path = nested_path.join("new % destination.txt");
        assert!(runtime
            .remote_directory_target(renamed_path.to_str().unwrap())
            .unwrap_err()
            .contains("Incomplete remote listing"));
        assert!(!stored.contains_key(source_target));
        assert_eq!(
            stored.get(destination_target).map(Vec::as_slice),
            Some(source_contents.as_slice())
        );
        server.assert_idle().await;
    }

    #[test]
    fn disconnect_only_removes_the_exact_saved_cloud_root_after_deleting_its_secret() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let backend_id = BackendId("webdav:one".into());
        let other_id = BackendId("pcloud:two".into());
        seed_accounts(
            &runtime,
            &[
                CloudAccountConfig::WebDav {
                    backend_id: backend_id.0.clone(),
                    display_name: "One".into(),
                    base_url: "https://dav.invalid/".into(),
                },
                CloudAccountConfig::PCloud {
                    backend_id: other_id.0.clone(),
                    display_name: "Two".into(),
                    account_id: "two".into(),
                    api_base: "https://api.pcloud.com".into(),
                    transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                    max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
                },
            ],
        );
        let location = runtime.restore_webdav_account(
            backend_id.clone(),
            "One".into(),
            "https://dav.invalid/",
            |id, base| {
                WebDavAdapter::with_credential_loader(id, base, || {
                    panic!("disconnect should not load WebDAV credentials")
                })
            },
        );
        let root = Path::new(&location.path);
        for invalid in [
            temp.path().join("webdav:one"),
            root.join("child"),
            virtual_root_path(&BackendId("webdav:unknown".into())),
            virtual_root_path(&BackendId("smb:one".into())),
        ] {
            assert!(!runtime
                .remove_cloud_account(&invalid, |_| panic!("not a saved cloud root"))
                .unwrap());
        }
        assert!(runtime
            .remove_cloud_account(root, |_| Err("keychain unavailable".into()))
            .is_err());
        assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 2);
        assert_eq!(runtime.resolve_backend(root).backend_id, backend_id);
        assert!(runtime.remove_cloud_account(root, |config| {
            assert!(matches!(config, CloudAccountConfig::WebDav { backend_id, .. } if backend_id == "webdav:one"));
            Ok(())
        }).unwrap());
        assert_ne!(runtime.resolve_backend(root).backend_id, backend_id);
        let configs = runtime.load_cloud_accounts().unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(cloud_account_backend_id(&configs[0]), other_id.0);
    }

    fn missing_backend_root(runtime: &AppRuntime, test_dir: &Path) -> ObjectRef {
        // Exercise virtual backend dispatch with a missing local root: no network or keychain.
        let backend_id = BackendId("guidance-test".into());
        let path = runtime
            .register_remote_backend(
                backend_id.clone(),
                "Guidance test".into(),
                StableId("root".into()),
                VolumeKind::OtherNetwork,
                Arc::new(LocalFsAdapter::new(test_dir.join("missing"), backend_id)),
            )
            .path;
        let mut object = runtime
            .object_ref_for_display_path(Path::new(&path), true)
            .unwrap();
        object.display_path = path;
        object
    }

    #[test]
    fn async_backend_errors_follow_ui_locale_at_startup_and_after_change() {
        initialize(Some("ja"));
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime = AppRuntime::initialize_in(temp.path());
        let object = missing_backend_root(&runtime, temp.path());
        let path = object.display_path.clone();

        for (changed_locale, worker_locale) in [(None, "en"), (Some("en"), "ja")] {
            if changed_locale.is_some() {
                runtime.set_ui_locale(changed_locale);
            }
            let guidance = runtime.backend_error_guidance();
            let expected = tr("backend-error-internal");
            let (runtime, path, object) = (runtime.clone(), path.clone(), object.clone());
            std::thread::spawn(move || {
                initialize(Some(worker_locale));
                assert_ne!(tr("backend-error-internal"), expected);
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        assert_eq!(
                            runtime
                                .read_directory_entries(&path, true, None, &guidance)
                                .await
                                .unwrap_err(),
                            expected,
                        );
                        assert_eq!(
                            runtime.stat_object(&object, &guidance).await.unwrap_err(),
                            expected
                        );
                        let results = runtime.stat_objects(vec![object], &guidance).await;
                        assert_eq!(results.len(), 1);
                        assert_eq!(results[0].1.as_ref().unwrap_err(), &expected);
                        assert_eq!(
                            runtime
                                .create_folder(&path, "child", &guidance)
                                .await
                                .unwrap_err(),
                            expected
                        );
                    });
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn backend_error_keeps_launch_locale_while_stat_is_in_flight() {
        initialize(Some("ja"));
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let object = missing_backend_root(&runtime, temp.path());
        let expected = tr("backend-error-internal");
        let guidance = runtime.backend_error_guidance();

        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                // Hold the only blocking worker so the injected backend's filesystem stat
                // cannot finish before the locale changes. No sleeps or external services.
                let (release, blocked) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || blocked.recv());
                let mut pending = std::pin::pin!(runtime.stat_object(&object, &guidance));
                assert!(iced::futures::poll!(&mut pending).is_pending());

                runtime.set_ui_locale(Some("en"));
                let current = tr("backend-error-internal");
                assert_ne!(current, expected);
                release.send(()).unwrap();
                blocker.await.unwrap().unwrap();

                assert_eq!(pending.await.unwrap_err(), expected);
                let new_guidance = runtime.backend_error_guidance();
                assert_eq!(
                    runtime
                        .stat_object(&object, &new_guidance)
                        .await
                        .unwrap_err(),
                    current,
                );
            });
    }

    fn seed_accounts(runtime: &AppRuntime, configs: &[CloudAccountConfig]) {
        std::fs::write(
            runtime.cloud_accounts_path().unwrap(),
            serde_json::to_vec(configs).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn independent_runtimes_serialize_cloud_account_removals() {
        use std::fs::TryLockError;
        use std::sync::mpsc;

        let temp = tempfile::tempdir().unwrap();
        let first = AppRuntime::initialize_in(temp.path());
        let second = AppRuntime::initialize_in(temp.path());
        let first_id = BackendId("webdav:one".into());
        let second_id = BackendId("pcloud:two".into());
        let limit = StdDuration::from_secs(5);
        for rollback in [false, true] {
            seed_accounts(
                &first,
                &[
                    CloudAccountConfig::WebDav {
                        backend_id: first_id.0.clone(),
                        display_name: "One".into(),
                        base_url: "https://dav.invalid/".into(),
                    },
                    CloudAccountConfig::PCloud {
                        backend_id: second_id.0.clone(),
                        display_name: "Two".into(),
                        account_id: "two".into(),
                        api_base: "https://api.pcloud.com".into(),
                        transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                        max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
                    },
                ],
            );
            let (deleting, first_is_deleting) = mpsc::channel();
            let (contended, second_has_contended) = mpsc::channel();
            let (first_done, first_result) = mpsc::channel();
            let (second_done, second_result) = mpsc::channel();
            let runtime = Arc::clone(&first);
            let root = virtual_root_path(&first_id);
            let first_worker = std::thread::spawn(move || {
                first_done
                    .send(runtime.remove_cloud_account(&root, |_| {
                        deleting.send(()).unwrap();
                        second_has_contended.recv_timeout(limit).unwrap();
                        if rollback {
                            Err("injected deletion failure".into())
                        } else {
                            Ok(())
                        }
                    }))
                    .unwrap();
            });
            let runtime = Arc::clone(&second);
            let root = virtual_root_path(&second_id);
            let second_worker = std::thread::spawn(move || {
                first_is_deleting.recv_timeout(limit).unwrap();
                // This handle was opened independently, after the config was replaced.
                // Contention is established by the OS rather than inferred from a sleep.
                let probe = runtime.open_cloud_accounts_lock().unwrap();
                assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
                contended.send(()).unwrap();
                second_done
                    .send(runtime.remove_cloud_account(&root, |config| {
                        assert_eq!(cloud_account_backend_id(config), "pcloud:two");
                        assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
                        Ok(())
                    }))
                    .unwrap();
            });
            let expected = if rollback {
                Err("injected deletion failure".into())
            } else {
                Ok(true)
            };
            assert_eq!(first_result.recv_timeout(limit).unwrap(), expected);
            assert_eq!(second_result.recv_timeout(limit).unwrap(), Ok(true));
            first_worker.join().unwrap();
            second_worker.join().unwrap();
            let remaining = first.load_cloud_accounts().unwrap();
            assert_eq!(remaining.len(), usize::from(rollback));
            assert!(remaining
                .iter()
                .all(|account| cloud_account_backend_id(account) == first_id.0));
            assert!(first
                .cloud_accounts_path()
                .unwrap()
                .with_extension("lock")
                .is_file());
        }
    }

    fn pcloud_effective_limits(
        runtime: &AppRuntime,
        backend_id: &BackendId,
    ) -> (StdDuration, usize) {
        // BackendAdapter is `Any`, so the registered adapter can be observed through
        // a downcast without changing the generic trait or runtime behavior. The
        // limits are non-secret configuration already held in memory, so reading
        // them performs no credential-store or network I/O.
        let adapter = runtime
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(backend_id)
            .expect("replacement pCloud adapter is registered");
        let pcloud = (adapter.as_ref() as &dyn std::any::Any)
            .downcast_ref::<PCloudAdapter>()
            .expect("registered adapter keeps its concrete pCloud type");
        (
            pcloud.transfer_idle_timeout(),
            pcloud.max_list_folder_json_bytes(),
        )
    }

    #[tokio::test]
    async fn pcloud_commits_only_after_validation_and_leaves_config_on_token_save_failure() {
        use std::fs::TryLockError;

        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let other = AppRuntime::initialize_in(temp.path());
        let backend_id = BackendId("pcloud:one".into());
        let api_base = "https://api.pcloud.com";
        seed_accounts(
            &runtime,
            &[CloudAccountConfig::PCloud {
                backend_id: backend_id.0.clone(),
                display_name: "Original".into(),
                account_id: "one".into(),
                api_base: api_base.into(),
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8 * 1024 * 1024,
            }],
        );
        let original = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
        let saved = Arc::new(Mutex::new("OLD"));
        for (validation, write, expected) in [
            (
                Err("injected validation failure"),
                Ok(()),
                "injected validation failure",
            ),
            (
                Ok(()),
                Err("injected token save failure"),
                "injected token save failure",
            ),
            (Ok(()), Ok(()), ""),
        ] {
            let other = Arc::clone(&other);
            let saved = Arc::clone(&saved);
            let validation_probe = other.open_cloud_accounts_lock().unwrap();
            let result = runtime
                .commit_validated_pcloud_account(
                    backend_id.clone(),
                    "Updated".into(),
                    "one".into(),
                    api_base.into(),
                    move |transfer_idle_timeout_secs, max_list_folder_json_bytes| async move {
                        validation_probe.try_lock().unwrap();
                        assert_eq!(transfer_idle_timeout_secs, 7);
                        assert_eq!(max_list_folder_json_bytes, 8 * 1024 * 1024);
                        let validation_adapter = PCloudAdapter::new_with_base_and_limits(
                            "validation-token".to_string(),
                            BackendId("pcloud:one".into()),
                            api_base.to_string(),
                            StdDuration::from_secs(transfer_idle_timeout_secs),
                            max_list_folder_json_bytes,
                        )
                        .unwrap();
                        // The live validation adapter carries the same effective
                        // limits without touching the network or keychain.
                        assert_eq!(
                            validation_adapter.transfer_idle_timeout(),
                            StdDuration::from_secs(transfer_idle_timeout_secs)
                        );
                        assert_eq!(
                            validation_adapter.max_list_folder_json_bytes(),
                            max_list_folder_json_bytes
                        );
                        drop(validation_adapter);
                        validation.map_err(str::to_owned)
                    },
                    {
                        let saved = Arc::clone(&saved);
                        move |backend_id, account_id| {
                            assert!(validation.is_ok());
                            assert_eq!((backend_id, account_id), ("pcloud:one", "one"));
                            assert!(matches!(
                                other.open_cloud_accounts_lock().unwrap().try_lock(),
                                Err(TryLockError::WouldBlock)
                            ));
                            write.map_err(str::to_owned)?;
                            *saved.lock().unwrap() = "NEW";
                            Ok(())
                        }
                    },
                )
                .await;
            let bytes = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
            if expected.is_empty() {
                assert_eq!(result.unwrap().name, "Updated");
                assert_eq!(*saved.lock().unwrap(), "NEW");
                let configs = runtime.load_cloud_accounts().unwrap();
                assert!(matches!(
                    configs.as_slice(),
                    [CloudAccountConfig::PCloud {
                        display_name,
                        transfer_idle_timeout_secs: 7,
                        max_list_folder_json_bytes: 8_388_608,
                        ..
                    }] if display_name == "Updated"
                ));
                // The replacement adapter itself carries the effective non-default
                // limits; the validation callback and persisted config alone would
                // not prove they reached the registered backend. Synthetic
                // configuration only: no network, token, or keychain I/O.
                assert_eq!(
                    pcloud_effective_limits(&runtime, &backend_id),
                    (StdDuration::from_secs(7), 8 * 1024 * 1024)
                );
            } else {
                assert_eq!(result.err().as_deref(), Some(expected));
                assert_eq!(*saved.lock().unwrap(), "OLD");
                assert_eq!(bytes, original);
            }
        }
        // Saved-account restoration must preserve the same effective non-default
        // limits on the re-registered adapter. Restoring performs no network or
        // credential-store I/O; it only rebuilds the stored-credential adapter
        // from the persisted synthetic config.
        let restored = runtime.restore_cloud_backends().await;
        assert!(
            restored.iter().any(|location| location.name == "Updated"),
            "restored sidebar keeps the reauthorized label"
        );
        assert_eq!(
            pcloud_effective_limits(&runtime, &backend_id),
            (StdDuration::from_secs(7), 8 * 1024 * 1024)
        );
        // A restart (fresh runtime over the same saved accounts file) must also
        // yield the same effective limits on its own replacement adapter.
        let restarted = AppRuntime::initialize_in(temp.path());
        let restarted_locations = restarted.restore_cloud_backends().await;
        assert!(
            restarted_locations
                .iter()
                .any(|location| location.name == "Updated"),
            "restarted sidebar keeps the reauthorized label"
        );
        assert_eq!(
            pcloud_effective_limits(&restarted, &backend_id),
            (StdDuration::from_secs(7), 8 * 1024 * 1024)
        );
    }

    #[tokio::test]
    async fn pcloud_reauth_rejects_settings_changed_during_validation() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let backend_id = BackendId("pcloud:one".into());
        let api_base = "https://api.pcloud.com";
        seed_accounts(
            &runtime,
            &[CloudAccountConfig::PCloud {
                backend_id: backend_id.0.clone(),
                display_name: "Original".into(),
                account_id: "one".into(),
                api_base: api_base.into(),
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8 * 1024 * 1024,
            }],
        );
        let saved = Arc::new(Mutex::new(false));
        let conflicting = Arc::clone(&runtime);
        let saved_for_commit = Arc::clone(&saved);
        let result = tokio::time::timeout(
            StdDuration::from_secs(10),
            runtime.commit_validated_pcloud_account(
                backend_id.clone(),
                "Updated".into(),
                "one".into(),
                api_base.into(),
                move |_, _| async move {
                    // A concurrent settings change lands while validation runs, through
                    // the same serialized config mutation path as production updates.
                    conflicting
                        .mutate_cloud_accounts(move |runtime| {
                            let pending = runtime.stage_cloud_account_replacement(
                                CloudAccountConfig::PCloud {
                                    backend_id: "pcloud:one".into(),
                                    display_name: "Concurrent".into(),
                                    account_id: "one".into(),
                                    api_base: api_base.into(),
                                    transfer_idle_timeout_secs: 9,
                                    max_list_folder_json_bytes: 9 * 1024 * 1024,
                                },
                            )?;
                            runtime.publish_cloud_accounts(pending)
                        })
                        .await?;
                    Ok(())
                },
                move |_, _| {
                    *saved_for_commit.lock().unwrap() = true;
                    Ok(())
                },
            ),
        )
        .await
        .expect("reauth commit stays bounded");
        assert_eq!(
            result.err().as_deref(),
            Some("pCloud account settings changed during sign-in; please try again")
        );
        assert!(!*saved.lock().unwrap());
        let configs = runtime.load_cloud_accounts().unwrap();
        assert!(matches!(
            configs.as_slice(),
            [CloudAccountConfig::PCloud {
                display_name,
                transfer_idle_timeout_secs: 9,
                max_list_folder_json_bytes: 9_437_184,
                ..
            }] if display_name == "Concurrent"
        ));
    }
}
