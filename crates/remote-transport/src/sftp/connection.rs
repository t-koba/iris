//! SSH connection and authentication for SFTP.
//!
//! Owns [`SftpConnectionOptions`], known-hosts checking, SSH/SFTP connection
//! setup and authentication helpers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{self, Algorithm, HashAlg};
use russh::{Channel, ChannelOpenFailure, ChannelStream};
use tracing::debug;

use crate::{RemoteTransportMapping, SshAuthKind, SSH_AGENT_UNSUPPORTED_MESSAGE};

pub(super) const KEEPALIVE_SECS: u64 = 30;

pub(super) const DEFAULT_KEY_CANDIDATES: [&str; 2] = ["id_ed25519", "id_ecdsa"];

pub(super) type SshHandle = client::Handle<KnownHostsHandler>;

/// SSH connection settings for SFTP, independent of a local mount or remote base path.
#[derive(Clone, PartialEq)]
pub struct SftpConnectionOptions {
    /// Total wait for SSH login and SFTP initialization.
    pub setup_timeout: Duration,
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
            setup_timeout: Self::DEFAULT_SETUP_TIMEOUT,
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
    pub const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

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

pub(super) fn ssh_client_config() -> client::Config {
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(KEEPALIVE_SECS));
    // During key exchange russh cannot observe the last handle being
    // dropped. Bound a silent session even after setup was canceled.
    config.inactivity_timeout = Some(Duration::from_secs(
        KEEPALIVE_SECS * (config.keepalive_max as u64 + 1),
    ));
    config.nodelay = true;
    // Largest inbound channel frame accepted without a russh diagnostic.
    // One SFTP message may span multiple frames in either direction.
    config.maximum_packet_size = u32::from(u16::MAX);
    // Match the SFTP in-flight budget so the server is not flow-limited
    // below the pipelining the transfer layer keeps outstanding.
    config.window_size = 16 * 1024 * 1024;
    // Keep the library's supported set and fallback order. On CPUs with
    // AES-GCM acceleration, negotiate it first for bulk transfers.
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    let accelerated =
        std::is_x86_feature_detected!("aes") && std::is_x86_feature_detected!("pclmulqdq");
    #[cfg(target_arch = "aarch64")]
    let accelerated = std::arch::is_aarch64_feature_detected!("aes");
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
    let accelerated = false;
    if accelerated {
        config
            .preferred
            .cipher
            .to_mut()
            .sort_by_key(|cipher| *cipher != russh::cipher::AES_256_GCM);
    }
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
