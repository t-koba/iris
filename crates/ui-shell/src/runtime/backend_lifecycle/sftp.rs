use super::*;
use crate::config::{load_sftp_credential, SavedSftpLocation};
use crate::remote_transport::{SftpAdapter, SftpConnectionOptions, SshAuthKind};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::object::BackendId;

impl AppRuntime {
    /// Connects a saved SFTP location on demand and registers its canonical remote root.
    #[tracing::instrument(name = "runtime.connect_sftp_location", skip_all)]
    pub async fn connect_sftp_location(
        &self,
        location: SavedSftpLocation,
    ) -> Result<CloudSidebarLocation, String> {
        location
            .validate()
            .map_err(|error| format!("invalid saved SFTP location: {error}"))?;
        self.unregister_sftp_location(&location);
        let generation = self.begin_sftp_connection(&location.id);
        let result = async {
            let password = load_sftp_credential(&location)
                .await
                .map_err(|error| error.to_string())?;
            let options = connection_options(&location, password)?;
            let backend_id = sftp_backend_id(&location);
            let adapter = Arc::new(
                SftpAdapter::new(backend_id, options, location.base_path.clone())
                    .map_err(|error| error.to_string())?,
            );
            adapter.connect().await.map_err(|error| error.to_string())?;
            let root_stable_id = adapter
                .root_ref()
                .map_err(|error| error.to_string())?
                .key
                .stable_id;
            Ok((root_stable_id, adapter))
        }
        .await;
        match result {
            Ok((root_stable_id, adapter)) => {
                self.finish_sftp_connection(&location, generation, root_stable_id, adapter)
            }
            Err(error) => {
                self.clear_sftp_connection(&location.id, generation);
                Err(error)
            }
        }
    }

    /// Unregisters an active session for a saved location without touching its saved config.
    pub fn unregister_sftp_location(&self, location: &SavedSftpLocation) -> bool {
        if location.validate().is_err() {
            return false;
        }
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let invalidated_connection = generations.remove(&location.id).is_some();
        let backend_id = sftp_backend_id(location);
        let mut backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let removed_session = if let Some(index) = backends
            .iter()
            .position(|backend| backend.backend_id == backend_id)
        {
            backends.remove(index);
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&backend_id);
            true
        } else {
            false
        };
        drop(backends);
        drop(generations);
        removed_session || invalidated_connection
    }

    fn begin_sftp_connection(&self, id: &str) -> u64 {
        let generation = self
            .next_sftp_connection_generation
            .fetch_add(1, Ordering::Relaxed);
        self.sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_owned(), generation);
        generation
    }

    fn finish_sftp_connection(
        &self,
        location: &SavedSftpLocation,
        generation: u64,
        root_stable_id: StableId,
        adapter: Arc<dyn BackendAdapter>,
    ) -> Result<CloudSidebarLocation, String> {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.get(&location.id) != Some(&generation) {
            return Err("saved SFTP location connection was superseded".into());
        }
        let result = self.register_sftp_backend(location, root_stable_id, adapter);
        generations.remove(&location.id);
        Ok(result)
    }

    fn clear_sftp_connection(&self, id: &str, generation: u64) {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.get(id) == Some(&generation) {
            generations.remove(id);
        }
    }

    fn register_sftp_backend(
        &self,
        location: &SavedSftpLocation,
        root_stable_id: StableId,
        adapter: Arc<dyn BackendAdapter>,
    ) -> CloudSidebarLocation {
        self.register_remote_backend(
            sftp_backend_id(location),
            sftp_display_name(location),
            root_stable_id,
            VolumeKind::OtherNetwork,
            adapter,
        )
    }
}

fn connection_options(
    location: &SavedSftpLocation,
    password: Option<String>,
) -> Result<SftpConnectionOptions, String> {
    location
        .validate()
        .map_err(|error| format!("invalid saved SFTP location: {error}"))?;
    if location.auth == SshAuthKind::Password && password.as_deref().is_none_or(str::is_empty) {
        return Err("saved SFTP password is unavailable".into());
    }
    Ok(SftpConnectionOptions {
        host: location.host.clone(),
        port: location.port,
        username: location.username.clone(),
        auth: location.auth,
        identity_file: location.identity_file.clone(),
        password: password.unwrap_or_default(),
    })
}

fn sftp_backend_id(location: &SavedSftpLocation) -> BackendId {
    BackendId(format!("sftp:{}", location.id))
}

fn sftp_display_name(location: &SavedSftpLocation) -> String {
    format!("{}:{}{}", location.host, location.port, location.base_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_backends::localfs::adapter::LocalFsAdapter;

    fn saved_location(auth: SshAuthKind, credential_ref: Option<&str>) -> SavedSftpLocation {
        SavedSftpLocation {
            id: "saved-1".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            username: "synthetic-user".into(),
            base_path: "/root".into(),
            auth,
            identity_file: if auth == SshAuthKind::IdentityFile {
                std::env::temp_dir()
                    .join("synthetic-sftp-key")
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            },
            credential_ref: credential_ref.map(str::to_owned),
        }
    }

    #[test]
    fn connection_options_use_credentials_and_redact_them() {
        let password = "synthetic-only-secret";
        let location = saved_location(SshAuthKind::Password, Some("credential-1"));
        let options = connection_options(&location, Some(password.into())).unwrap();
        assert_eq!(options.password, password);
        assert!(!format!("{options:?}").contains(password));
        assert!(connection_options(&location, None).is_err());

        let location = saved_location(SshAuthKind::IdentityFile, Some("credential-2"));
        assert_eq!(
            connection_options(&location, Some(password.into()))
                .unwrap()
                .password,
            password
        );
    }

    #[test]
    fn stale_sftp_connections_cannot_register_after_supersession_or_removal() {
        let data = tempfile::tempdir().unwrap();
        let first_root = data.path().join("first");
        let second_root = data.path().join("second");
        let third_root = data.path().join("third");
        std::fs::create_dir(&first_root).unwrap();
        std::fs::create_dir(&second_root).unwrap();
        std::fs::create_dir(&third_root).unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        let first_generation = runtime.begin_sftp_connection(&location.id);
        let second_generation = runtime.begin_sftp_connection(&location.id);

        assert!(runtime
            .finish_sftp_connection(
                &location,
                first_generation,
                StableId("/stale".into()),
                Arc::new(LocalFsAdapter::new(first_root, backend_id.clone())),
            )
            .is_err());
        runtime
            .finish_sftp_connection(
                &location,
                second_generation,
                StableId("/current".into()),
                Arc::new(LocalFsAdapter::new(second_root, backend_id.clone())),
            )
            .unwrap();
        let third_generation = runtime.begin_sftp_connection(&location.id);

        assert!(runtime.unregister_sftp_location(&location));
        assert!(runtime
            .finish_sftp_connection(
                &location,
                third_generation,
                StableId("/removed".into()),
                Arc::new(LocalFsAdapter::new(third_root, backend_id.clone())),
            )
            .is_err());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
    }

    #[test]
    fn sftp_registration_replaces_and_unregisters_the_stable_backend() {
        let data = tempfile::tempdir().unwrap();
        let first_root = data.path().join("first");
        let second_root = data.path().join("second");
        std::fs::create_dir(&first_root).unwrap();
        std::fs::create_dir(&second_root).unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);

        let first = runtime.register_sftp_backend(
            &location,
            StableId("/canonical-first".into()),
            Arc::new(LocalFsAdapter::new(first_root, backend_id.clone())),
        );
        let path = PathBuf::from(first.path);
        assert_eq!(
            runtime.resolve_backend(&path).root_stable_id,
            StableId("/canonical-first".into())
        );

        runtime.register_sftp_backend(
            &location,
            StableId("/canonical-second".into()),
            Arc::new(LocalFsAdapter::new(second_root, backend_id.clone())),
        );
        assert_eq!(
            runtime.resolve_backend(&path).root_stable_id,
            StableId("/canonical-second".into())
        );
        assert_eq!(
            runtime
                .registered_backends
                .lock()
                .unwrap()
                .iter()
                .filter(|backend| backend.backend_id == backend_id)
                .count(),
            1
        );

        assert!(runtime.unregister_sftp_location(&location));
        assert!(!runtime.unregister_sftp_location(&location));
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
    }
}
