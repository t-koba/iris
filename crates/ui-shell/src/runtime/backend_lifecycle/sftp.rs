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
    pub(crate) fn sftp_session_lost(&self, location: &SavedSftpLocation) -> bool {
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&sftp_backend_id(location))
            .is_some_and(|adapter| {
                (adapter.as_ref() as &dyn std::any::Any)
                    .downcast_ref::<SftpAdapter>()
                    .is_some_and(|sftp| !sftp.has_session())
            })
    }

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
        let removed = self.take_registered_backend(|backend| backend.backend_id == backend_id)?;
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
        setup_timeout: SftpConnectionOptions::DEFAULT_SETUP_TIMEOUT,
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
mod tests;
