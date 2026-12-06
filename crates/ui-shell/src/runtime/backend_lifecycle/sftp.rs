use super::*;
use crate::config::{load_sftp_credential, SavedSftpLocation};
use crate::remote_transport::{SftpAdapter, SftpConnectionOptions, SshAuthKind};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::object::BackendId;

enum SftpConnectionStart<'a> {
    Reuse(CloudSidebarLocation),
    Connect(PendingSftpConnection<'a>),
}

struct PendingSftpConnection<'a> {
    runtime: &'a AppRuntime,
    location: &'a SavedSftpLocation,
    generation: u64,
}

impl PendingSftpConnection<'_> {
    fn finish(
        self,
        root_stable_id: StableId,
        adapter: Arc<dyn BackendAdapter>,
    ) -> Result<CloudSidebarLocation, String> {
        let mut generations = self
            .runtime
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.get(&self.location.id) != Some(&self.generation) {
            return Err("saved SFTP location connection was superseded".into());
        }
        let result = self
            .runtime
            .register_sftp_backend(self.location, root_stable_id, adapter);
        generations.remove(&self.location.id);
        Ok(result)
    }
}

impl Drop for PendingSftpConnection<'_> {
    fn drop(&mut self) {
        // Failed or cancelled attempts release their reservation, not a newer attempt's.
        let mut generations = self
            .runtime
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.get(&self.location.id) == Some(&self.generation) {
            generations.remove(&self.location.id);
        }
    }
}

impl AppRuntime {
    /// Reuses an active session or connects on demand and registers its canonical remote root.
    #[tracing::instrument(name = "runtime.connect_sftp_location", skip_all)]
    pub async fn connect_sftp_location(
        &self,
        location: SavedSftpLocation,
    ) -> Result<CloudSidebarLocation, String> {
        location
            .validate()
            .map_err(|error| format!("invalid saved SFTP location: {error}"))?;
        let pending = match self.begin_sftp_connection(&location)? {
            SftpConnectionStart::Reuse(existing) => return Ok(existing),
            SftpConnectionStart::Connect(pending) => pending,
        };
        let password = load_sftp_credential(&location)
            .await
            .map_err(|error| error.to_string())?;
        let options = connection_options(&location, password)?;
        let adapter = Arc::new(
            SftpAdapter::new(
                sftp_backend_id(&location),
                options,
                location.base_path.clone(),
            )
            .map_err(|error| error.to_string())?,
        );
        adapter.connect().await.map_err(|error| error.to_string())?;
        let root_stable_id = adapter
            .root_ref()
            .map_err(|error| error.to_string())?
            .key
            .stable_id;
        pending.finish(root_stable_id, adapter)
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

    /// Look up an active session or reserve a new attempt in the same critical section used
    /// by unregister and completion, before any network await can begin.
    fn begin_sftp_connection<'a>(
        &'a self,
        location: &'a SavedSftpLocation,
    ) -> Result<SftpConnectionStart<'a>, String> {
        self.begin_sftp_connection_with_hook(location, || {})
    }

    fn begin_sftp_connection_with_hook<'a>(
        &'a self,
        location: &'a SavedSftpLocation,
        before_generation_insert: impl FnOnce(),
    ) -> Result<SftpConnectionStart<'a>, String> {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generations.contains_key(&location.id) {
            return Err("saved SFTP location connection is already in progress".into());
        }
        let backend_id = sftp_backend_id(location);
        if let Some(backend) = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|backend| backend.backend_id == backend_id)
        {
            return Ok(SftpConnectionStart::Reuse(CloudSidebarLocation {
                name: backend.display_name.clone(),
                path: backend.root_path.to_string_lossy().into_owned(),
            }));
        }
        // Tests pause between the active-session lookup and inserting the pending generation.
        before_generation_insert();
        let generation = self
            .next_sftp_connection_generation
            .fetch_add(1, Ordering::Relaxed);
        generations.insert(location.id.clone(), generation);
        Ok(SftpConnectionStart::Connect(PendingSftpConnection {
            runtime: self,
            location,
            generation,
        }))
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
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{mpsc, TryLockError};
    use std::task::{Context, Poll, Waker};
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

    fn pending(start: Result<SftpConnectionStart<'_>, String>) -> PendingSftpConnection<'_> {
        match start.unwrap() {
            SftpConnectionStart::Connect(pending) => pending,
            SftpConnectionStart::Reuse(_) => panic!("expected a new SFTP connection attempt"),
        }
    }

    fn connect_without_io(
        runtime: &AppRuntime,
        location: SavedSftpLocation,
    ) -> Result<CloudSidebarLocation, String> {
        let mut connect = pin!(runtime.connect_sftp_location(location));
        match connect
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("expected SFTP connection to return without waiting for I/O"),
        }
    }

    #[test]
    fn active_sftp_session_is_reused_with_its_registered_root() {
        let data = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let mut location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        let adapter: Arc<dyn BackendAdapter> =
            Arc::new(LocalFsAdapter::new(data.path().to_path_buf(), backend_id));
        let root = StableId("/canonical-root".into());
        let registered = pending(runtime.begin_sftp_connection(&location))
            .finish(root.clone(), adapter.clone())
            .unwrap();

        // The saved ID, not the request's display details, identifies the active session.
        for base_path in ["/root", "/updated-root"] {
            location.base_path = base_path.into();
            let reused = connect_without_io(&runtime, location.clone()).unwrap();
            assert_eq!(reused.name, registered.name);
            assert_eq!(reused.path, registered.path);
            let resolved = runtime.resolve_backend(Path::new(&reused.path));
            assert_eq!(resolved.root_stable_id, root);
            assert!(Arc::ptr_eq(&resolved.adapter, &adapter));
        }
    }

    #[test]
    fn duplicate_sftp_connection_fails_without_replacing_the_pending_attempt() {
        let data = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let first = pending(runtime.begin_sftp_connection(&location));

        assert_eq!(
            connect_without_io(&runtime, location.clone()).unwrap_err(),
            "saved SFTP location connection is already in progress"
        );
        assert_eq!(
            runtime
                .sftp_connection_generations
                .lock()
                .unwrap()
                .get(&location.id),
            Some(&first.generation)
        );
        // Cancelling the original attempt releases its reservation for a retry.
        drop(first);
        let _retry = pending(runtime.begin_sftp_connection(&location));
    }

    #[test]
    fn removed_sftp_attempt_cannot_register_or_clear_a_new_attempt() {
        let data = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        let adapter = Arc::new(LocalFsAdapter::new(
            data.path().to_path_buf(),
            backend_id.clone(),
        ));
        let first = pending(runtime.begin_sftp_connection(&location));
        assert!(runtime.unregister_sftp_location(&location));
        let second = pending(runtime.begin_sftp_connection(&location));

        assert!(first
            .finish(StableId("/stale".into()), adapter.clone())
            .is_err());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
        second.finish(StableId("/current".into()), adapter).unwrap();
    }

    #[test]
    fn concurrent_removal_invalidates_a_start_at_the_reservation_boundary() {
        let data = tempfile::tempdir().unwrap();
        let pending_root = data.path().join("pending");
        std::fs::create_dir(&pending_root).unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let backend_id = sftp_backend_id(&location);
        let (paused_tx, paused_rx) = mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = mpsc::sync_channel(0);

        let attempt = thread::scope(|scope| {
            let (starting_runtime, starting_location) = (&runtime, &location);
            let start = scope.spawn(move || {
                pending(
                    starting_runtime.begin_sftp_connection_with_hook(starting_location, || {
                        paused_tx.send(()).unwrap();
                        resume_rx.recv().unwrap();
                    }),
                )
            });
            paused_rx.recv().unwrap();

            let (removing_runtime, removing_location) = (&runtime, &location);
            let (lock_state_tx, lock_state_rx) = mpsc::sync_channel(0);
            let remove = scope.spawn(move || {
                let lock_is_held = matches!(
                    removing_runtime.sftp_connection_generations.try_lock(),
                    Err(TryLockError::WouldBlock)
                );
                lock_state_tx.send(lock_is_held).unwrap();
                removing_runtime.unregister_sftp_location(removing_location)
            });
            let lock_is_held = lock_state_rx.recv().unwrap();
            resume_tx.send(()).unwrap();

            let attempt = start.join().unwrap();
            assert!(lock_is_held);
            assert!(remove.join().unwrap());
            attempt
        });
        assert!(attempt
            .finish(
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
