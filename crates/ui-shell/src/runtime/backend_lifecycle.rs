use super::*;
use iris_auth::credential_manager::WebDavSecret;
use iris_backends::webdav::{WebDavAdapter, WebDavBaseUrl, WebDavCredentials};
use std::future::Future;

async fn commit_validated_pcloud_token<V, FutV, S>(
    candidate: &TokenSet,
    backend_id: &str,
    account_id: &str,
    validate: V,
    save_token: S,
) -> Result<(), String>
where
    V: FnOnce(&TokenSet) -> FutV,
    FutV: Future<Output = Result<(), String>>,
    S: FnOnce(&str, &str, &TokenSet) -> Result<(), String>,
{
    validate(candidate).await?;
    save_token(backend_id, account_id, candidate)
}

enum CloudAccountRegistration<'a> {
    Restore,
    Verify(&'a BackendErrorGuidance),
}

impl AppRuntime {
    /// The GUI initializes the runtime on the UI thread before launching its startup tasks.
    pub(super) fn initialize() -> Arc<Self> {
        let runtime = Self::initialize_in(&runtime_data_dir());
        runtime.refresh_mounted_backends();
        runtime
    }

    fn initialize_in(data_dir: &Path) -> Arc<Self> {
        let event_bus = Arc::new(EventBus::new(1024));
        let mut registry = BackendRegistry::new();
        let local_backend_id = BackendId("local".to_string());
        let local_adapter = Arc::new(LocalFsAdapter::new(
            default_local_root(),
            local_backend_id.clone(),
        ));
        registry.register(local_backend_id, local_adapter);

        let job_store_path = data_dir.join("jobs.sqlite3");
        if let Some(parent) = job_store_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let job_store = Arc::new(
            JobStore::open(&job_store_path)
                .or_else(|_| JobStore::open_in_memory())
                .unwrap_or_else(|error| panic!("failed to open job store: {}", error)),
        );
        let job_manager = Arc::new(JobManager::new(
            Arc::clone(&job_store),
            Arc::clone(&event_bus),
            ConcurrencyLimits::default(),
        ));
        let catalog_db_path = data_dir.join("catalog.sqlite3");
        if let Some(parent) = catalog_db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let catalog_cache_dir = data_dir.join("thumbnail-cache");
        let _ = std::fs::create_dir_all(&catalog_cache_dir);
        let open_cache_dir = data_dir.join("open-cache");
        let _ = std::fs::create_dir_all(&open_cache_dir);
        let index_cache_dir = data_dir.join("index");
        let _ = std::fs::create_dir_all(&index_cache_dir);
        let tile_cache_dir = data_dir.join("map-tiles");
        let _ = std::fs::create_dir_all(&tile_cache_dir);
        #[cfg(not(test))]
        let catalog_repository = CatalogRepository::open(&catalog_db_path)
            .or_else(|_| CatalogRepository::open_in_memory())
            .unwrap_or_else(|error| panic!("failed to open catalog repository: {}", error));
        #[cfg(test)]
        let catalog_repository = CatalogRepository::open_in_memory()
            .unwrap_or_else(|error| panic!("failed to open catalog repository: {}", error));
        let catalog = Arc::new(Mutex::new(catalog_repository));

        Arc::new(Self {
            event_bus,
            registry: Mutex::new(registry),
            backend_error_guidance: Mutex::new(Arc::new(BackendErrorGuidance::localized())),
            registered_backends: Mutex::new(Vec::new()),
            cloud_accounts_path: data_dir.join("cloud-accounts.json"),
            cloud_accounts_lock: tokio::sync::Mutex::new(()),
            job_store,
            job_manager,
            active_transfers: Mutex::new(HashMap::new()),
            active_transfer_progress: Mutex::new(HashMap::new()),
            catalog,
            catalog_cache_dir,
            open_cache_dir,
            index_cache_dir,
            tile_cache_dir,
            map_tile_cache_writes: AtomicU64::new(0),
            session_cache: Arc::new(
                SessionCache::new()
                    .unwrap_or_else(|error| panic!("failed to create session cache: {}", error)),
            ),
            cache_encryption_policy: Mutex::new(CacheEncryptionPolicy::Auto),
            thumbnail_tasks: Mutex::new(HashMap::new()),
            thumbnail_cache_writes: AtomicU64::new(0),
            known_remote_paths: Mutex::new(HashMap::new()),
            negative_path_cache: Mutex::new(NegativePathCache::default()),
            remote_transport_mappings: Mutex::new(Vec::new()),
        })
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

    pub fn cache_directories(&self) -> Vec<PathBuf> {
        vec![
            self.catalog_cache_dir.clone(),
            self.open_cache_dir.clone(),
            self.index_cache_dir.clone(),
            self.tile_cache_dir.clone(),
        ]
    }

    pub fn filter_index_cache_path(&self, root: &Path, show_hidden: bool) -> PathBuf {
        let root = root.to_string_lossy();
        let hidden_mode = if show_hidden {
            "include-hidden"
        } else {
            "hide-hidden"
        };
        let hash = short_config_hash(&["filter-index-v1", hidden_mode, &root]);
        self.index_cache_dir.join(format!("{hash}.idx"))
    }

    pub fn storage_directories(&self) -> Vec<(StorageCategory, PathBuf)> {
        let mut dirs = vec![
            (StorageCategory::Thumbnail, self.catalog_cache_dir.clone()),
            (StorageCategory::Thumbnail, self.open_cache_dir.clone()),
            (StorageCategory::Index, self.index_cache_dir.clone()),
            (StorageCategory::Tile, self.tile_cache_dir.clone()),
        ];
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
        let _accounts = self.cloud_accounts_lock.lock().await;
        let configs = self.load_cloud_accounts().unwrap_or_default();
        let configured_backend_ids = configs
            .iter()
            .map(cloud_account_backend_id)
            .map(str::to_string)
            .collect::<HashSet<_>>();
        let mut locations = Vec::new();
        for config in configs {
            if let Ok(location) = self
                .register_cloud_account(config, CloudAccountRegistration::Restore)
                .await
            {
                locations.push(location);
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

    #[expect(
        clippy::too_many_arguments,
        reason = "S3 connection settings and launch guidance"
    )]
    pub(crate) async fn connect_s3_account(
        &self,
        display_name: String,
        bucket: String,
        region: String,
        endpoint_url: Option<String>,
        custom_endpoint_conditional_writes_confirmed: bool,
        prefix: Option<String>,
        guidance: &BackendErrorGuidance,
    ) -> Result<CloudSidebarLocation, String> {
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
        let location = self
            .register_cloud_account(config.clone(), CloudAccountRegistration::Verify(guidance))
            .await?;
        let _accounts = self.cloud_accounts_lock.lock().await;
        self.save_or_replace_cloud_account(config)?;
        Ok(location)
    }

    pub(crate) async fn connect_webdav_account(
        &self,
        display_name: String,
        base_url: String,
        secret: WebDavSecret,
        guidance: &BackendErrorGuidance,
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

        let _accounts = self.cloud_accounts_lock.lock().await;
        let mut configs = self.load_cloud_accounts()?;
        configs.push(CloudAccountConfig::WebDav {
            backend_id: backend_id.0.clone(),
            display_name: display_name.clone(),
            base_url,
        });
        let pending = self.stage_cloud_accounts(&configs)?;
        let manager = CredentialManager::new();
        manager
            .save_webdav_secret(&backend_id.0, &WebDavSecret::new(username, password))
            .map_err(|error| guidance.format_credential(error))?;
        if let Err(error) = self.publish_cloud_accounts(pending) {
            manager
                .delete_webdav_secret(&backend_id.0)
                .map_err(|cleanup_error| {
                    format!("{error}: {}", guidance.format_credential(cleanup_error))
                })?;
            return Err(error);
        }
        Ok(self.register_webdav_backend(backend_id, display_name, adapter))
    }

    pub(crate) fn disconnect_cloud_account(
        &self,
        path: &Path,
        not_saved: String,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let _accounts = self.cloud_accounts_lock.blocking_lock();
        self.remove_cloud_account(path, |config| {
            let manager = CredentialManager::new();
            match config {
                CloudAccountConfig::S3 { .. } => Ok(()), // S3 uses external credentials.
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
        let Some(backend_id) = cloud_backend_id_for_root(path) else {
            return Ok(false);
        };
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
        self.unregister_mount(path);
        self.known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|(id, _), _| id != &backend_id.0);
        Ok(true)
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
        &self,
        display_name: String,
        callback_url: String,
        guidance: &BackendErrorGuidance,
    ) -> Result<CloudSidebarLocation, String> {
        let token_response = parse_pcloud_callback(&callback_url)?;
        let api_base = PCloudApiClient::canonical_api_base(&token_response.api_base)
            .map_err(str::to_owned)?
            .to_string();
        let backend_id = BackendId(format!("pcloud:{}", token_response.account_id));
        let token = TokenSet {
            access_token: token_response.access_token.clone(),
        };
        commit_validated_pcloud_token(
            &token,
            &backend_id.0,
            &token_response.account_id,
            |candidate| {
                let adapter = PCloudAdapter::new_with_base_and_transfer_idle_timeout(
                    candidate.access_token.clone(),
                    backend_id.clone(),
                    api_base.clone(),
                    StdDuration::from_secs(DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS),
                )
                .map_err(str::to_owned);
                async move {
                    let adapter = adapter?;
                    adapter.connect().await.map_err(|error| error.to_string())?;
                    Ok(())
                }
            },
            |backend_id, account_id, candidate| {
                CredentialManager::new()
                    .save_token(backend_id, account_id, candidate)
                    .map_err(|error| guidance.format_credential(error))
            },
        )
        .await?;

        let config = CloudAccountConfig::PCloud {
            backend_id: backend_id.0,
            display_name,
            account_id: token_response.account_id,
            api_base,
            transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
        };
        let location = self
            .register_cloud_account(config.clone(), CloudAccountRegistration::Restore)
            .await?;
        let _accounts = self.cloud_accounts_lock.lock().await;
        self.save_or_replace_cloud_account(config)?;
        Ok(location)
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
            let backend_id = registered_backends[index].backend_id.clone();
            registered_backends.remove(index);
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&backend_id);
        }
    }

    async fn register_cloud_account(
        &self,
        config: CloudAccountConfig,
        registration: CloudAccountRegistration<'_>,
    ) -> Result<CloudSidebarLocation, String> {
        match config {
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
                if matches!(registration, CloudAccountRegistration::Verify(_)) {
                    adapter.connect().await.map_err(|error| error.to_string())?;
                }
                Ok(self.register_remote_backend(
                    backend_id,
                    display_name,
                    StableId(prefix.unwrap_or_default()),
                    VolumeKind::OtherNetwork,
                    adapter,
                ))
            }
            CloudAccountConfig::WebDav {
                backend_id,
                display_name,
                base_url,
            } => {
                let backend_id = BackendId(backend_id);
                // Restoring only builds a client. Let the first normal file operation
                // reach the server, and keep the saved entry removable if the keychain is unavailable.
                Ok(
                    self.restore_webdav_account(backend_id, display_name, &base_url, |id| {
                        CredentialManager::new().load_webdav_secret(id)
                    }),
                )
            }
            CloudAccountConfig::PCloud {
                backend_id,
                display_name,
                account_id,
                api_base,
                transfer_idle_timeout_secs,
            } => {
                let transfer_idle_timeout = StdDuration::from_secs(transfer_idle_timeout_secs);
                let backend_id = BackendId(backend_id);
                let adapter = if let CloudAccountRegistration::Verify(guidance) = registration {
                    let token = CredentialManager::new()
                        .load_token(&backend_id.0, &account_id)
                        .map_err(|error| guidance.format_credential(error))?;
                    Arc::new(
                        PCloudAdapter::new_with_base_and_transfer_idle_timeout(
                            token.access_token,
                            backend_id.clone(),
                            api_base,
                            transfer_idle_timeout,
                        )
                        .map_err(str::to_owned)?,
                    )
                } else {
                    Arc::new(
                        PCloudAdapter::new_with_stored_credentials_and_transfer_idle_timeout(
                            backend_id.clone(),
                            account_id,
                            api_base,
                            transfer_idle_timeout,
                        )
                        .map_err(str::to_owned)?,
                    )
                };
                if matches!(registration, CloudAccountRegistration::Verify(_)) {
                    adapter.connect().await.map_err(|error| error.to_string())?;
                }
                Ok(self.register_remote_backend(
                    backend_id,
                    display_name,
                    StableId("folder:0".to_string()),
                    VolumeKind::OtherNetwork,
                    adapter,
                ))
            }
        }
    }

    fn restore_webdav_account(
        &self,
        backend_id: BackendId,
        display_name: String,
        base_url: &str,
        load_secret: impl FnOnce(&str) -> Result<WebDavSecret, CredentialError>,
    ) -> CloudSidebarLocation {
        // The watcher also sees our own save; don't discard the verified live session.
        let registered = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend_id)
            .is_some();
        let build_adapter = || {
            let base = WebDavBaseUrl::parse(base_url).ok()?;
            let (username, password) = load_secret(&backend_id.0).ok()?.into_parts();
            let credentials = WebDavCredentials::basic(&username, &password).ok()?;
            WebDavAdapter::new(backend_id.clone(), base, credentials).ok()
        };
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

    fn register_remote_backend(
        &self,
        backend_id: BackendId,
        display_name: String,
        root_stable_id: StableId,
        kind: VolumeKind,
        adapter: Arc<dyn BackendAdapter>,
    ) -> CloudSidebarLocation {
        let root_path = virtual_root_path(&backend_id);
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .register(backend_id.clone(), adapter);
        let mut backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = backends
            .iter_mut()
            .find(|entry| entry.backend_id == backend_id)
        {
            existing.root_path = root_path.clone();
            existing.kind = kind;
            existing.display_name = display_name.clone();
            existing.root_stable_id = root_stable_id.clone();
        } else {
            backends.push(RegisteredBackend {
                backend_id: backend_id.clone(),
                root_path: root_path.clone(),
                kind,
                display_name: display_name.clone(),
                root_stable_id: root_stable_id.clone(),
            });
        }
        self.remember_remote_path(&backend_id, "", &root_stable_id);
        CloudSidebarLocation {
            name: display_name,
            path: root_path.to_string_lossy().to_string(),
        }
    }

    fn save_or_replace_cloud_account(&self, config: CloudAccountConfig) -> Result<(), String> {
        let mut configs = self.load_cloud_accounts()?;
        let backend_id = cloud_account_backend_id(&config).to_string();
        configs.retain(|existing| cloud_account_backend_id(existing) != backend_id);
        configs.push(config);
        self.publish_cloud_accounts(self.stage_cloud_accounts(&configs)?)
    }

    fn stage_cloud_accounts(
        &self,
        configs: &[CloudAccountConfig],
    ) -> Result<tempfile::NamedTempFile, String> {
        let parent = self
            .cloud_accounts_path
            .parent()
            .expect("cloud accounts file has a directory");
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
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
            .persist(&self.cloud_accounts_path)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn load_cloud_accounts(&self) -> Result<Vec<CloudAccountConfig>, String> {
        let path = &self.cloud_accounts_path;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }

    pub(super) fn remember_remote_path(
        &self,
        backend_id: &BackendId,
        relative_path: &str,
        stable_id: &StableId,
    ) {
        self.known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                (backend_id.0.clone(), relative_path.to_string()),
                stable_id.clone(),
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{initialize, tr};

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
                    &guidance,
                )
                .await
            {
                Ok(_) => panic!("invalid WebDAV form connected"),
                Err(error) => error,
            };
            assert!(error.contains(expected));
            assert!(!error.contains("secret") && !error.contains("invalid:name"));
        }
        assert!(!runtime.cloud_accounts_path.exists());
    }

    #[test]
    fn webdav_restores_saved_identity_and_display_name_without_network() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let saved = serde_json::json!({
            "provider": "webdav",
            "backend_id": "webdav:stable-id",
            "display_name": "Work files",
            "base_url": "https://dav.invalid/team/",
        });
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        runtime.save_or_replace_cloud_account(config).unwrap();
        let bytes = std::fs::read(&runtime.cloud_accounts_path).unwrap();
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
        let location =
            runtime.restore_webdav_account(backend_id.clone(), display_name, &base_url, |id| {
                assert_eq!(id, "webdav:stable-id");
                Ok(WebDavSecret::new("user".into(), "password".into()))
            });
        assert_eq!(location.name, "Work files");
        assert_eq!(Path::new(&location.path), virtual_root_path(&backend_id));
        let resolved = runtime.resolve_backend(Path::new(&location.path));
        assert_eq!(resolved.backend_id, backend_id);
        assert_eq!(resolved.root_stable_id, StableId(String::new()));
    }

    #[test]
    fn disconnect_only_removes_the_exact_saved_cloud_root_after_deleting_its_secret() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let backend_id = BackendId("webdav:one".into());
        let other_id = BackendId("pcloud:two".into());
        for config in [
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
            },
        ] {
            runtime.save_or_replace_cloud_account(config).unwrap();
        }
        let location = runtime.restore_webdav_account(
            backend_id.clone(),
            "One".into(),
            "https://dav.invalid/",
            |_| Ok(WebDavSecret::new("user".into(), "password".into())),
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

    struct CredentialStore {
        tokens: HashMap<(String, String), TokenSet>,
        saves: usize,
    }

    impl CredentialStore {
        fn with_old_token() -> Self {
            Self {
                tokens: HashMap::from([(
                    ("pcloud:1".to_string(), "1".to_string()),
                    TokenSet {
                        access_token: "OLD".to_string(),
                    },
                )]),
                saves: 0,
            }
        }

        fn save(
            &mut self,
            backend_id: &str,
            account_id: &str,
            candidate: &TokenSet,
        ) -> Result<(), String> {
            self.saves += 1;
            self.tokens.insert(
                (backend_id.to_string(), account_id.to_string()),
                candidate.clone(),
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_pcloud_validation_preserves_saved_token() {
        let store = Mutex::new(CredentialStore::with_old_token());
        let candidate = TokenSet {
            access_token: "NEW".to_string(),
        };
        let result = commit_validated_pcloud_token(
            &candidate,
            "pcloud:1",
            "1",
            |_| async { Err("injected connection failure".to_string()) },
            |backend_id, account_id, candidate| {
                store
                    .lock()
                    .unwrap()
                    .save(backend_id, account_id, candidate)
            },
        )
        .await;

        assert_eq!(result, Err("injected connection failure".to_string()));
        let store = store.lock().unwrap();
        assert_eq!(store.saves, 0);
        assert_eq!(store.tokens.len(), 1);
        assert_eq!(
            store.tokens[&("pcloud:1".to_string(), "1".to_string())].access_token,
            "OLD"
        );
    }

    #[tokio::test]
    async fn successful_pcloud_validation_replaces_saved_token() {
        let store = Mutex::new(CredentialStore::with_old_token());
        let candidate = TokenSet {
            access_token: "NEW".to_string(),
        };
        let result = commit_validated_pcloud_token(
            &candidate,
            "pcloud:1",
            "1",
            |_| async { Ok(()) },
            |backend_id, account_id, candidate| {
                store
                    .lock()
                    .unwrap()
                    .save(backend_id, account_id, candidate)
            },
        )
        .await;

        assert_eq!(result, Ok(()));
        let store = store.lock().unwrap();
        assert_eq!(store.saves, 1);
        assert_eq!(store.tokens.len(), 1);
        assert_eq!(
            store.tokens[&("pcloud:1".to_string(), "1".to_string())].access_token,
            "NEW"
        );
    }
}
