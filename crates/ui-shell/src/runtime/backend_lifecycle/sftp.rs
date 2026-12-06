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
        let generation = self.begin_sftp_connection(&location);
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
        let removed_session = self.remove_sftp_backend_locked(&sftp_backend_id(location));
        removed_session || invalidated_connection
    }

    /// Start a new attempt and retire the old session in the same critical section used by
    /// unregister and completion. This gives removal a generation to invalidate before any
    /// network await can begin.
    fn begin_sftp_connection(&self, location: &SavedSftpLocation) -> u64 {
        self.begin_sftp_connection_with_hook(location, || {})
    }

    fn begin_sftp_connection_with_hook(
        &self,
        location: &SavedSftpLocation,
        before_generation_insert: impl FnOnce(),
    ) -> u64 {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.remove_sftp_backend_locked(&sftp_backend_id(location));
        // Keep this boundary inside the generation lock: tests pause here to prove removal
        // cannot slip between retiring the old backend and registering the new attempt.
        before_generation_insert();
        let generation = self
            .next_sftp_connection_generation
            .fetch_add(1, Ordering::Relaxed);
        generations.insert(location.id.clone(), generation);
        generation
    }

    /// Caller holds `sftp_connection_generations`, serializing registry changes with generation
    /// invalidation and successful registration.
    fn remove_sftp_backend_locked(&self, backend_id: &BackendId) -> bool {
        let mut backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(index) = backends
            .iter()
            .position(|backend| backend.backend_id == *backend_id)
        else {
            return false;
        };
        backends.remove(index);
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(backend_id);
        true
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
    use std::sync::{mpsc, Arc, TryLockError};
    use std::thread;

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
        let first_generation = runtime.begin_sftp_connection(&location);
        let second_generation = runtime.begin_sftp_connection(&location);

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
        let third_generation = runtime.begin_sftp_connection(&location);
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());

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
    fn starting_and_removing_sftp_session_cannot_resurrect_a_backend() {
        let data = tempfile::tempdir().unwrap();
        let existing_root = data.path().join("existing");
        let pending_root = data.path().join("pending");
        std::fs::create_dir(&existing_root).unwrap();
        std::fs::create_dir(&pending_root).unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        runtime.register_sftp_backend(
            &location,
            StableId("/existing".into()),
            Arc::new(LocalFsAdapter::new(existing_root, backend_id.clone())),
        );

        let generation = runtime.begin_sftp_connection(&location);
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
        assert!(runtime.unregister_sftp_location(&location));
        assert!(runtime
            .finish_sftp_connection(
                &location,
                generation,
                StableId("/pending".into()),
                Arc::new(LocalFsAdapter::new(pending_root, backend_id.clone())),
            )
            .is_err());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
        assert!(!runtime
            .registered_backends
            .lock()
            .unwrap()
            .iter()
            .any(|backend| backend.backend_id == backend_id));
    }

    #[test]
    fn concurrent_removal_invalidates_a_start_at_the_retirement_boundary() {
        let data = tempfile::tempdir().unwrap();
        let pending_root = data.path().join("pending");
        std::fs::create_dir(&pending_root).unwrap();
        let runtime = Arc::new(AppRuntime::initialize_in(data.path()));
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        let (paused_tx, paused_rx) = mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = mpsc::sync_channel(0);

        let starting_runtime = Arc::clone(&runtime);
        let starting_location = location.clone();
        let start = thread::spawn(move || {
            starting_runtime.begin_sftp_connection_with_hook(&starting_location, || {
                paused_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            })
        });
        paused_rx.recv().unwrap();

        let removing_runtime = Arc::clone(&runtime);
        let removing_location = location.clone();
        let (lock_state_tx, lock_state_rx) = mpsc::sync_channel(0);
        let remove = thread::spawn(move || {
            let lock_is_held = matches!(
                removing_runtime.sftp_connection_generations.try_lock(),
                Err(TryLockError::WouldBlock)
            );
            lock_state_tx.send(lock_is_held).unwrap();
            removing_runtime.unregister_sftp_location(&removing_location)
        });
        assert!(lock_state_rx.recv().unwrap());
        resume_tx.send(()).unwrap();

        let generation = start.join().unwrap();
        assert!(remove.join().unwrap());
        assert!(runtime
            .finish_sftp_connection(
                &location,
                generation,
                StableId("/stale-after-removal".into()),
                Arc::new(LocalFsAdapter::new(pending_root, backend_id.clone())),
            )
            .is_err());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
        assert!(!runtime
            .registered_backends
            .lock()
            .unwrap()
            .iter()
            .any(|backend| backend.backend_id == backend_id));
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
