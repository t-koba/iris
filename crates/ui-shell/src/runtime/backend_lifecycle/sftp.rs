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
    generation: Arc<CancellationToken>,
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
        if !generations
            .get(&self.location.id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.generation))
        {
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
        if generations
            .get(&self.location.id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.generation))
        {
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
        generation: Arc<CancellationToken>,
    ) -> Result<CloudSidebarLocation, String> {
        location
            .validate()
            .map_err(|error| format!("invalid saved SFTP location: {error}"))?;
        if let Some(unsupported) =
            agent_unsupported_error_on(cfg!(unix) || cfg!(windows), location.auth)
        {
            return Err(unsupported);
        }
        let pending = match self.begin_sftp_connection(&location, generation.clone())? {
            SftpConnectionStart::Reuse(existing) => return Ok(existing),
            SftpConnectionStart::Connect(pending) => pending,
        };
        let (root_stable_id, adapter) = tokio::select! {
            biased;
            _ = generation.cancelled() => return Err("saved SFTP location connection was superseded".into()),
            result = connect_sftp_backend(&location) => result?,
        };
        pending.finish(root_stable_id, adapter)
    }

    /// Cancel just this open attempt, without unregistering an active session.
    pub(crate) fn cancel_sftp_connection(&self, id: &str, generation: &Arc<CancellationToken>) {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        generation.cancel();
        if generations
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, generation))
        {
            generations.remove(id);
        }
    }

    /// Invalidates any pending connection and returns the root of the removed session, if any.
    pub fn unregister_sftp_location(&self, location: &SavedSftpLocation) -> Option<PathBuf> {
        location.validate().ok()?;
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(pending) = generations.remove(&location.id) {
            pending.cancel();
        }
        let backend_id = sftp_backend_id(location);
        let mut backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let index = backends
            .iter()
            .position(|backend| backend.backend_id == backend_id)?;
        let removed = backends.remove(index);
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&backend_id);
        self.known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&backend_id);
        Some(removed.root_path)
    }

    /// Look up an active session or reserve a new attempt in the same critical section used
    /// by unregister and completion, before any network await can begin.
    fn begin_sftp_connection<'a>(
        &'a self,
        location: &'a SavedSftpLocation,
        generation: Arc<CancellationToken>,
    ) -> Result<SftpConnectionStart<'a>, String> {
        self.begin_sftp_connection_with_hook(location, generation, || {})
    }

    fn begin_sftp_connection_with_hook<'a>(
        &'a self,
        location: &'a SavedSftpLocation,
        generation: Arc<CancellationToken>,
        before_generation_insert: impl FnOnce(),
    ) -> Result<SftpConnectionStart<'a>, String> {
        let mut generations = self
            .sftp_connection_generations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generation.is_cancelled() {
            return Err("saved SFTP location connection was superseded".into());
        }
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
        generations.insert(location.id.clone(), generation.clone());
        Ok(SftpConnectionStart::Connect(PendingSftpConnection {
            runtime: self,
            location,
            generation,
        }))
    }

    fn register_sftp_backend(
        &self,
        location: &SavedSftpLocation,
        root_stable_id: StableId,
        adapter: Arc<dyn BackendAdapter>,
    ) -> CloudSidebarLocation {
        self.register_remote_backend(
            sftp_backend_id(location),
            location.display_name(),
            root_stable_id,
            VolumeKind::OtherNetwork,
            adapter,
        )
    }
}

/// Explicit unsupported-agent error for a saved location on this platform.
/// `agent_supported` stands in for `cfg!(unix) || cfg!(windows)` so tests can
/// exercise the unsupported branch on any host. Saved settings are never
/// deleted or mutated; this only fails the open attempt before any network I/O,
/// preserving host-key verification.
pub(crate) fn agent_unsupported_error_on(
    agent_supported: bool,
    auth: SshAuthKind,
) -> Option<String> {
    (!auth.is_available_on(agent_supported))
        .then(|| crate::remote_transport::SSH_AGENT_UNSUPPORTED_MESSAGE.into())
}

async fn connect_sftp_backend(
    location: &SavedSftpLocation,
) -> Result<(StableId, Arc<SftpAdapter>), &'static str> {
    let password = load_sftp_credential(location)
        .await
        .map_err(|_| "saved SFTP credential is unavailable")?;
    let adapter = Arc::new(
        SftpAdapter::new(
            sftp_backend_id(location),
            connection_options(location, password)?,
            location.base_path.clone(),
        )
        .map_err(|_| "invalid saved SFTP connection options")?,
    );
    adapter
        .connect()
        .await
        .map_err(|_| "saved SFTP connection failed")?;
    let root = adapter
        .root_ref()
        .map_err(|_| "saved SFTP root is unavailable")?;
    Ok((root.key.stable_id, adapter))
}

fn connection_options(
    location: &SavedSftpLocation,
    password: Option<String>,
) -> Result<SftpConnectionOptions, &'static str> {
    if location.auth == SshAuthKind::Password && password.as_deref().is_none_or(str::is_empty) {
        return Err("saved SFTP password is unavailable");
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
    BackendId(format!("{SFTP_BACKEND_PREFIX}{}", location.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_transport::SSH_AGENT_UNSUPPORTED_MESSAGE;

    #[test]
    fn agent_saved_location_fails_fast_without_agent_support_without_network() {
        // Synthetic platform switch: `false` stands in for a build without agent
        // support so the unsupported branch is exercisable on the host without
        // a live agent.
        assert_eq!(
            agent_unsupported_error_on(false, SshAuthKind::Agent).as_deref(),
            Some(SSH_AGENT_UNSUPPORTED_MESSAGE)
        );
        assert!(agent_unsupported_error_on(true, SshAuthKind::Agent).is_none());
        for auth in [
            SshAuthKind::DefaultKey,
            SshAuthKind::IdentityFile,
            SshAuthKind::Password,
        ] {
            assert!(agent_unsupported_error_on(false, auth).is_none());
        }
    }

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
        generation: Arc<CancellationToken>,
    ) -> Result<CloudSidebarLocation, String> {
        let mut connect = pin!(runtime.connect_sftp_location(location, generation));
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
        let registered = pending(runtime.begin_sftp_connection(&location, Arc::default()))
            .finish(root.clone(), adapter.clone())
            .unwrap();

        // The saved ID, not the request's display details, identifies the active session.
        for base_path in ["/root", "/updated-root"] {
            location.base_path = base_path.into();
            let reused = connect_without_io(&runtime, location.clone(), Arc::default()).unwrap();
            assert_eq!(reused.name, registered.name);
            assert_eq!(reused.path, registered.path);
            let resolved = runtime.resolve_backend(Path::new(&reused.path));
            assert_eq!(resolved.root_stable_id, root);
            assert!(Arc::ptr_eq(&resolved.adapter, &adapter));
        }
    }

    #[tokio::test]
    async fn sftp_sidebar_reuses_canonical_root_and_removes_open_tabs_from_it() {
        use crate::messages::{Message, PaneMessage, SftpMessage, SidebarMessage};
        use crate::state::{AppState, DirectoryTarget};
        use crate::test_support::saved_sftp_location;
        use crate::update::update;
        use iced::futures::StreamExt;
        use iced_runtime::{task::into_stream, Action};

        let data = tempfile::tempdir().unwrap();
        let runtime = app_runtime();
        let location = saved_sftp_location("sftp-sidebar-reuse-fixture");
        let backend_id = sftp_backend_id(&location);
        let canonical = StableId("/server-resolved-root".into());
        let root = runtime
            .register_sftp_backend(
                &location,
                canonical.clone(),
                Arc::new(LocalFsAdapter::new(data.path().into(), backend_id.clone())),
            )
            .path;
        let mut state = AppState::default();
        state.layout_restored = true;
        state.dual_pane_enabled = true;
        state.active_pane = 1;
        state.saved_sftp_locations.push(location.clone());

        let mut open = into_stream(update(
            &mut state,
            SftpMessage::Open(location.id.clone()).into(),
        ))
        .unwrap();
        let Some(Action::Output(opened)) = open.next().await else {
            panic!("expected SFTP open completion");
        };
        let mut navigation = into_stream(update(&mut state, opened)).unwrap();
        assert_eq!(state.pane(1).current_path, root);
        assert!(state.pane(0).current_path.is_empty());
        while let Some(action) = navigation.next().await {
            if let Action::Output(
                message @ Message::Pane(1, PaneMessage::RemotePathResolved { .. }),
            ) = action
            {
                let _ = update(&mut state, message);
            }
        }
        let DirectoryTarget::Object(directory) = state.pane(1).directory_target() else {
            panic!("expected a resolved SFTP directory");
        };
        assert_eq!(directory.key.stable_id, canonical);
        assert!(
            state.pane_tab_configs().is_empty(),
            "SFTP paths are session-only"
        );
        let _ = update(&mut state, SidebarMessage::AddCurrentPathToFavorites.into());
        assert!(state
            .sidebar_groups
            .iter()
            .all(|group| group.items.iter().all(|item| item.path != root)));

        state.pane_mut(0).current_path = Path::new(&root)
            .join("nested")
            .to_string_lossy()
            .into_owned();
        state.open_tab(0);
        let other = format!("{root}-different");
        state.pane_mut(0).current_path = other.clone();
        // Reloading unchanged settings while the session is active doesn't retire it.
        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(crate::config::LayoutConfig {
                saved_sftp_locations: vec![location],
                ..Default::default()
            }),
        );
        assert_eq!(state.pane(1).current_path, root);
        let _ = update(
            &mut state,
            Message::LayoutConfigLoaded(crate::config::LayoutConfig::default()),
        );
        let home = dirs_next::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        assert_eq!(Path::new(&state.pane_tabs(0).tabs()[0].current_path), home);
        assert_eq!(state.pane(0).current_path, other);
        assert_eq!(Path::new(&state.pane(1).current_path), home);
        assert!(matches!(
            state.pane(1).directory_target(),
            DirectoryTarget::Path(_)
        ));
        assert!(state.saved_sftp_locations.is_empty());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
    }

    #[test]
    fn duplicate_sftp_connection_fails_without_replacing_the_pending_attempt() {
        let data = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let first = pending(runtime.begin_sftp_connection(&location, Arc::default()));

        assert_eq!(
            connect_without_io(&runtime, location.clone(), Arc::default()).unwrap_err(),
            "saved SFTP location connection is already in progress"
        );
        assert!(Arc::ptr_eq(
            &runtime.sftp_connection_generations.lock().unwrap()[&location.id],
            &first.generation,
        ));
        // Cancelling the original attempt releases its reservation for a retry.
        drop(first);
        let _retry = pending(runtime.begin_sftp_connection(&location, Arc::default()));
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
        let first = pending(runtime.begin_sftp_connection(&location, Arc::default()));
        assert!(runtime.unregister_sftp_location(&location).is_none());
        assert!(first.generation.is_cancelled());
        let second = pending(runtime.begin_sftp_connection(&location, Arc::default()));

        assert!(first
            .finish(StableId("/stale".into()), adapter.clone())
            .is_err());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
        second.finish(StableId("/current".into()), adapter).unwrap();
    }

    #[test]
    fn sftp_cancel_invalidates_only_its_generation_and_preserves_reuse() {
        let data = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(data.path());
        let location = saved_location(SshAuthKind::Agent, None);
        let before_poll = Arc::default();
        runtime.cancel_sftp_connection(&location.id, &before_poll);
        assert!(connect_without_io(&runtime, location.clone(), before_poll).is_err());

        let first = pending(runtime.begin_sftp_connection(&location, Arc::default()));
        let cancelled = first.generation.clone();
        runtime.cancel_sftp_connection(&location.id, &cancelled);
        let retry = pending(runtime.begin_sftp_connection(&location, Arc::default()));
        runtime.cancel_sftp_connection(&location.id, &cancelled);
        let adapter = Arc::new(LocalFsAdapter::new(
            data.path().into(),
            sftp_backend_id(&location),
        ));
        assert!(first
            .finish(StableId("/stale".into()), adapter.clone())
            .is_err());
        let current = retry.finish(StableId("/current".into()), adapter).unwrap();

        let reuse = Arc::new(CancellationToken::new());
        assert_eq!(
            connect_without_io(&runtime, location.clone(), reuse.clone())
                .unwrap()
                .path,
            current.path
        );
        runtime.cancel_sftp_connection(&location.id, &reuse);
        assert_eq!(
            connect_without_io(&runtime, location, Arc::default())
                .unwrap()
                .path,
            current.path
        );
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
                pending(starting_runtime.begin_sftp_connection_with_hook(
                    starting_location,
                    Arc::default(),
                    || {
                        paused_tx.send(()).unwrap();
                        resume_rx.recv().unwrap();
                    },
                ))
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
            assert!(remove.join().unwrap().is_none());
            assert!(attempt.generation.is_cancelled());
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

        assert_eq!(runtime.unregister_sftp_location(&location), Some(path));
        assert!(runtime.unregister_sftp_location(&location).is_none());
        assert!(runtime.registry.lock().unwrap().get(&backend_id).is_none());
    }
}
