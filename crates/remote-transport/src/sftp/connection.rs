//! SSH connection and authentication for SFTP.
//!
//! Owns [`SftpConnectionOptions`], known-hosts checking, SSH/SFTP connection
//! setup, pooled connection leases and SSH authentication helpers. Transfer
//! orchestration, read handles, staging, pipelines and remote path helpers
//! stay in the parent [`crate::sftp`] module.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use russh::client;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{self, Algorithm, HashAlg};
use russh::{Channel, ChannelOpenFailure, ChannelStream};
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::{RawSftpSession, SftpSession};
use russh_sftp::protocol::{Packet, StatusCode};
use tracing::debug;

use crate::{RemoteTransportMapping, SshAuthKind, SSH_AGENT_UNSUPPORTED_MESSAGE};

pub(super) const KEEPALIVE_SECS: u64 = 30;
pub(super) const SFTP_PIPELINE_CHUNK_BYTES: usize = 240 * 1024;

const SFTP_POOL_IDLE_TTL: Duration = Duration::from_secs(120);
const SFTP_POOL_MAX_IDLE_PER_KEY: usize = 2;

pub(super) const DEFAULT_KEY_CANDIDATES: [&str; 2] = ["id_ed25519", "id_ecdsa"];

pub(super) type SshHandle = client::Handle<KnownHostsHandler>;

/// SSH connection settings for SFTP, independent of a local mount or remote base path.
#[derive(Clone, PartialEq)]
pub struct SftpConnectionOptions {
    pub host: String,
    pub port: u16,
    /// Login name. Empty or whitespace-only uses `USER`, then `USERNAME`.
    pub username: String,
    pub auth: SshAuthKind,
    /// Path to the private key for `IdentityFile` authentication.
    pub identity_file: String,
    /// Password for `Password` auth, or a key passphrase for `DefaultKey`/`IdentityFile` auth.
    pub password: String,
}

impl From<&RemoteTransportMapping> for SftpConnectionOptions {
    fn from(mapping: &RemoteTransportMapping) -> Self {
        Self {
            host: mapping.host.clone(),
            port: mapping.ssh_port,
            username: if mapping.ssh_username.trim().is_empty() {
                String::new()
            } else {
                mapping.ssh_username.clone()
            },
            auth: mapping.auth,
            identity_file: mapping.ssh_identity_file.clone(),
            password: mapping.ssh_password.clone(),
        }
    }
}

impl SftpConnectionOptions {
    pub(super) fn validate(&self) -> Result<(), String> {
        self.validate_on(cfg!(unix) || cfg!(windows))
    }

    /// Test hook for [`SftpConnectionOptions::validate`]: `agent_supported`
    /// stands in for `cfg!(unix) || cfg!(windows)` so tests can exercise the
    /// unsupported-agent branch on any host.
    /// Saved settings are never rewritten here; this only fails the connection attempt.
    pub(super) fn validate_on(&self, agent_supported: bool) -> Result<(), String> {
        if self.auth == SshAuthKind::Agent && !SshAuthKind::Agent.is_available_on(agent_supported) {
            return Err(SSH_AGENT_UNSUPPORTED_MESSAGE.into());
        }
        if self.host.trim().is_empty() {
            return Err("SSH host is empty".into());
        }
        if self.port == 0 {
            return Err("SSH port must be at least 1".into());
        }
        match self.auth {
            SshAuthKind::IdentityFile
                if self.identity_file.trim().is_empty()
                    || !Path::new(&self.identity_file).is_absolute() =>
            {
                return Err("SSH identity file must be an absolute path".into());
            }
            SshAuthKind::Password if self.password.is_empty() => {
                return Err("SSH password is empty".into());
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn resolved_username(&self) -> Result<String, String> {
        if !self.username.trim().is_empty() {
            return Ok(self.username.clone());
        }
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .map_err(|_| "failed to resolve local SSH username from environment".to_string())
    }
}

impl std::fmt::Debug for SftpConnectionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpConnectionOptions")
            .field("port", &self.port)
            .field("auth", &self.auth)
            .field("password", &"[redacted]")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) struct KnownHostsHandler {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) known_hosts_path: Option<PathBuf>,
}

#[derive(Debug)]
pub(super) struct SftpHandlerError(String);

pub(super) struct ConnectedSftp {
    #[cfg(not(test))]
    pub(super) _handle: SshHandle,
    #[cfg(test)]
    pub(super) _handle: Option<SshHandle>,
    pub(super) session: SftpSession,
    pub(super) transfer_session: Arc<SftpTransferSession>,
}

// The batch shortcut requests Overwrite only. Standard SFTP v3 rename cannot
// replace an existing entry; never emulate replacement by unlinking it first.
pub(super) struct SftpTransferSession {
    raw: RawSftpSession,
    posix_rename: bool,
}

impl std::ops::Deref for SftpTransferSession {
    type Target = RawSftpSession;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl SftpTransferSession {
    pub(super) async fn init(raw: RawSftpSession) -> Result<Arc<Self>, SftpError> {
        let version = raw.init().await?;
        Ok(Arc::new(Self {
            raw,
            posix_rename: version
                .extensions
                .get("posix-rename@openssh.com")
                .is_some_and(|version| version == "1"),
        }))
    }

    pub(super) async fn publish(&self, staging: &str, destination: &str) -> Result<(), String> {
        let result = if self.posix_rename {
            let mut data = Vec::new();
            for path in [staging, destination] {
                // SFTP strings have a protocol-defined u32 byte length.
                let length = u32::try_from(path.len())
                    .map_err(|_| "SFTP rename path exceeds the protocol string length")?;
                data.extend_from_slice(&length.to_be_bytes());
                data.extend_from_slice(path.as_bytes());
            }
            match self.raw.extended("posix-rename@openssh.com", data).await {
                Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => Ok(()),
                Ok(Packet::Status(status)) => Err(SftpError::Status(status)),
                Ok(_) => Err(SftpError::UnexpectedPacket),
                Err(error) => Err(error),
            }
        } else {
            self.raw.rename(staging, destination).await.map(|_| ())
        };
        let rename_strategy = if self.posix_rename {
            "server-advertised POSIX rename was attempted"
        } else {
            "server did not advertise POSIX rename; standard SFTP rename was attempted"
        };
        result.map_err(|error| {
            format!(
                "failed to publish remote file {destination}: {error}; {rename_strategy}; \
                 publication outcome may be uncertain and Iris did not unlink the destination"
            )
        })
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct SftpPoolKey {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) username: String,
    pub(super) auth: &'static str,
    pub(super) auth_detail: String,
}

struct PooledSftp {
    connected: ConnectedSftp,
    last_used: Instant,
}

#[derive(Default)]
struct SftpPool {
    idle: HashMap<SftpPoolKey, VecDeque<PooledSftp>>,
}

pub(super) struct SftpConnectionLease {
    pub(super) key: SftpPoolKey,
    pub(super) connected: Option<ConnectedSftp>,
    pub(super) reused: bool,
    pub(super) readiness_checked: bool,
}

impl std::fmt::Display for SftpHandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SftpHandlerError {}

impl From<russh::Error> for SftpHandlerError {
    fn from(error: russh::Error) -> Self {
        Self(error.to_string())
    }
}

impl client::Handler for KnownHostsHandler {
    type Error = SftpHandlerError;

    async fn check_server_key(
        &mut self,
        server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Host certificates are matched by their underlying key; CA trust is not supported.
        let server_public_key = server_key.public_key();
        let checked = match &self.known_hosts_path {
            Some(path) => {
                keys::check_known_hosts_path(&self.host, self.port, &server_public_key, path)
            }
            None => keys::check_known_hosts(&self.host, self.port, &server_public_key),
        };
        checked.map_err(|error| {
            SftpHandlerError(format!(
                "known_hosts validation failed for {}:{}: {error}",
                self.host, self.port
            ))
        })
    }

    async fn check_server_key_rekey(
        &mut self,
        rekey: client::RekeyServerKey<'_>,
    ) -> Result<bool, Self::Error> {
        Ok(rekey_server_key_matches(rekey.presented, rekey.previous))
    }

    // Iris opens the channels it needs and never serves one the server opens
    // (remote forwarding, agent or X11 forwarding). Accepting one retains its
    // buffers until the server closes it, so every server-opened channel is
    // refused.

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        _channel: Channel<client::Msg>,
        _connected_address: &str,
        _connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_forwarded_streamlocal(
        &mut self,
        _channel: Channel<client::Msg>,
        _socket_path: &str,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        _channel: Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_session(
        &mut self,
        _channel: Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_direct_tcpip(
        &mut self,
        _channel: Channel<client::Msg>,
        _host_to_connect: &str,
        _port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_direct_streamlocal(
        &mut self,
        _channel: Channel<client::Msg>,
        _socket_path: &str,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }

    async fn server_channel_open_x11(
        &mut self,
        _channel: Channel<client::Msg>,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        refuse_server_channel(reply).await
    }
}

pub(super) fn rekey_server_key_matches(
    presented: &russh::keys::PublicKeyOrCertificate,
    previous: &russh::keys::PublicKeyOrCertificate,
) -> bool {
    presented == previous
}

async fn refuse_server_channel(reply: client::ChannelOpenHandle) -> Result<(), SftpHandlerError> {
    reply
        .reject(ChannelOpenFailure::AdministrativelyProhibited)
        .await;
    Ok(())
}

async fn connect_ssh(options: &SftpConnectionOptions, username: &str) -> Result<SshHandle, String> {
    connect_ssh_with(options, username, None, None).await
}

pub(super) async fn connect_ssh_with(
    options: &SftpConnectionOptions,
    username: &str,
    known_hosts_path: Option<&Path>,
    home_override: Option<&Path>,
) -> Result<SshHandle, String> {
    let config = ssh_client_config();
    let handler = KnownHostsHandler {
        host: options.host.clone(),
        port: options.port,
        known_hosts_path: known_hosts_path.map(Path::to_path_buf),
    };
    let mut handle = client::connect(
        Arc::new(config),
        (options.host.as_str(), options.port),
        handler,
    )
    .await
    .map_err(|error| format!("failed to connect SSH session: {error}"))?;

    match options.auth {
        SshAuthKind::Agent => authenticate_with_agent(&mut handle, username).await?,
        SshAuthKind::DefaultKey => {
            authenticate_with_default_key(&mut handle, username, options, home_override).await?
        }
        SshAuthKind::IdentityFile => {
            authenticate_with_identity_file(&mut handle, username, options).await?
        }
        SshAuthKind::Password => authenticate_with_password(&mut handle, username, options).await?,
    }

    Ok(handle)
}

pub(super) async fn open_sftp_channel(
    handle: &SshHandle,
) -> Result<ChannelStream<client::Msg>, String> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|error| format!("failed to open SSH session channel: {error}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|error| format!("failed to request SFTP subsystem: {error}"))?;

    Ok(channel.into_stream())
}

async fn connect_sftp(
    options: &SftpConnectionOptions,
    username: &str,
) -> Result<ConnectedSftp, String> {
    let handle = connect_ssh(options, username).await?;
    let session = SftpSession::new(open_sftp_channel(&handle).await?)
        .await
        .map_err(|error| format!("failed to initialize SFTP session: {error}"))?;
    session.set_timeout(KEEPALIVE_SECS);

    let transfer_channel = handle
        .channel_open_session()
        .await
        .map_err(|error| format!("failed to open SFTP transfer channel: {error}"))?;
    transfer_channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|error| format!("failed to request SFTP transfer subsystem: {error}"))?;
    let transfer_session = RawSftpSession::new(transfer_channel.into_stream());
    transfer_session.set_timeout(KEEPALIVE_SECS);
    let transfer_session = SftpTransferSession::init(transfer_session)
        .await
        .map_err(|error| format!("failed to initialize SFTP transfer session: {error}"))?;

    Ok(ConnectedSftp {
        #[cfg(not(test))]
        _handle: handle,
        #[cfg(test)]
        _handle: Some(handle),
        session,
        transfer_session,
    })
}

pub(super) fn ssh_client_config() -> client::Config {
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(KEEPALIVE_SECS));
    config.nodelay = true;
    config.window_size = 2 * 1024 * 1024;
    config.maximum_packet_size = SFTP_PIPELINE_CHUNK_BYTES as u32;
    // Keep 0.66's fixed-group compatibility for older NAS, but only after
    // russh's current fast defaults so ordinary servers do not select them.
    let mut kex = config.preferred.kex.to_vec();
    kex.extend([
        russh::kex::DH_G15_SHA512,
        russh::kex::DH_G16_SHA512,
        russh::kex::DH_G17_SHA512,
        russh::kex::DH_G18_SHA512,
    ]);
    config.preferred.kex = std::borrow::Cow::Owned(kex);
    config
}

impl SftpConnectionLease {
    pub(super) async fn checkout(
        options: &SftpConnectionOptions,
        mapping_id: &str,
    ) -> Result<Self, String> {
        let key = sftp_pool_key(options)?;
        let pooled = {
            let mut pool = sftp_pool()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            pool.checkout(&key, Instant::now())
        };
        if let Some(connected) = pooled {
            let alive =
                tokio::time::timeout(Duration::from_secs(5), connected.session.canonicalize("."))
                    .await
                    .is_ok_and(|result| result.is_ok());
            if !alive {
                let _ = connected.session.close().await;
                let _ = connected.transfer_session.close_session();
                return Self::fresh(options, mapping_id).await;
            }
            debug!(
                mapping_id_hash = %iris_core_domain::observability::path_hash(mapping_id),
                host_hash = %iris_core_domain::observability::path_hash(&options.host),
                auth = key.auth,
                "sftp.pool_reuse"
            );
            return Ok(Self {
                key,
                connected: Some(connected),
                reused: true,
                readiness_checked: true,
            });
        }

        Self::fresh(options, mapping_id).await
    }

    pub(super) async fn fresh(
        options: &SftpConnectionOptions,
        mapping_id: &str,
    ) -> Result<Self, String> {
        let key = sftp_pool_key(options)?;
        debug!(
            mapping_id_hash = %iris_core_domain::observability::path_hash(mapping_id),
            host_hash = %iris_core_domain::observability::path_hash(&options.host),
            port = options.port,
            auth = ?options.auth,
            "sftp.connect_start"
        );
        let connected = connect_sftp(options, &key.username).await?;
        debug!(
            mapping_id_hash = %iris_core_domain::observability::path_hash(mapping_id),
            auth = ?options.auth,
            "sftp.connect_complete"
        );
        Ok(Self {
            key,
            connected: Some(connected),
            reused: false,
            readiness_checked: false,
        })
    }

    pub(super) fn session(&self) -> &SftpSession {
        &self
            .connected
            .as_ref()
            .expect("sftp lease must hold a connection")
            .session
    }

    pub(super) fn transfer_session(&self) -> Arc<SftpTransferSession> {
        Arc::clone(
            &self
                .connected
                .as_ref()
                .expect("sftp lease must hold a connection")
                .transfer_session,
        )
    }

    pub(super) fn return_to_pool(&mut self) {
        let Some(connected) = self.connected.take() else {
            return;
        };
        let mut pool = sftp_pool()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pool.checkin(self.key.clone(), connected, Instant::now());
    }

    pub(super) async fn close(&mut self) {
        if let Some(connected) = self.connected.take() {
            let _ = connected.session.close().await;
            let _ = connected.transfer_session.close_session();
        }
    }
}

// Test-only lease provisioning: execute_sftp_plan keeps its own retry
// orchestration; tests replace only the network checkout with memory sessions.
#[cfg(test)]
pub(super) type TestLeaseFactory =
    Box<dyn Fn(&SftpConnectionOptions, bool) -> Result<SftpConnectionLease, String>>;

#[cfg(test)]
std::thread_local! {
    static TEST_LEASE_FACTORY: RefCell<Option<TestLeaseFactory>> = RefCell::new(None);
}

#[cfg(not(test))]
pub(super) fn test_lease(
    _options: &SftpConnectionOptions,
    _fresh: bool,
) -> Option<Result<SftpConnectionLease, String>> {
    None
}

#[cfg(test)]
pub(super) fn test_lease(
    options: &SftpConnectionOptions,
    fresh: bool,
) -> Option<Result<SftpConnectionLease, String>> {
    TEST_LEASE_FACTORY.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|factory| factory(options, fresh))
    })
}

#[cfg(test)]
pub(super) struct TestLeaseFactoryGuard;

#[cfg(test)]
impl Drop for TestLeaseFactoryGuard {
    fn drop(&mut self) {
        TEST_LEASE_FACTORY.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(super) fn install_test_lease_factory(
    factory: impl Fn(&SftpConnectionOptions, bool) -> Result<SftpConnectionLease, String> + 'static,
) -> TestLeaseFactoryGuard {
    TEST_LEASE_FACTORY.with(|slot| {
        assert!(slot.borrow().is_none(), "lease factory already installed");
        *slot.borrow_mut() = Some(Box::new(factory));
    });
    TestLeaseFactoryGuard
}

impl SftpPool {
    fn checkout(&mut self, key: &SftpPoolKey, now: Instant) -> Option<ConnectedSftp> {
        self.prune_expired(now);
        let connected = self
            .idle
            .get_mut(key)
            .and_then(|entries| entries.pop_back())
            .map(|pooled| pooled.connected);
        if self.idle.get(key).is_some_and(VecDeque::is_empty) {
            self.idle.remove(key);
        }
        connected
    }

    fn checkin(&mut self, key: SftpPoolKey, connected: ConnectedSftp, now: Instant) {
        self.prune_expired(now);
        let entries = self.idle.entry(key).or_default();
        entries.push_back(PooledSftp {
            connected,
            last_used: now,
        });
        while entries.len() > SFTP_POOL_MAX_IDLE_PER_KEY {
            entries.pop_front();
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        self.idle.retain(|_, entries| {
            entries.retain(|entry| {
                now.saturating_duration_since(entry.last_used) <= SFTP_POOL_IDLE_TTL
            });
            !entries.is_empty()
        });
    }
}

fn sftp_pool() -> &'static Mutex<SftpPool> {
    static POOL: OnceLock<Mutex<SftpPool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(SftpPool::default()))
}

pub(super) fn sftp_pool_key(options: &SftpConnectionOptions) -> Result<SftpPoolKey, String> {
    Ok(SftpPoolKey {
        host: options.host.clone(),
        port: options.port,
        username: options.resolved_username()?,
        auth: options.auth.as_config_str(),
        auth_detail: sftp_pool_auth_detail(options),
    })
}

fn sftp_pool_auth_detail(options: &SftpConnectionOptions) -> String {
    match options.auth {
        SshAuthKind::IdentityFile => format!(
            "{}:{}",
            options.identity_file,
            iris_core_domain::observability::stable_hash(options.password.as_bytes())
        ),
        SshAuthKind::Password => {
            iris_core_domain::observability::stable_hash(options.password.as_bytes())
        }
        SshAuthKind::Agent | SshAuthKind::DefaultKey => String::new(),
    }
}

/// Identity enumeration, signing and authentication shared by every agent
/// transport. Unix connects over `SSH_AUTH_SOCK`; Windows connects to the
/// OpenSSH agent named pipe. Both end up here so key handling stays identical.
#[cfg(any(unix, windows))]
pub(super) async fn authenticate_with_agent_client<S>(
    handle: &mut SshHandle,
    username: &str,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
) -> Result<(), String>
where
    S: russh::keys::agent::client::AgentStream + Unpin + Send,
{
    let identities = agent
        .request_identities()
        .await
        .map_err(|error| format!("failed to enumerate SSH agent identities: {error}"))?;
    if identities.is_empty() {
        return Err("SSH agent has no available identities".into());
    }

    let preferred_hash = preferred_rsa_hash(handle).await?;
    for identity in identities {
        let public_key = identity.public_key().into_owned();
        let result = handle
            .authenticate_publickey_with(
                username.to_string(),
                public_key.clone(),
                rsa_hash_for_algorithm(public_key.algorithm(), preferred_hash),
                agent,
            )
            .await
            .map_err(|error| format!("SSH agent authentication failed: {error}"))?;
        if result.success() {
            debug!(
                username_hash = %iris_core_domain::observability::path_hash(username),
                "sftp.auth_agent_success"
            );
            return Ok(());
        }
    }

    Err(format!(
        "SSH agent authentication failed for {}@{}",
        username,
        if handle.is_closed() {
            "closed-session"
        } else {
            "remote-host"
        }
    ))
}

#[cfg(unix)]
async fn authenticate_with_agent(handle: &mut SshHandle, username: &str) -> Result<(), String> {
    use russh::keys::agent::client::AgentClient;
    use tokio::net::UnixStream;

    let agent_path = std::env::var_os("SSH_AUTH_SOCK")
        .ok_or_else(|| "SSH agent is not available (SSH_AUTH_SOCK is not set)".to_string())?;
    let stream = UnixStream::connect(agent_path)
        .await
        .map_err(|error| format!("failed to connect SSH agent: {error}"))?;
    authenticate_with_agent_client(handle, username, &mut AgentClient::connect(stream)).await
}

/// Windows OpenSSH agent pipe; needs a running OpenSSH Authentication Agent
/// with the key loaded. Never touched by synthetic tests, which use an
/// isolated `iris-synthetic-ssh-agent-*` pipe instead.
#[cfg(windows)]
pub(super) const OPENSSH_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";
/// Bound the library's busy-pipe retry: `connect_named_pipe` polls a busy
/// pipe every 50 ms with no deadline of its own. Production keeps a 5 second
/// bound; tests pass a shorter timeout through the same helper.
#[cfg(windows)]
pub(super) const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Connect to a Windows agent named pipe with an explicit deadline.
/// Private test seam for the timeout; production always passes
/// [`AGENT_CONNECT_TIMEOUT`] with [`OPENSSH_AGENT_PIPE`].
#[cfg(windows)]
pub(super) async fn connect_agent_named_pipe(
    pipe_path: &str,
    timeout: Duration,
) -> Result<
    russh::keys::agent::client::AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>,
    String,
> {
    let display = pipe_path.to_string();
    tokio::time::timeout(
        timeout,
        russh::keys::agent::client::AgentClient::connect_named_pipe(pipe_path),
    )
    .await
    .map_err(|_| format!("timed out connecting to SSH agent ({display})"))?
    .map_err(|error| format!("failed to connect SSH agent: {error}"))
}

/// Authenticate over a caller-selected Windows agent pipe. Production calls
/// this with the OpenSSH pipe and [`AGENT_CONNECT_TIMEOUT`]; synthetic tests
/// call it with an isolated pipe and a short timeout. Key handling stays in
/// [`authenticate_with_agent_client`] either way.
#[cfg(windows)]
async fn authenticate_with_agent_at(
    handle: &mut SshHandle,
    username: &str,
    pipe_path: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut agent = connect_agent_named_pipe(pipe_path, timeout).await?;
    authenticate_with_agent_client(handle, username, &mut agent).await
}

#[cfg(windows)]
async fn authenticate_with_agent(handle: &mut SshHandle, username: &str) -> Result<(), String> {
    authenticate_with_agent_at(handle, username, OPENSSH_AGENT_PIPE, AGENT_CONNECT_TIMEOUT).await
}

#[cfg(not(any(unix, windows)))]
async fn authenticate_with_agent(_handle: &mut SshHandle, _username: &str) -> Result<(), String> {
    Err(SSH_AGENT_UNSUPPORTED_MESSAGE.into())
}

async fn authenticate_with_default_key(
    handle: &mut SshHandle,
    username: &str,
    options: &SftpConnectionOptions,
    home_override: Option<&Path>,
) -> Result<(), String> {
    let key_paths = match home_override {
        Some(home) => default_private_key_paths_with(Some(home)),
        // Preserve the production helper as the default-key source of truth.
        None => default_private_key_paths(),
    };
    if key_paths.is_empty() {
        return Err("no default SSH private keys were found under ~/.ssh".into());
    }

    let preferred_hash = preferred_rsa_hash(handle).await?;
    let passphrase = key_passphrase(options);
    for key_path in key_paths {
        if try_private_key(handle, username, &key_path, passphrase, preferred_hash).await? {
            return Ok(());
        }
    }

    Err(format!(
        "default SSH key authentication failed for {}",
        username
    ))
}

/// Loads `key_path` and offers it; `Ok(false)` means the server rejected the key.
async fn try_private_key(
    handle: &mut SshHandle,
    username: &str,
    key_path: &Path,
    passphrase: Option<&str>,
    preferred_hash: Option<HashAlg>,
) -> Result<bool, String> {
    let private_key = russh::keys::load_secret_key(key_path, passphrase)
        .map_err(|error| format!("failed to load SSH key {}: {error}", key_path.display()))?;
    let key = Arc::new(private_key);
    let auth_key = PrivateKeyWithHashAlg::new(
        Arc::clone(&key),
        rsa_hash_for_algorithm(key.algorithm(), preferred_hash),
    );
    let accepted = handle
        .authenticate_publickey(username.to_string(), auth_key)
        .await
        .map_err(|error| {
            format!(
                "public key authentication failed with {}: {error}",
                key_path.display()
            )
        })?
        .success();
    if accepted {
        debug!(
            username_hash = %iris_core_domain::observability::path_hash(username),
            key_path_hash = %iris_core_domain::observability::stable_hash(key_path.as_os_str().as_encoded_bytes()),
            "sftp.auth_public_key_success"
        );
    }
    Ok(accepted)
}

pub(super) fn key_passphrase(options: &SftpConnectionOptions) -> Option<&str> {
    (!options.password.is_empty()).then_some(options.password.as_str())
}

async fn authenticate_with_identity_file(
    handle: &mut SshHandle,
    username: &str,
    options: &SftpConnectionOptions,
) -> Result<(), String> {
    let key_path = Path::new(options.identity_file.trim());
    if options.identity_file.trim().is_empty() {
        return Err("identity file is not configured".into());
    }

    let preferred_hash = preferred_rsa_hash(handle).await?;
    if try_private_key(
        handle,
        username,
        key_path,
        key_passphrase(options),
        preferred_hash,
    )
    .await?
    {
        return Ok(());
    }

    Err(format!(
        "identity-file authentication failed for {} with {}",
        username,
        key_path.display()
    ))
}

async fn authenticate_with_password(
    handle: &mut SshHandle,
    username: &str,
    options: &SftpConnectionOptions,
) -> Result<(), String> {
    if options.password.is_empty() {
        return Err("SSH password is not configured".into());
    }

    let result = handle
        .authenticate_password(username.to_string(), options.password.clone())
        .await
        .map_err(|error| format!("password authentication failed: {error}"))?;
    if result.success() {
        debug!(
            username_hash = %iris_core_domain::observability::path_hash(username),
            "sftp.auth_password_success"
        );
        return Ok(());
    }

    Err(format!("password authentication failed for {}", username))
}

async fn preferred_rsa_hash(handle: &SshHandle) -> Result<Option<HashAlg>, String> {
    handle
        .best_supported_rsa_hash()
        .await
        .map(|best| best.unwrap_or(Some(HashAlg::Sha512)))
        .map_err(|error| format!("failed to inspect SSH server signature algorithms: {error}"))
}

fn rsa_hash_for_algorithm(algorithm: Algorithm, preferred: Option<HashAlg>) -> Option<HashAlg> {
    if algorithm.is_rsa() {
        preferred.or(Some(HashAlg::Sha512))
    } else {
        None
    }
}

pub(super) fn default_private_key_paths() -> Vec<PathBuf> {
    default_private_key_paths_with(None)
}

fn default_private_key_paths_with(home_override: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home_dir_with(home_override) else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    DEFAULT_KEY_CANDIDATES
        .iter()
        .map(|name| ssh_dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

fn home_dir_with(home_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = home_override {
        return Some(path.to_path_buf());
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE")?;
            let path = std::env::var_os("HOMEPATH")?;
            let mut joined = PathBuf::from(drive);
            joined.push(path);
            Some(joined)
        })
}
