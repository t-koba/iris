#[cfg(test)]
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use russh::client;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{self, Algorithm, HashAlg};
use russh::ChannelStream;
use russh_sftp::client::{RawSftpSession, SftpSession};
use russh_sftp::protocol::{FileAttributes, Name, OpenFlags, Packet, StatusCode, VERSION};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::runtime::Handle as RuntimeHandle;
use tokio::task::JoinSet;
use tracing::debug;

use crate::{RemoteTransportMapping, SshAuthKind, SSH_AGENT_UNSUPPORTED_MESSAGE};

mod adapter;
pub use adapter::SftpAdapter;

pub use russh_sftp::client::error::Error as SftpError;
pub use russh_sftp::protocol::{FileAttributes as SftpMetadata, StatusCode as SftpStatusCode};

const KEEPALIVE_SECS: u64 = 30;
// SFTP v3 recommends support for packets carrying 32 KiB reads/writes.
const SFTP_READ_CHUNK_BYTES: usize = 32 * 1024;
const SFTP_POOL_IDLE_TTL: Duration = Duration::from_secs(120);
const SFTP_POOL_MAX_IDLE_PER_KEY: usize = 2;
const SFTP_PIPELINE_CHUNK_BYTES: usize = 240 * 1024;
pub const DEFAULT_SFTP_PIPELINE_DEPTH: usize = 8;
pub const MAX_SFTP_PIPELINE_DEPTH: usize = 16;
const DEFAULT_KEY_CANDIDATES: [&str; 2] = ["id_ed25519", "id_ecdsa"];

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type SshHandle = client::Handle<KnownHostsHandler>;

/// SSH connection settings for SFTP, independent of a local mount or remote base path.
#[derive(Clone)]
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
    fn validate(&self) -> Result<(), String> {
        self.validate_on(cfg!(unix) || cfg!(windows))
    }

    /// Test hook for [`SftpConnectionOptions::validate`]: `agent_supported`
    /// stands in for `cfg!(unix) || cfg!(windows)` so tests can exercise the
    /// unsupported-agent branch on any host.
    /// Saved settings are never rewritten here; this only fails the connection attempt.
    fn validate_on(&self, agent_supported: bool) -> Result<(), String> {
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

    fn resolved_username(&self) -> Result<String, String> {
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

/// Reusable read-only SFTP connection. Cursors and readers keep it alive independently.
#[derive(Clone)]
pub struct SftpClient(Arc<SftpReadSession>);

fn validate_sftp_path(path: &str) -> Result<(), SftpError> {
    if path.contains('\0') || path.contains('\u{FFFD}') {
        return Err(SftpError::UnexpectedBehavior(
            "SFTP path contains an unsupported NUL or U+FFFD character".into(),
        ));
    }
    Ok(())
}

struct SftpReadSession {
    raw: RawSftpSession,
    _ssh: Option<SshHandle>,
    runtime: RuntimeHandle,
}

impl SftpClient {
    /// Authenticate and open one SFTP subsystem, using the same known_hosts check as transfers.
    pub async fn connect(options: &SftpConnectionOptions) -> Result<Self, String> {
        Self::connect_with_paths(options, None, None).await
    }

    /// Private test seam sharing the exact production connection path.
    /// `None` preserves production defaults (standard known_hosts and `~/.ssh`
    /// lookup); tests inject isolated synthetic paths.
    async fn connect_with_paths(
        options: &SftpConnectionOptions,
        known_hosts_path: Option<&Path>,
        home_override: Option<&Path>,
    ) -> Result<Self, String> {
        options.validate()?;
        let ssh = connect_ssh_with(
            options,
            &options.resolved_username()?,
            known_hosts_path,
            home_override,
        )
        .await?;
        let stream = open_sftp_channel(&ssh).await?;
        Self::init(stream, Some(ssh))
            .await
            .map_err(|error| format!("failed to initialize SFTP session: {error}"))
    }

    async fn init(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        ssh: Option<SshHandle>,
    ) -> Result<Self, SftpError> {
        let raw = RawSftpSession::new(stream);
        let version = raw.init().await?.version;
        if version != VERSION {
            return Err(SftpError::UnexpectedBehavior(format!(
                "unsupported SFTP version {version}"
            )));
        }
        raw.set_timeout(KEEPALIVE_SECS);
        Ok(Self(Arc::new(SftpReadSession {
            raw,
            _ssh: ssh,
            runtime: RuntimeHandle::current(),
        })))
    }

    /// Resolve a path on the server (including symbolic links).
    pub async fn canonicalize(&self, path: &str) -> Result<String, SftpError> {
        validate_sftp_path(path)?;
        let mut files = self.0.raw.realpath(path).await?.files.into_iter();
        let file = match (files.next(), files.next()) {
            (Some(file), None) => file,
            _ => return Err(SftpError::UnexpectedPacket),
        };
        validate_sftp_path(&file.filename)?;
        Ok(file.filename)
    }

    /// Fetch metadata, following the final symbolic link.
    pub async fn stat(&self, path: &str) -> Result<SftpMetadata, SftpError> {
        validate_sftp_path(path)?;
        Ok(self.0.raw.stat(path).await?.attrs)
    }

    /// Fetch metadata without following a symbolic link in the final path component.
    pub async fn lstat(&self, path: &str) -> Result<SftpMetadata, SftpError> {
        validate_sftp_path(path)?;
        Ok(self.0.raw.lstat(path).await?.attrs)
    }

    /// Open an opaque cursor. No directory entries are fetched until `next_page`.
    pub async fn open_dir(&self, path: &str) -> Result<SftpDirCursor, SftpError> {
        validate_sftp_path(path)?;
        Ok(SftpDirCursor {
            handle: self.open_handle(path, true).await?,
            pending: None,
            entries: Default::default(),
        })
    }

    /// Read at most `length` bytes starting at `offset`, stopping early at server EOF.
    /// `None` reads until EOF. The reader issues bounded requests and closes its
    /// handle best-effort at end of stream or on drop.
    pub async fn open_read(
        &self,
        path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<impl AsyncRead + Unpin + Send + 'static, SftpError> {
        validate_sftp_path(path)?;
        Ok(SftpReader {
            handle: Some(self.open_handle(path, false).await?),
            offset,
            remaining: length,
            pending: None,
            buffer: Cursor::default(),
        })
    }

    // Keep awaiting OPEN after caller cancellation so a late handle is still closed.
    async fn open_handle(&self, path: &str, directory: bool) -> Result<SftpReadHandle, SftpError> {
        let session = Arc::clone(&self.0);
        let path = path.to_owned();
        self.0
            .runtime
            .spawn(async move {
                let reply = if directory {
                    session.raw.opendir(path).await?
                } else {
                    session
                        .raw
                        .open(path, OpenFlags::READ, FileAttributes::empty())
                        .await?
                };
                Ok(SftpReadHandle {
                    id: Some(reply.handle),
                    session,
                })
            })
            .await
            .map_err(|error| SftpError::UnexpectedBehavior(error.to_string()))?
    }
}

struct SftpReadHandle {
    id: Option<String>,
    session: Arc<SftpReadSession>,
}

impl SftpReadHandle {
    async fn close(&mut self) -> Result<(), SftpError> {
        if let Some(id) = self.id.take() {
            // raw.close sends before awaiting its reply. Do not retry an
            // uncertain close: the server may already have reused the ID.
            self.session.raw.close(id).await?;
        }
        Ok(())
    }
}

impl Drop for SftpReadHandle {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let session = Arc::clone(&self.session);
            self.session.runtime.spawn(async move {
                let _ = session.raw.close(id).await;
            });
        }
    }
}

/// A child name and the attributes supplied by READDIR, without a following STAT.
///
/// `russh-sftp` decodes invalid UTF-8 filename bytes with replacement characters. Any name
/// containing U+FFFD is ambiguous and must not be used to address the server; [`SftpClient`]
/// rejects paths containing it. The higher-level [`SftpAdapter`] exposes such entries only
/// as inaccessible.
#[derive(Debug)]
pub struct SftpDirEntry {
    pub name: String,
    pub metadata: SftpMetadata,
}

/// Owns one server directory handle and at most one bounded SFTP reply.
/// Dropping the cursor schedules a best-effort CLOSE.
pub struct SftpDirCursor {
    handle: SftpReadHandle,
    pending: Option<BoxFuture<'static, Result<Name, SftpError>>>,
    entries: std::vec::IntoIter<russh_sftp::protocol::File>,
}

impl SftpDirCursor {
    /// Return up to `limit` children (possibly fewer), in server order, excluding `.` and `..`.
    /// `None` indicates EOF. A canceled call can be resumed on this cursor
    /// without losing the in-flight READDIR reply.
    pub async fn next_page(
        &mut self,
        limit: NonZeroUsize,
    ) -> Result<Option<Vec<SftpDirEntry>>, SftpError> {
        while let Some(id) = &self.handle.id {
            let page: Vec<_> = self
                .entries
                .by_ref()
                .filter(|entry| !matches!(entry.filename.as_str(), "." | ".."))
                .take(limit.get())
                .map(|entry| SftpDirEntry {
                    name: entry.filename,
                    metadata: entry.attrs,
                })
                .collect();
            if !page.is_empty() {
                return Ok(Some(page));
            }

            self.entries = Default::default(); // Release the drained reply before fetching another.
            let request = self.pending.get_or_insert_with(|| {
                let session = Arc::clone(&self.handle.session);
                let id = id.clone();
                Box::pin(async move { session.raw.readdir(id).await })
            });
            let reply = request.await;
            self.pending = None;
            match reply {
                Ok(reply) if !reply.files.is_empty() => self.entries = reply.files.into_iter(),
                result => {
                    // Also close on error: a failed READDIR may have already advanced the cursor.
                    let close = self.handle.close().await;
                    return match result {
                        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                            close.map(|()| None)
                        }
                        Err(error) => Err(error),
                        Ok(_) => Err(SftpError::UnexpectedPacket),
                    };
                }
            }
        }
        Ok(None)
    }

    /// Close immediately without reading remaining pages; report the server's close result.
    pub async fn close(mut self) -> Result<(), SftpError> {
        self.handle.close().await
    }
}

struct SftpReader {
    handle: Option<SftpReadHandle>,
    offset: u64,
    remaining: Option<u64>,
    pending: Option<BoxFuture<'static, Result<Vec<u8>, SftpError>>>,
    buffer: Cursor<Vec<u8>>,
}

impl AsyncRead for SftpReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.remaining == Some(0) {
            this.handle.take();
        }
        let Some(handle) = &this.handle else {
            return Poll::Ready(Ok(()));
        };

        if this.buffer.position() as usize == this.buffer.get_ref().len() {
            let request = this.pending.get_or_insert_with(|| {
                let length =
                    (SFTP_READ_CHUNK_BYTES as u64).min(this.remaining.unwrap_or(u64::MAX)) as u32;
                let session = Arc::clone(&handle.session);
                let Some(id) = handle.id.clone() else {
                    return Box::pin(async {
                        Err(SftpError::UnexpectedBehavior(
                            "SFTP read handle is closed".to_owned(),
                        ))
                    });
                };
                let offset = this.offset;
                Box::pin(async move {
                    match session.raw.read(id, offset, length).await {
                        Ok(data) if !data.data.is_empty() && data.data.len() <= length as usize => {
                            Ok(data.data)
                        }
                        Ok(_) => Err(SftpError::UnexpectedPacket),
                        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                            Ok(Vec::new())
                        }
                        Err(error) => Err(error),
                    }
                })
            });
            let reply = ready!(request.as_mut().poll(cx));
            this.pending = None;
            let data = reply?;
            if data.is_empty() {
                this.handle.take();
                return Poll::Ready(Ok(()));
            }
            this.buffer = Cursor::new(data);
        }

        // The caller may offer a smaller buffer after a pending poll.
        let pos = this.buffer.position() as usize;
        let data = &this.buffer.get_ref()[pos..];
        let count = data.len().min(buf.remaining());
        this.offset = this.offset.checked_add(count as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "SFTP read offset overflow")
        })?;
        buf.put_slice(&data[..count]);
        if count == data.len() {
            this.buffer = Cursor::default();
        } else {
            this.buffer.set_position((pos + count) as u64);
        }
        if let Some(remaining) = &mut this.remaining {
            *remaining -= count as u64;
            if *remaining == 0 {
                this.handle.take();
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SftpTransferDirection {
    Upload,
    Download,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SftpTransferEntry {
    pub local_path: PathBuf,
    pub remote_path: String,
    pub is_dir: bool,
}

/// Overwrite-oriented batch transfer. Files are staged individually, not as one
/// atomic directory transaction. Remote replacement requires the server's
/// advertised OpenSSH POSIX-rename extension; standard SFTP rename is used only
/// without replacement. Upload stages stay owner-only during payload writes and
/// through close; final permissions are restored before publication. Existing
/// regular-file rwx bits are preserved, not ownership, ACLs or privilege bits;
/// symlink/non-regular targets are rejected. Lost publication replies are uncertain.
#[derive(Clone, Debug)]
pub struct SftpTransferPlan {
    pub mapping: RemoteTransportMapping,
    pub direction: SftpTransferDirection,
    pub delete_sources: bool,
    pub pipeline_depth: usize,
    pub entries: Vec<SftpTransferEntry>,
}

#[derive(Debug)]
struct KnownHostsHandler {
    host: String,
    port: u16,
    known_hosts_path: Option<PathBuf>,
}

#[derive(Debug)]
struct SftpHandlerError(String);

struct ConnectedSftp {
    #[cfg(not(test))]
    _handle: SshHandle,
    #[cfg(test)]
    _handle: Option<SshHandle>,
    session: SftpSession,
    transfer_session: Arc<SftpTransferSession>,
}

// The batch shortcut requests Overwrite only. Standard SFTP v3 rename cannot
// replace an existing entry; never emulate replacement by unlinking it first.
struct SftpTransferSession {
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
    async fn init(raw: RawSftpSession) -> Result<Arc<Self>, SftpError> {
        let version = raw.init().await?;
        Ok(Arc::new(Self {
            raw,
            posix_rename: version
                .extensions
                .get("posix-rename@openssh.com")
                .is_some_and(|version| version == "1"),
        }))
    }

    async fn publish(&self, staging: &str, destination: &str) -> Result<(), String> {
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

// Ownership begins only after an exclusive OPEN is acknowledged. A lost OPEN
// reply can leave staging data, but must never cause deletion of an unowned path.
struct RemoteStagingFile {
    session: Arc<SftpTransferSession>,
    path: String,
    handle: Option<String>,
    owned: bool,
}

impl RemoteStagingFile {
    // Use the owned handle until CLOSE, then the staging path. No uid/gid or
    // non-portable ACL attributes are copied. These are observed POSIX modes,
    // not protection against concurrent third-party metadata/path changes.
    async fn mode(&self) -> Result<u32, String> {
        let reply = match &self.handle {
            Some(handle) => self.session.fstat(handle).await,
            None => self.session.lstat(&self.path).await,
        }
        .map_err(|error| format!("failed to verify SFTP staging mode: {error}"))?;
        reply
            .attrs
            .permissions
            .map(|mode| mode & 0o7777)
            .ok_or_else(|| "server did not report SFTP staging mode".into())
    }

    async fn set_mode(&self, mode: u32) -> Result<(), String> {
        if self.mode().await? == mode {
            return Ok(());
        }
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(mode);
        match &self.handle {
            Some(handle) => self.session.fsetstat(handle, attrs).await,
            None => self.session.setstat(&self.path, attrs).await,
        }
        .map_err(|error| format!("failed to establish SFTP staging mode: {error}"))?;
        if self.mode().await? != mode {
            return Err("server did not establish the required SFTP staging mode".into());
        }
        Ok(())
    }

    async fn cleanup(&mut self, error: String) -> Result<(), String> {
        // Final-mode restoration may have succeeded even if its reply or the
        // subsequent verification/publication failed. Re-private best-effort
        // before removal so failed cleanup need not leave readable payload.
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(0o600);
        let _ = self.session.setstat(&self.path, attrs).await;
        let cleanup = self.session.remove(self.path.clone()).await;
        self.owned = false;
        match cleanup {
            Ok(_) => Err(error),
            Err(cleanup_error) => Err(format!(
                "{error}; failed to clean SFTP staging file {}: {cleanup_error}",
                self.path
            )),
        }
    }
}

impl Drop for RemoteStagingFile {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        // Cancellation cannot await cleanup. Never publish from this task, and
        // only remove the exclusively created sibling, not the destination.
        let session = Arc::clone(&self.session);
        let path = self.path.clone();
        let handle = self.handle.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(handle) = handle {
                    let _ = session.close(handle).await;
                }
                let mut attrs = FileAttributes::empty();
                attrs.permissions = Some(0o600);
                let _ = session.setstat(&path, attrs).await;
                let _ = session.remove(path).await;
            });
        }
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct SftpPoolKey {
    host: String,
    port: u16,
    username: String,
    auth: &'static str,
    auth_detail: String,
}

struct PooledSftp {
    connected: ConnectedSftp,
    last_used: Instant,
}

#[derive(Default)]
struct SftpPool {
    idle: HashMap<SftpPoolKey, VecDeque<PooledSftp>>,
}

#[derive(Default)]
struct RemoteDirCreateCache {
    attempted: HashSet<String>,
}

// Only entry boundaries are retryable: an in-flight transfer or source deletion
// may have committed remotely even when its acknowledgement was lost.
#[derive(Default)]
struct SftpPlanProgress {
    completed: usize,
    entry_started: bool,
}

impl SftpPlanProgress {
    fn can_retry(&self, reused: bool, error: &str) -> bool {
        reused && !self.entry_started && sftp_error_is_connection_failure(error)
    }
}

struct SftpConnectionLease {
    key: SftpPoolKey,
    connected: Option<ConnectedSftp>,
    reused: bool,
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
}

pub async fn execute_sftp_plan(plan: &SftpTransferPlan) -> Result<(), String> {
    plan.mapping.validate().map_err(|error| error.to_string())?;
    if plan.entries.is_empty() {
        return Ok(());
    }
    debug!(
        mapping_id_hash = %iris_core_domain::observability::path_hash(&plan.mapping.id),
        host_hash = %iris_core_domain::observability::path_hash(&plan.mapping.host),
        entries = plan.entries.len(),
        direction = ?plan.direction,
        delete_sources = plan.delete_sources,
        "sftp.execute_plan"
    );

    let options = SftpConnectionOptions::from(&plan.mapping);
    let mut lease = match test_lease(&options, false) {
        Some(lease) => lease?,
        None => SftpConnectionLease::checkout(&options, &plan.mapping.id).await?,
    };
    let pipeline_depth = normalize_pipeline_depth(plan.pipeline_depth);
    let mut progress = SftpPlanProgress::default();
    let mut result = execute_sftp_entries(
        plan,
        lease.session(),
        lease.transfer_session(),
        pipeline_depth,
        &mut progress,
    )
    .await;
    if result
        .as_ref()
        .is_err_and(|error| progress.can_retry(lease.reused, error))
    {
        lease.close().await;
        lease = match test_lease(&options, true) {
            Some(lease) => lease?,
            None => SftpConnectionLease::fresh(&options, &plan.mapping.id).await?,
        };
        result = execute_sftp_entries(
            plan,
            lease.session(),
            lease.transfer_session(),
            pipeline_depth,
            &mut progress,
        )
        .await;
    }
    if result.is_ok() {
        lease.return_to_pool();
    } else {
        lease.close().await;
    }

    result
}

fn sftp_error_is_connection_failure(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "connection closed",
        "connection reset",
        "broken pipe",
        "unexpected eof",
        "timed out",
        "timeout",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

fn normalize_pipeline_depth(requested: usize) -> usize {
    requested.clamp(DEFAULT_SFTP_PIPELINE_DEPTH, MAX_SFTP_PIPELINE_DEPTH)
}

async fn connect_ssh(options: &SftpConnectionOptions, username: &str) -> Result<SshHandle, String> {
    connect_ssh_with(options, username, None, None).await
}

async fn connect_ssh_with(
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

async fn open_sftp_channel(handle: &SshHandle) -> Result<ChannelStream<client::Msg>, String> {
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

fn ssh_client_config() -> client::Config {
    client::Config {
        keepalive_interval: Some(Duration::from_secs(KEEPALIVE_SECS)),
        nodelay: true,
        window_size: 2 * 1024 * 1024,
        maximum_packet_size: SFTP_PIPELINE_CHUNK_BYTES as u32,
        ..Default::default()
    }
}

impl SftpConnectionLease {
    async fn checkout(options: &SftpConnectionOptions, mapping_id: &str) -> Result<Self, String> {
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
            });
        }

        Self::fresh(options, mapping_id).await
    }

    async fn fresh(options: &SftpConnectionOptions, mapping_id: &str) -> Result<Self, String> {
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
        })
    }

    fn session(&self) -> &SftpSession {
        &self
            .connected
            .as_ref()
            .expect("sftp lease must hold a connection")
            .session
    }

    fn transfer_session(&self) -> Arc<SftpTransferSession> {
        Arc::clone(
            &self
                .connected
                .as_ref()
                .expect("sftp lease must hold a connection")
                .transfer_session,
        )
    }

    fn return_to_pool(&mut self) {
        let Some(connected) = self.connected.take() else {
            return;
        };
        let mut pool = sftp_pool()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pool.checkin(self.key.clone(), connected, Instant::now());
    }

    async fn close(&mut self) {
        if let Some(connected) = self.connected.take() {
            let _ = connected.session.close().await;
            let _ = connected.transfer_session.close_session();
        }
    }
}

// Test-only lease provisioning: execute_sftp_plan keeps its own retry
// orchestration; tests replace only the network checkout with memory sessions.
#[cfg(test)]
type TestLeaseFactory =
    Box<dyn Fn(&SftpConnectionOptions, bool) -> Result<SftpConnectionLease, String>>;

#[cfg(test)]
std::thread_local! {
    static TEST_LEASE_FACTORY: RefCell<Option<TestLeaseFactory>> = RefCell::new(None);
}

#[cfg(not(test))]
fn test_lease(
    _options: &SftpConnectionOptions,
    _fresh: bool,
) -> Option<Result<SftpConnectionLease, String>> {
    None
}

#[cfg(test)]
fn test_lease(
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
struct TestLeaseFactoryGuard;

#[cfg(test)]
impl Drop for TestLeaseFactoryGuard {
    fn drop(&mut self) {
        TEST_LEASE_FACTORY.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_test_lease_factory(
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

impl RemoteDirCreateCache {
    fn pending_chain(&mut self, remote_path: &str) -> Vec<String> {
        remote_dir_chain(remote_path)
            .into_iter()
            .filter(|dir| self.attempted.insert(dir.clone()))
            .collect()
    }
}

fn sftp_pool() -> &'static Mutex<SftpPool> {
    static POOL: OnceLock<Mutex<SftpPool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(SftpPool::default()))
}

fn sftp_pool_key(options: &SftpConnectionOptions) -> Result<SftpPoolKey, String> {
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

async fn execute_sftp_entries(
    plan: &SftpTransferPlan,
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    progress: &mut SftpPlanProgress,
) -> Result<(), String> {
    let mut remote_dirs = RemoteDirCreateCache::default();
    for entry in &plan.entries[progress.completed..] {
        // Probe before any entry side effects, so a stale pooled connection can
        // reconnect at a known boundary without replaying earlier move entries.
        session
            .canonicalize(".")
            .await
            .map_err(|error| format!("SFTP entry readiness check failed: {error}"))?;
        progress.entry_started = true;
        match plan.direction {
            SftpTransferDirection::Upload => {
                if entry.is_dir {
                    upload_directory_tree(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.local_path,
                        &entry.remote_path,
                        &mut remote_dirs,
                    )
                    .await?;
                } else {
                    upload_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.local_path,
                        &entry.remote_path,
                        &mut remote_dirs,
                    )
                    .await?;
                }
                if plan.delete_sources {
                    remove_local_path(&entry.local_path).await?;
                }
            }
            SftpTransferDirection::Download => {
                if entry.is_dir {
                    download_directory_tree(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.remote_path,
                        &entry.local_path,
                    )
                    .await?;
                } else {
                    download_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.remote_path,
                        &entry.local_path,
                    )
                    .await?;
                }
                if plan.delete_sources {
                    remove_remote_path(session, &entry.remote_path, entry.is_dir).await?;
                }
            }
        }
        progress.completed += 1;
        progress.entry_started = false;
    }
    Ok(())
}

/// Identity enumeration, signing and authentication shared by every agent
/// transport. Unix connects over `SSH_AUTH_SOCK`; Windows connects to the
/// OpenSSH agent named pipe. Both end up here so key handling stays identical.
#[cfg(any(unix, windows))]
async fn authenticate_with_agent_client<S>(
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
const OPENSSH_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";
/// Bound the library's busy-pipe retry: `connect_named_pipe` polls a busy
/// pipe every 50 ms with no deadline of its own. Production keeps a 5 second
/// bound; tests pass a shorter timeout through the same helper.
#[cfg(windows)]
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Connect to a Windows agent named pipe with an explicit deadline.
/// Private test seam for the timeout; production always passes
/// [`AGENT_CONNECT_TIMEOUT`] with [`OPENSSH_AGENT_PIPE`].
#[cfg(windows)]
async fn connect_agent_named_pipe(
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

fn key_passphrase(options: &SftpConnectionOptions) -> Option<&str> {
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

fn default_private_key_paths() -> Vec<PathBuf> {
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

fn upload_directory_tree<'a>(
    session: &'a SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    local_root: &'a Path,
    remote_root: &'a str,
    remote_dirs: &'a mut RemoteDirCreateCache,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        ensure_remote_dir_all(session, remote_root, remote_dirs).await?;
        let mut stack = vec![(local_root.to_path_buf(), remote_root.to_string())];

        while let Some((local_dir, remote_dir)) = stack.pop() {
            let mut entries = tokio::fs::read_dir(&local_dir).await.map_err(|error| {
                format!("failed to read directory {}: {error}", local_dir.display())
            })?;
            while let Some(entry) = entries.next_entry().await.map_err(|error| {
                format!(
                    "failed to iterate directory {}: {error}",
                    local_dir.display()
                )
            })? {
                let child_local = entry.path();
                let metadata = tokio::fs::metadata(&child_local).await.map_err(|error| {
                    format!(
                        "failed to stat local path {}: {error}",
                        child_local.display()
                    )
                })?;
                let child_name = entry.file_name();
                let child_name = child_name.to_string_lossy();
                let child_remote = join_remote_path(&remote_dir, &child_name);
                if metadata.is_dir() {
                    ensure_remote_dir_all(session, &child_remote, remote_dirs).await?;
                    stack.push((child_local, child_remote));
                } else {
                    upload_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &child_local,
                        &child_remote,
                        remote_dirs,
                    )
                    .await?;
                }
            }
        }

        Ok(())
    })
}

/// Validate a server-supplied directory entry as a single safe local path component.
///
/// SFTP listings are untrusted: parent components and `/` can escape the
/// download root on every supported host. Windows additionally treats `\` as
/// a separator and `:` as drive/alternate-stream syntax; reject those only
/// under Windows semantics so valid Unix filenames retain their full range.
///
/// Names containing U+FFFD are rejected on every host: `russh-sftp` decodes
/// filename bytes with lossy UTF-8, so invalid bytes and a literal U+FFFD are
/// indistinguishable and transfer paths cannot reliably address them.
///
/// A trailing ASCII dot/space is rejected only under Windows semantics: Win32
/// trims those suffixes, so `".. "` aliases `".."`. Unix preserves such names,
/// so they stay accepted there.
fn validate_download_entry_name(name: &str) -> Result<(), String> {
    validate_download_entry_name_on(name, cfg!(windows))
}

/// Test hook for [`validate_download_entry_name`]: `windows` selects the
/// destination platform's path semantics so both rules can be tested on any host.
fn validate_download_entry_name_on(name: &str, windows: bool) -> Result<(), String> {
    if name.is_empty() {
        return Err("entry name is empty".to_string());
    }
    if name == "." || name == ".." {
        return Err(format!("entry name {name:?} is a directory alias"));
    }
    if name.contains('\0') {
        return Err("entry name contains NUL".to_string());
    }
    if name.contains('\u{FFFD}') {
        return Err("entry name contains an unsupported U+FFFD character".to_string());
    }
    if name.contains('/') {
        return Err("entry name contains the SFTP path separator".to_string());
    }
    if windows && name.contains('\\') {
        return Err("entry name contains a Windows path separator".to_string());
    }
    // Windows drive and alternate data stream syntax is meaningful only on
    // Windows; Unix treats colon and backslash as ordinary filename characters.
    if windows && name.contains(':') {
        return Err("entry name contains a Windows drive/ADS separator".to_string());
    }
    // Win32 trims trailing dots/spaces, so `".. "`, `". "` or `"..."` would
    // alias directory aliases or empty names once written on Windows. Reject
    // them there; Unix keeps such distinct names.
    if windows && (name.ends_with('.') || name.ends_with(' ')) {
        return Err("entry name has a trailing dot/space reserved on Windows".to_string());
    }
    // Once the host's separators and rooted spellings have been rejected,
    // every remaining nonempty name is one normal component. Avoid the host
    // parser here so the test hook can faithfully model Unix names on Windows.
    Ok(())
}

/// Directory-capability helpers for recursive downloads.
///
/// The selected root and each descent are addressed relative to held `Dir`
/// handles, and child opens do not follow symlinks/reparse points. This prevents
/// remote-controlled names and link substitutions from redirecting operations
/// through a path. It is not a sandbox against local namespace changes: a
/// handle follows its directory inode if a local actor renames it outside the
/// selected tree, and subsequent writes follow that move.
fn cap_staging_name(prefix: &str) -> io::Result<String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    Ok(format!("{prefix}{:032x}", u128::from_ne_bytes(random)))
}

fn create_local_staging_file(
    dir: &cap_std::fs::Dir,
    prefix: &str,
    mode: u32,
) -> io::Result<(String, cap_std::fs::File)> {
    for _ in 0..8 {
        let name = cap_staging_name(prefix)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        match dir.open_with(&name, &options) {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique local staging name",
    ))
}

/// RAII guard removing an unpublished same-directory staging file. The local
/// file handle must be closed before removal (required on Windows): declare
/// this guard before the file handle so drop order closes the handle first.
struct LocalStagingGuard<'a> {
    dir: &'a cap_std::fs::Dir,
    name: String,
    armed: bool,
}

impl<'a> LocalStagingGuard<'a> {
    fn new(dir: &'a cap_std::fs::Dir, name: String) -> Self {
        Self {
            dir,
            name,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LocalStagingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

fn open_local_directory(path: &Path) -> Result<cap_std::fs::Dir, String> {
    cap_std::fs::Dir::create_ambient_dir_all(path, cap_std::ambient_authority())
        .map_err(|error| format!("failed to create directory {}: {error}", path.display()))?;
    cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
        .map_err(|error| format!("failed to open directory {}: {error}", path.display()))
}

/// Resolve a recursive download's top-level destination as a single no-follow
/// child of its selected local parent, just like every descendant directory.
fn open_local_download_root(path: &Path) -> Result<cap_std::fs::Dir, String> {
    let name = path.file_name().and_then(OsStr::to_str).ok_or_else(|| {
        format!(
            "download destination has no usable final component: {}",
            path.display()
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_dir = open_local_directory(parent)?;
    open_cap_child_dir(&parent_dir, name)
}

/// Create (if missing) and open a single validated child directory relative
/// to its held parent. The no-follow open is atomic with respect to the path
/// lookup, so a concurrent symlink replacement cannot redirect descent.
fn open_cap_child_dir(parent: &cap_std::fs::Dir, name: &str) -> Result<cap_std::fs::Dir, String> {
    match parent.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!("failed to create directory {name:?}: {error}"));
        }
    }
    open_cap_directory_nofollow(parent, name)
}

fn open_cap_directory_nofollow(
    parent: &cap_std::fs::Dir,
    name: &str,
) -> Result<cap_std::fs::Dir, String> {
    let parent_file = parent
        .try_clone()
        .map_err(|error| format!("failed to clone local directory capability: {error}"))?
        .into_std_file();
    let child =
        cap_primitives::fs::open_dir_nofollow(&parent_file, Path::new(name)).map_err(|error| {
            format!("failed to open local directory {name:?} without following symlinks: {error}")
        })?;
    Ok(cap_std::fs::Dir::from_std_file(child))
}

/// Unix permission selection without following a symlink: an existing regular
/// file contributes its rwx bits; otherwise an empty `0666` relative probe
/// lets the filesystem apply umask/directory defaults. Payload staging stays
/// private throughout transfer, and the probe is removed on every exit path.
#[cfg(unix)]
fn download_permissions_in_dir(
    dir: &cap_std::fs::Dir,
    name: &OsStr,
) -> std::io::Result<cap_std::fs::Permissions> {
    use cap_std::fs::PermissionsExt;

    match dir.symlink_metadata(name) {
        Ok(metadata) if metadata.is_file() => {
            return Ok(cap_std::fs::Permissions::from_mode(
                metadata.permissions().mode() & 0o777,
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let (probe_name, probe_handle) = create_local_staging_file(dir, ".iris-sftp-mode-", 0o666)?;
    let mut probe_guard = LocalStagingGuard::new(dir, probe_name.clone());
    let probe = probe_handle;
    let permissions = probe.metadata()?.permissions();
    drop(probe);
    dir.remove_file(&probe_name)?;
    probe_guard.disarm();
    Ok(permissions)
}

#[allow(clippy::too_many_arguments)]
async fn pipelined_download_to_dir(
    session: Arc<SftpTransferSession>,
    remote_path: &str,
    parent_dir: &cap_std::fs::Dir,
    file_name: &OsStr,
    file_size: u64,
    pipeline_depth: usize,
) -> Result<(), String> {
    let (staging_name, cap_file) = create_local_staging_file(parent_dir, ".iris-sftp-", 0o600)
        .map_err(|error| format!("failed to create local staging file: {error}"))?;
    // Guard declared before the Tokio handle so cancellation/error drops the
    // handle first (Windows cannot remove an open file) and then removes the
    // unpublished staging sibling. Successful publication disarms the guard.
    let mut staging_guard = LocalStagingGuard::new(parent_dir, staging_name.clone());
    let mut local_file = tokio::fs::File::from_std(cap_file.into_std());
    let handle = session
        .open(
            remote_path.to_string(),
            OpenFlags::READ,
            FileAttributes::empty(),
        )
        .await
        .map_err(|error| format!("failed to open remote file {remote_path}: {error}"))?
        .handle;

    let transfer_result = async {
        local_file.set_len(file_size).await.map_err(|error| {
            format!("failed to size local staging file {staging_name:?}: {error}")
        })?;
        let mut reads = JoinSet::new();
        let mut request_offset = 0u64;
        let mut write_offset = 0u64;
        let mut completed_chunks = BTreeMap::<u64, Vec<u8>>::new();

        while request_offset < file_size || !reads.is_empty() {
            while reads.len() + completed_chunks.len() < pipeline_depth
                && request_offset < file_size
            {
                let remaining = file_size - request_offset;
                let length = remaining.min(SFTP_PIPELINE_CHUNK_BYTES as u64) as usize;
                let chunk_offset = request_offset;
                request_offset += length as u64;
                let request_session = Arc::clone(&session);
                let request_handle = handle.clone();
                reads.spawn(async move {
                    read_sftp_range(request_session, request_handle, chunk_offset, length)
                        .await
                        .map(|data| (chunk_offset, data))
                });
            }

            let Some(completed) = reads.join_next().await else {
                break;
            };
            let (chunk_offset, data) = match completed {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(error)) => {
                    reads.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    reads.abort_all();
                    return Err(format!("SFTP read task failed: {error}"));
                }
            };
            completed_chunks.insert(chunk_offset, data);

            while let Some(data) = completed_chunks.remove(&write_offset) {
                local_file.write_all(&data).await.map_err(|error| {
                    format!("failed to write local staging file {staging_name:?} at offset {write_offset}: {error}")
                })?;
                write_offset += data.len() as u64;
            }
        }

        if write_offset != file_size {
            return Err(format!(
                "SFTP download ended at {write_offset} bytes, expected {file_size}"
            ));
        }
        local_file.flush().await.map_err(|error| {
            format!("failed to flush local staging file {staging_name:?}: {error}")
        })?;
        Ok(())
    }
    .await;

    let result = close_raw_file(
        &session,
        handle,
        transfer_result,
        &format!("remote file {remote_path}"),
    )
    .await;
    // Finish Tokio's pending filesystem operations and close the local handle
    // before installation (also required on Windows).
    let local_file = cap_std::fs::File::from_std(local_file.into_std().await);
    result?;
    #[cfg(unix)]
    {
        let permissions = download_permissions_in_dir(parent_dir, file_name)
            .and_then(|permissions| local_file.set_permissions(permissions));
        permissions.map_err(|error| {
            format!(
                "failed to set download permissions for {}: {error}",
                file_name.to_string_lossy()
            )
        })?;
    }
    drop(local_file);
    parent_dir
        .rename(&staging_name, parent_dir, file_name)
        .map_err(|error| format!("failed to publish local file {file_name:?}: {error}"))?;
    staging_guard.disarm();
    Ok(())
}

fn download_directory_tree<'a>(
    session: &'a SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    remote_root: &'a str,
    local_root: &'a Path,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        let root_dir = open_local_download_root(local_root)?;
        let mut stack = vec![(remote_root.to_string(), root_dir)];

        while let Some((remote_dir, local_dir)) = stack.pop() {
            let entries = session
                .read_dir(remote_dir.clone())
                .await
                .map_err(|error| {
                    format!("failed to list remote directory {remote_dir}: {error}")
                })?;
            for entry in entries {
                let child_name = entry.file_name();
                validate_download_entry_name(&child_name).map_err(|reason| {
                    format!(
                        "refusing unsafe remote directory entry {child_name:?} in {remote_dir}: {reason}"
                    )
                })?;
                let child_remote = join_remote_path(&remote_dir, &child_name);
                if entry.metadata().is_dir() {
                    let child_dir = open_cap_child_dir(&local_dir, &child_name)?;
                    stack.push((child_remote, child_dir));
                } else {
                    let size = session
                        .metadata(child_remote.clone())
                        .await
                        .map_err(|error| {
                            format!("failed to stat remote file {child_remote}: {error}")
                        })?
                        .size
                        .ok_or_else(|| {
                            format!("remote file size is unavailable for {child_remote}")
                        })?;
                    pipelined_download_to_dir(
                        Arc::clone(&transfer_session),
                        &child_remote,
                        &local_dir,
                        OsStr::new(&child_name),
                        size,
                        pipeline_depth,
                    )
                    .await?;
                }
            }
        }

        Ok(())
    })
}

async fn upload_file(
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    local_path: &Path,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    ensure_remote_parent(session, remote_path, remote_dirs).await?;
    pipelined_upload(transfer_session, local_path, remote_path, pipeline_depth).await
}

async fn download_file(
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    remote_path: &str,
    local_path: &Path,
) -> Result<(), String> {
    let size = session
        .metadata(remote_path.to_string())
        .await
        .map_err(|error| format!("failed to stat remote file {remote_path}: {error}"))?
        .size
        .ok_or_else(|| format!("remote file size is unavailable for {remote_path}"))?;
    pipelined_download(
        transfer_session,
        remote_path,
        local_path,
        size,
        pipeline_depth,
    )
    .await
}

// SFTP v3 permissions contain the POSIX type and mode. Use LSTAT: following a
// symlink would select permissions from an inode that rename does not replace.
async fn upload_mode(session: &SftpTransferSession, path: &str) -> Result<Option<u32>, String> {
    match session.lstat(path).await {
        Ok(reply) => match reply.attrs.permissions {
            // These masks are defined by the SFTP v3 POSIX mode format.
            Some(mode) if mode & 0o170000 == 0o100000 => Ok(Some(mode & 0o777)),
            _ => Err(format!(
                "cannot safely replace remote file {path}: LSTAT must report a regular file and its mode; symlinks and non-regular targets are not replaced"
            )),
        },
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(error) => Err(format!("failed to lstat remote destination {path}: {error}")),
    }
}

async fn pipelined_upload(
    session: Arc<SftpTransferSession>,
    local_path: &Path,
    remote_path: &str,
    pipeline_depth: usize,
) -> Result<(), String> {
    let mut local_file = tokio::fs::File::open(local_path).await.map_err(|error| {
        format!(
            "failed to open local file {}: {error}",
            local_path.display()
        )
    })?;
    let metadata = local_file.metadata().await.map_err(|error| {
        format!(
            "failed to stat local file {}: {error}",
            local_path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!("not a local file: {}", local_path.display()));
    }
    let mode = upload_mode(&session, remote_path).await?;
    let mut attrs = FileAttributes::empty();
    // New files need the ordinary server-created mode captured from the empty
    // stage. Existing targets can request private creation immediately. OPEN
    // attributes are not trusted: privacy is verified before any payload.
    attrs.permissions = mode.map(|_| 0o600);
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| format!("failed to name SFTP staging file: {error}"))?;
    let staging_path = join_remote_path(
        &remote_parent(remote_path).unwrap_or_default(),
        &format!(".iris-sftp-{:032x}", u128::from_ne_bytes(random)),
    );
    let handle = session
        .open(
            staging_path.clone(),
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            attrs,
        )
        .await
        .map_err(|error| {
            format!(
                "failed to exclusively create SFTP staging file {staging_path}: {error}; \
             a lost acknowledgement may leave staging data"
            )
        })?
        .handle;
    let mut staging = RemoteStagingFile {
        session: Arc::clone(&session),
        path: staging_path,
        handle: Some(handle.clone()),
        owned: true,
    };

    let transfer_result = async {
        let final_mode = match mode {
            Some(mode) => mode,
            None => staging.mode().await? & 0o777,
        };
        staging.set_mode(0o600).await?;
        let mut writes = JoinSet::new();
        let mut next_offset = 0u64;
        let mut reached_eof = false;

        loop {
            while writes.len() < pipeline_depth && !reached_eof {
                let mut data = vec![0; SFTP_PIPELINE_CHUNK_BYTES];
                let read = local_file.read(&mut data).await.map_err(|error| {
                    format!(
                        "failed to read local file {}: {error}",
                        local_path.display()
                    )
                })?;
                if read == 0 {
                    reached_eof = true;
                    break;
                }
                data.truncate(read);
                let request_offset = next_offset;
                next_offset = next_offset.saturating_add(read as u64);
                let request_session = Arc::clone(&session);
                let request_handle = handle.clone();
                writes.spawn(async move {
                    request_session
                        .write(request_handle, request_offset, data)
                        .await
                        .map(|_| ())
                        .map_err(|error| {
                            format!("SFTP write failed at offset {request_offset}: {error}")
                        })
                });
            }

            let Some(completed) = writes.join_next().await else {
                break;
            };
            match completed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    writes.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    writes.abort_all();
                    return Err(format!("SFTP write task failed: {error}"));
                }
            }
        }
        if staging.mode().await? != 0o600 {
            return Err("SFTP staging mode changed during payload writes".into());
        }
        Ok(final_mode)
    }
    .await;

    let close_result = close_raw_file(
        &session,
        handle,
        transfer_result.as_ref().map(|_| ()).map_err(Clone::clone),
        &format!("SFTP staging file {}", staging.path),
    )
    .await;
    staging.handle = None;
    let result = async {
        close_result?;
        // Only a successful CLOSE permits broadening the private stage. Restore
        // and verify the final mode on the path, then immediately publish.
        staging.set_mode(transfer_result?).await?;
        session.publish(&staging.path, remote_path).await
    }
    .await;
    match result {
        Ok(()) => {
            staging.owned = false;
            Ok(())
        }
        Err(error) => staging.cleanup(error).await,
    }
}

async fn pipelined_download(
    session: Arc<SftpTransferSession>,
    remote_path: &str,
    local_path: &Path,
    file_size: u64,
    pipeline_depth: usize,
) -> Result<(), String> {
    let parent = local_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = local_path.file_name().ok_or_else(|| {
        format!(
            "local destination has no file name: {}",
            local_path.display()
        )
    })?;
    let parent_dir = open_local_directory(parent)?;
    pipelined_download_to_dir(
        session,
        remote_path,
        &parent_dir,
        file_name,
        file_size,
        pipeline_depth,
    )
    .await
}

async fn read_sftp_range(
    session: Arc<SftpTransferSession>,
    handle: String,
    offset: u64,
    length: usize,
) -> Result<Vec<u8>, String> {
    let mut data = Vec::with_capacity(length);
    while data.len() < length {
        let read_offset = offset + data.len() as u64;
        let remaining = length - data.len();
        let response = session
            .read(handle.clone(), read_offset, remaining as u32)
            .await
            .map_err(|error| format!("SFTP read failed at offset {read_offset}: {error}"))?;
        if response.data.is_empty() {
            return Err(format!(
                "SFTP read returned no data at offset {read_offset}"
            ));
        }
        if response.data.len() > remaining {
            return Err(format!(
                "SFTP read returned {} bytes for a {remaining}-byte request at offset {read_offset}",
                response.data.len()
            ));
        }
        data.extend_from_slice(&response.data);
    }
    Ok(data)
}

async fn close_raw_file(
    session: &RawSftpSession,
    handle: String,
    transfer_result: Result<(), String>,
    description: &str,
) -> Result<(), String> {
    let close_result = session
        .close(handle)
        .await
        .map(|_| ())
        .map_err(|error| format!("failed to close {description}: {error}"));
    match (transfer_result, close_result) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close_error)) => Err(format!("{error}; {close_error}")),
    }
}

async fn ensure_remote_parent(
    session: &SftpSession,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    if let Some(parent) = remote_parent(remote_path) {
        ensure_remote_dir_all(session, &parent, remote_dirs).await?;
    }
    Ok(())
}

async fn ensure_remote_dir_all(
    session: &SftpSession,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    for current in remote_dirs.pending_chain(remote_path) {
        match session.create_dir(current.clone()).await {
            Ok(()) => {}
            Err(SftpError::Status(status)) if status.status_code == StatusCode::Failure => {
                let metadata = session.metadata(current.clone()).await.map_err(|error| {
                    format!("failed to confirm remote directory {current}: {error}")
                })?;
                if !metadata.is_dir() {
                    return Err(format!(
                        "remote path exists but is not a directory: {current}"
                    ));
                }
            }
            Err(error) => {
                return Err(format!(
                    "failed to create remote directory {current}: {error}"
                ));
            }
        }
    }

    Ok(())
}

fn remote_dir_chain(remote_path: &str) -> Vec<String> {
    let normalized = remote_path.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Vec::new();
    }

    let mut dirs = Vec::new();
    let mut current = if normalized.starts_with('/') {
        "/".to_string()
    } else {
        String::new()
    };
    for segment in normalized.split('/').filter(|segment| !segment.is_empty()) {
        current = join_remote_path(&current, segment);
        dirs.push(current.clone());
    }
    dirs
}

fn remove_remote_path<'a>(
    session: &'a SftpSession,
    remote_path: &'a str,
    is_dir: bool,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        if !is_dir {
            session
                .remove_file(remote_path.to_string())
                .await
                .map_err(|error| format!("failed to remove remote file {remote_path}: {error}"))?;
            return Ok(());
        }

        let mut stack = vec![(remote_path.to_string(), false)];
        while let Some((path, visited)) = stack.pop() {
            if visited {
                session.remove_dir(path.clone()).await.map_err(|error| {
                    format!("failed to remove remote directory {path}: {error}")
                })?;
                continue;
            }

            stack.push((path.clone(), true));
            let entries = session
                .read_dir(path.clone())
                .await
                .map_err(|error| format!("failed to list remote directory {path}: {error}"))?;
            for entry in entries {
                let child_name = entry.file_name();
                if child_name == "." || child_name == ".." {
                    continue;
                }
                let child_path = join_remote_path(&path, &child_name);
                if entry.metadata().is_dir() {
                    stack.push((child_path, false));
                } else {
                    session
                        .remove_file(child_path.clone())
                        .await
                        .map_err(|error| {
                            format!("failed to remove remote file {child_path}: {error}")
                        })?;
                }
            }
        }

        Ok(())
    })
}

async fn remove_local_path(path: &Path) -> Result<(), String> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| format!("failed to stat source path {}: {error}", path.display()))?;
    if metadata.is_dir() {
        tokio::fs::remove_dir_all(path).await.map_err(|error| {
            format!(
                "failed to remove source directory {}: {error}",
                path.display()
            )
        })
    } else {
        tokio::fs::remove_file(path)
            .await
            .map_err(|error| format!("failed to remove source file {}: {error}", path.display()))
    }
}

fn remote_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/".into())
    } else {
        Some(trimmed[..idx].to_string())
    }
}

fn join_remote_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        return segment.to_string();
    }
    if base == "/" {
        return format!("/{}", segment);
    }
    format!("{}/{}", base.trim_end_matches('/'), segment)
}

#[cfg(test)]
mod tests {
    pub(super) mod read_client;

    use super::*;
    use crate::RemoteTransportKind;
    use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Status, Version};
    use russh_sftp::server::StatusReply;
    use tokio::sync::Mutex as TokioMutex;

    #[test]
    fn default_key_auth_uses_the_configured_passphrase() {
        let passphrase = "synthetic-default-key-passphrase";
        let key = russh::keys::PrivateKey::new(
            russh::keys::ssh_key::private::KeypairData::Ed25519(
                russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[0x5a; 32]),
            ),
            "synthetic-test-key",
        )
        .expect("synthetic private key");
        let encrypted = key
            .encrypt_with(
                russh::keys::ssh_key::Cipher::Aes256Ctr,
                russh::keys::ssh_key::Kdf::Bcrypt {
                    salt: vec![7; 16],
                    rounds: 1,
                },
                0x1234_5678,
                passphrase,
            )
            .expect("encrypt synthetic key");
        let temp = tempfile::tempdir().expect("temporary key directory");
        let path = temp.path().join("id_ed25519");
        encrypted
            .write_openssh_file(&path, russh::keys::ssh_key::LineEnding::LF)
            .expect("write encrypted key");
        let options = SftpConnectionOptions {
            host: "localhost".into(),
            port: 22,
            username: "synthetic-user".into(),
            auth: SshAuthKind::DefaultKey,
            identity_file: String::new(),
            password: passphrase.into(),
        };

        let mut without_passphrase = options.clone();
        without_passphrase.password.clear();
        assert!(russh::keys::load_secret_key(&path, key_passphrase(&without_passphrase)).is_err());
        assert!(russh::keys::load_secret_key(&path, Some("wrong-passphrase")).is_err());
        assert!(russh::keys::load_secret_key(&path, key_passphrase(&options)).is_ok());
        assert!(!format!("{options:?}").contains(passphrase));
    }

    #[test]
    fn default_private_key_candidates_exclude_rsa() {
        assert_eq!(DEFAULT_KEY_CANDIDATES, ["id_ed25519", "id_ecdsa"]);
    }

    #[derive(Default)]
    struct MemoryFaults {
        probes: usize,
        fail_probe_at: Option<usize>,
        closes: usize,
        fail_close_at: Option<usize>,
        fail_publish_reply_for: Option<String>,
        fail_publish: bool,
        fail_remove: bool,
        fail_io: bool,
        pause_io: bool,
        no_posix_rename: bool,
        occupy_staging: bool,
        modes: HashMap<String, Option<u32>>,
        fail_lstat: bool,
        fail_fstat: bool,
        omit_fstat_mode: bool,
        ignore_open_mode: bool,
        create_umask: u32,
        fail_fsetstat: bool,
        ignore_fsetstat: bool,
        mode_changes: usize,
        final_mode_fault: Option<&'static str>,
        path_mode_changes: Vec<u32>,
        closed_modes: Vec<Option<u32>>,
        lstatted: Vec<String>,
        written_modes: Vec<Option<u32>>,
        broaden_mode_on_write: bool,
        listed: HashSet<String>,
        opened: Vec<String>,
        published: Vec<String>,
        removed: Vec<String>,
        injected_names: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct MemorySftpServer {
        files: Arc<TokioMutex<HashMap<String, Vec<u8>>>>,
        faults: Arc<Mutex<MemoryFaults>>,
        io_started: Arc<tokio::sync::Notify>,
        io_resume: Arc<tokio::sync::Notify>,
    }

    fn memory_ok(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        }
    }

    impl MemorySftpServer {
        async fn check_io(&self, offset: u64) -> Result<(), StatusReply> {
            let (pause, fail) = {
                let faults = self.faults.lock().unwrap();
                (faults.pause_io, faults.fail_io)
            };
            if pause {
                self.io_started.notify_one();
                self.io_resume.notified().await;
            }
            if fail && offset >= SFTP_PIPELINE_CHUNK_BYTES as u64 {
                return Err(StatusCode::Failure.with_message("injected transfer failure"));
            }
            Ok(())
        }

        async fn publish(
            &self,
            id: u32,
            old: String,
            new: String,
            replace: bool,
        ) -> Result<Status, StatusReply> {
            if self.faults.lock().unwrap().fail_publish {
                return Err(StatusCode::Failure.with_message("injected rename failure"));
            }
            let mut files = self.files.lock().await;
            if !replace && files.contains_key(&new) {
                return Err(StatusCode::Failure.with_message("destination exists"));
            }
            let data = files.remove(&old).ok_or(StatusCode::NoSuchFile)?;
            files.insert(new.clone(), data);
            let mut faults = self.faults.lock().unwrap();
            let mode = faults.modes.remove(&old).unwrap_or(Some(0o100644));
            faults.modes.insert(new.clone(), mode);
            faults.published.push(new.clone());
            if faults.fail_publish_reply_for.as_deref() == Some(&new) {
                faults.fail_publish_reply_for = None;
                return Err(
                    StatusCode::Failure.with_message("connection reset (injected after rename)")
                );
            }
            Ok(memory_ok(id))
        }
    }

    impl russh_sftp::server::Handler for MemorySftpServer {
        type Error = StatusReply;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported.into()
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            let mut version = Version::new();
            if !self.faults.lock().unwrap().no_posix_rename {
                version
                    .extensions
                    .insert("posix-rename@openssh.com".into(), "1".into());
            }
            Ok(version)
        }

        async fn extended(
            &mut self,
            id: u32,
            request: String,
            data: Vec<u8>,
        ) -> Result<Packet, Self::Error> {
            if request != "posix-rename@openssh.com" {
                return Err(StatusCode::OpUnsupported.into());
            }
            let mut input = data.as_slice();
            let mut paths = Vec::new();
            for _ in 0..2 {
                let length = u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
                paths.push(String::from_utf8(input[4..4 + length].to_vec()).unwrap());
                input = &input[4 + length..];
            }
            assert!(input.is_empty());
            self.publish(id, paths[0].clone(), paths[1].clone(), true)
                .await
                .map(Packet::Status)
        }

        async fn rename(
            &mut self,
            id: u32,
            old: String,
            new: String,
        ) -> Result<Status, Self::Error> {
            self.publish(id, old, new, false).await
        }

        async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
            {
                let mut faults = self.faults.lock().unwrap();
                faults.removed.push(filename.clone());
                if faults.fail_remove {
                    return Err(StatusCode::Failure.with_message("injected cleanup failure"));
                }
                faults.modes.remove(&filename);
            }
            self.files
                .lock()
                .await
                .remove(&filename)
                .ok_or(StatusCode::NoSuchFile)?;
            Ok(memory_ok(id))
        }

        async fn mkdir(
            &mut self,
            id: u32,
            _path: String,
            _attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            Ok(memory_ok(id))
        }

        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            let files = self.files.lock().await;
            let data = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
            let mut attrs = FileAttributes::empty();
            attrs.size = Some(data.len() as u64);
            let faults = self.faults.lock().unwrap();
            if faults.final_mode_fault == Some("verify")
                && path.contains(".iris-sftp-")
                && faults.path_mode_changes.iter().any(|mode| *mode != 0o600)
            {
                return Err(StatusCode::Failure.into());
            }
            attrs.permissions = faults.modes.get(&path).copied().unwrap_or(Some(0o100644));
            Ok(Attrs { id, attrs })
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            {
                let mut faults = self.faults.lock().unwrap();
                faults.lstatted.push(path.clone());
                if faults.fail_lstat {
                    return Err(StatusCode::PermissionDenied.into());
                }
            }
            self.stat(id, path).await
        }

        async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
            if self.faults.lock().unwrap().fail_fstat {
                return Err(StatusCode::OpUnsupported.into());
            }
            let mut reply = self.stat(id, handle).await?;
            if self.faults.lock().unwrap().omit_fstat_mode {
                reply.attrs.permissions = None;
            }
            Ok(reply)
        }

        async fn fsetstat(
            &mut self,
            id: u32,
            handle: String,
            attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            let mut faults = self.faults.lock().unwrap();
            faults.mode_changes += 1;
            if faults.fail_fsetstat {
                return Err(StatusCode::PermissionDenied.into());
            }
            assert!(attrs.uid.is_none() && attrs.gid.is_none());
            let mode = attrs.permissions.expect("permissions-only FSETSTAT");
            assert_eq!(mode & !0o777, 0, "no privilege or type bits copied");
            if !faults.ignore_fsetstat {
                faults.modes.insert(handle, Some(0o100000 | mode));
            }
            Ok(memory_ok(id))
        }

        async fn setstat(
            &mut self,
            id: u32,
            path: String,
            attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            if !self.files.lock().await.contains_key(&path) {
                return Err(StatusCode::NoSuchFile.into());
            }
            let mut faults = self.faults.lock().unwrap();
            assert!(attrs.uid.is_none() && attrs.gid.is_none());
            let mode = attrs.permissions.expect("permissions-only SETSTAT");
            assert_eq!(mode & !0o777, 0, "no privilege or type bits copied");
            assert!(faults.closes > 0, "path chmod must follow CLOSE");
            faults.path_mode_changes.push(mode);
            let fault = if mode == 0o600 {
                None // best-effort re-private must still work after restoration fails
            } else {
                faults.final_mode_fault
            };
            if fault == Some("denied") {
                return Err(StatusCode::PermissionDenied.into());
            }
            if fault != Some("ignored") {
                let applied = if fault == Some("wrong") { 0o666 } else { mode };
                faults.modes.insert(path, Some(0o100000 | applied));
            }
            if fault == Some("lost-reply") {
                return Err(StatusCode::Failure.into());
            }
            Ok(memory_ok(id))
        }

        async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
            self.faults.lock().unwrap().listed.remove(&path);
            Ok(Handle { id, handle: path })
        }

        async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
            if !self.faults.lock().unwrap().listed.insert(handle.clone()) {
                return Err(StatusCode::Eof.into());
            }
            let injected = self.faults.lock().unwrap().injected_names.clone();
            let prefix = format!("{handle}/");
            let mut children = BTreeMap::new();
            for name in injected {
                let mut attrs = FileAttributes::empty();
                attrs.set_regular(true);
                attrs.size = Some(0);
                children.insert(name, attrs);
            }
            for (path, data) in self.files.lock().await.iter() {
                if let Some(relative) = path.strip_prefix(&prefix) {
                    let mut attrs = FileAttributes::empty();
                    let name = if let Some((dir, _)) = relative.split_once('/') {
                        attrs.set_dir(true);
                        dir
                    } else {
                        attrs.set_regular(true);
                        attrs.size = Some(data.len() as u64);
                        relative
                    };
                    children.insert(name.to_string(), attrs);
                }
            }
            Ok(Name {
                id,
                files: children
                    .into_iter()
                    .map(|(name, attrs)| File::new(name, attrs))
                    .collect(),
            })
        }

        async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
            let mut faults = self.faults.lock().unwrap();
            faults.probes += 1;
            if faults.fail_probe_at == Some(faults.probes) {
                faults.fail_probe_at = None;
                return Err(
                    StatusCode::Failure.with_message("connection reset (injected before entry)")
                );
            }
            Ok(Name {
                id,
                files: vec![File::new(path, FileAttributes::empty())],
            })
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            flags: OpenFlags,
            attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            self.faults.lock().unwrap().opened.push(filename.clone());
            let mut files = self.files.lock().await;
            if flags.contains(OpenFlags::EXCLUDE) {
                if self.faults.lock().unwrap().occupy_staging {
                    files.insert(filename.clone(), b"not owned by Iris".to_vec());
                }
                if files.contains_key(&filename) {
                    return Err(StatusCode::Failure.with_message("exclusive create collision"));
                }
            }
            if flags.contains(OpenFlags::TRUNCATE) {
                files.insert(filename.clone(), Vec::new());
            } else if !files.contains_key(&filename) && !flags.contains(OpenFlags::CREATE) {
                return Err(StatusCode::NoSuchFile.into());
            } else {
                files.entry(filename.clone()).or_default();
            }
            if flags.contains(OpenFlags::CREATE) {
                let mut faults = self.faults.lock().unwrap();
                assert!(attrs.uid.is_none() && attrs.gid.is_none());
                let mode = if faults.ignore_open_mode {
                    0o644
                } else {
                    attrs.permissions.unwrap_or(0o644) & !faults.create_umask
                };
                faults.modes.insert(filename.clone(), Some(0o100000 | mode));
            }
            Ok(Handle {
                id,
                handle: filename,
            })
        }

        async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
            let mut faults = self.faults.lock().unwrap();
            let mode = faults.modes.get(&handle).copied().flatten();
            faults.closed_modes.push(mode);
            faults.closes += 1;
            if faults.fail_close_at == Some(faults.closes) {
                faults.fail_close_at = None;
                return Err(
                    StatusCode::Failure.with_message("connection reset (injected after close)")
                );
            }
            Ok(memory_ok(id))
        }

        async fn read(
            &mut self,
            id: u32,
            handle: String,
            offset: u64,
            len: u32,
        ) -> Result<Data, Self::Error> {
            self.check_io(offset).await?;
            let files = self.files.lock().await;
            let file = files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
            let start = offset as usize;
            if start >= file.len() {
                return Err(StatusCode::Eof.into());
            }
            let short_read_limit = 31_337usize;
            let end = start
                .saturating_add(len as usize)
                .min(start + short_read_limit)
                .min(file.len());
            Ok(Data {
                id,
                data: file[start..end].to_vec(),
            })
        }

        async fn write(
            &mut self,
            id: u32,
            handle: String,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, Self::Error> {
            self.check_io(offset).await?;
            let mut files = self.files.lock().await;
            let file = files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
            {
                let mut faults = self.faults.lock().unwrap();
                let mode = faults.modes.get(&handle).copied().flatten();
                faults.written_modes.push(mode);
                if faults.broaden_mode_on_write {
                    faults.modes.insert(handle.clone(), Some(0o100666));
                }
            }
            let start = offset as usize;
            let end = start.saturating_add(data.len());
            if file.len() < end {
                file.resize(end, 0);
            }
            file[start..end].copy_from_slice(&data);
            Ok(memory_ok(id))
        }
    }

    async fn memory_sftp_session() -> (Arc<SftpTransferSession>, MemorySftpServer) {
        memory_sftp_with_server(MemorySftpServer::default()).await
    }

    async fn memory_sftp_with_server(
        handler: MemorySftpServer,
    ) -> (Arc<SftpTransferSession>, MemorySftpServer) {
        let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
        russh_sftp::server::run(server, handler.clone()).await;
        let session = RawSftpSession::new(client);
        let session = SftpTransferSession::init(session)
            .await
            .expect("initialize memory SFTP");
        (session, handler)
    }

    async fn memory_control_session(server: &MemorySftpServer) -> SftpSession {
        let (client, stream) = tokio::io::duplex(4 * 1024 * 1024);
        russh_sftp::server::run(stream, server.clone()).await;
        SftpSession::new(client)
            .await
            .expect("memory control session")
    }

    fn mapping_with_auth(auth: SshAuthKind) -> RemoteTransportMapping {
        RemoteTransportMapping {
            id: "mapping-1".into(),
            local_mount_path: "/Volumes/share".into(),
            host: "nas.local".into(),
            ssh_port: 2222,
            ssh_username: "alice".into(),
            remote_base_path: "/volume1/share".into(),
            transport: RemoteTransportKind::Sftp,
            auth,
            ssh_identity_file: "/Users/alice/.ssh/id_ed25519".into(),
            ssh_password: "top-secret-passphrase".into(),
            enabled: true,
            auto_detected: false,
            notes: String::new(),
        }
    }

    #[test]
    fn remote_parent_handles_root_and_nested_paths() {
        assert_eq!(
            remote_parent("/volume1/data/file.txt"),
            Some("/volume1/data".into())
        );
        assert_eq!(remote_parent("/file.txt"), Some("/".into()));
        assert_eq!(remote_parent("/"), None);
        assert_eq!(remote_parent("relative"), None);
    }

    #[test]
    fn join_remote_path_preserves_root() {
        assert_eq!(join_remote_path("/", "album"), "/album");
        assert_eq!(
            join_remote_path("/volume1/data", "album"),
            "/volume1/data/album"
        );
        assert_eq!(join_remote_path("", "album"), "album");
    }

    #[test]
    fn remote_dir_chain_returns_incremental_directories() {
        assert_eq!(
            remote_dir_chain("/volume1/data/album"),
            vec!["/volume1", "/volume1/data", "/volume1/data/album"]
        );
        assert_eq!(
            remote_dir_chain("relative/data"),
            vec!["relative", "relative/data"]
        );
        assert!(remote_dir_chain("/").is_empty());
        assert!(remote_dir_chain("").is_empty());
    }

    #[test]
    fn remote_dir_create_cache_skips_previously_attempted_segments() {
        let mut cache = RemoteDirCreateCache::default();

        assert_eq!(
            cache.pending_chain("/volume1/data/album"),
            vec!["/volume1", "/volume1/data", "/volume1/data/album"]
        );
        assert_eq!(
            cache.pending_chain("/volume1/data/raw"),
            vec!["/volume1/data/raw"]
        );
        assert!(cache.pending_chain("/volume1/data/album").is_empty());
    }

    #[test]
    fn default_key_candidates_live_under_dot_ssh() {
        let paths = default_private_key_paths();
        for path in paths {
            assert!(path.to_string_lossy().contains(".ssh/"));
        }
    }

    #[test]
    fn ssh_client_config_enables_keepalive_and_nodelay() {
        let config = ssh_client_config();

        assert_eq!(
            config.keepalive_interval,
            Some(Duration::from_secs(KEEPALIVE_SECS))
        );
        assert!(config.nodelay);
        assert_eq!(config.window_size, 2 * 1024 * 1024);
        assert_eq!(config.maximum_packet_size, SFTP_PIPELINE_CHUNK_BYTES as u32);
    }

    #[test]
    fn ssh_default_preferences_keep_existing_sftp_algorithms() {
        let preferred = ssh_client_config().preferred;

        assert!(preferred.kex.contains(&russh::kex::MLKEM768X25519_SHA256));
        assert!(preferred.kex.contains(&russh::kex::CURVE25519));
        assert!(preferred.kex.contains(&russh::kex::DH_G14_SHA256));
        assert!(preferred.key.contains(&Algorithm::Ed25519));
        assert!(preferred
            .key
            .iter()
            .any(|algorithm| matches!(algorithm, Algorithm::Ecdsa { .. })));
        assert!(preferred.cipher.contains(&russh::cipher::AES_256_GCM));
        assert!(preferred.cipher.contains(&russh::cipher::AES_256_CTR));
    }

    #[test]
    fn pipeline_depth_stays_within_protocol_tuning_bounds() {
        assert_eq!(normalize_pipeline_depth(0), DEFAULT_SFTP_PIPELINE_DEPTH);
        assert_eq!(normalize_pipeline_depth(12), 12);
        assert_eq!(
            normalize_pipeline_depth(usize::MAX),
            MAX_SFTP_PIPELINE_DEPTH
        );
    }

    #[test]
    fn sftp_connection_options_copy_ssh_settings_from_mapping() {
        let mut mapping = mapping_with_auth(SshAuthKind::IdentityFile);
        mapping.ssh_username = " alice ".into();
        let options = SftpConnectionOptions::from(&mapping);

        assert_eq!(options.host, mapping.host);
        assert_eq!(options.port, mapping.ssh_port);
        assert_eq!(options.username, mapping.ssh_username);
        assert_eq!(options.resolved_username().as_deref(), Ok(" alice "));
        assert_eq!(options.auth, mapping.auth);
        assert_eq!(options.identity_file, mapping.ssh_identity_file);
        assert!(options.password == mapping.ssh_password);
    }

    #[test]
    fn sftp_connection_options_default_blank_mapping_username() {
        let mut mapping = mapping_with_auth(SshAuthKind::Agent);
        let expected = std::env::var("USER").or_else(|_| std::env::var("USERNAME"));

        for blank in ["", " \t"] {
            mapping.ssh_username = blank.into();
            let options = SftpConnectionOptions::from(&mapping);
            assert!(options.username.is_empty());
            assert_eq!(
                sftp_pool_key(&options).map(|key| key.username),
                expected
                    .clone()
                    .map_err(|_| "failed to resolve local SSH username from environment".into())
            );
        }
    }

    #[test]
    fn sftp_connection_debug_redacts_password_and_passphrase() {
        for auth in [SshAuthKind::Password, SshAuthKind::IdentityFile] {
            let mapping = mapping_with_auth(auth);
            let options = SftpConnectionOptions::from(&mapping);
            for output in [format!("{options:?}"), format!("{mapping:?}")] {
                assert!(output.contains("[redacted]"));
                assert!(!output.contains(&mapping.ssh_password));
                assert!(!output.contains(&mapping.ssh_identity_file));
            }
        }
    }

    #[test]
    fn sftp_pool_key_hashes_password_without_storing_secret() {
        let mapping = mapping_with_auth(SshAuthKind::Password);
        let key = sftp_pool_key(&SftpConnectionOptions::from(&mapping)).expect("pool key");

        assert_eq!(key.host, "nas.local");
        assert_eq!(key.port, 2222);
        assert_eq!(key.username, "alice");
        assert_eq!(key.auth, "Password");
        assert_ne!(key.auth_detail, mapping.ssh_password);
        assert_eq!(
            key.auth_detail,
            iris_core_domain::observability::stable_hash(mapping.ssh_password.as_bytes())
        );
        assert!(!key.auth_detail.contains("top-secret"));
    }

    #[test]
    fn sftp_pool_key_includes_identity_file_and_hashed_passphrase() {
        let mapping = mapping_with_auth(SshAuthKind::IdentityFile);
        let key = sftp_pool_key(&SftpConnectionOptions::from(&mapping)).expect("pool key");

        assert_eq!(key.auth, "IdentityFile");
        assert!(key.auth_detail.contains("/Users/alice/.ssh/id_ed25519"));
        assert!(!key.auth_detail.contains("top-secret"));
        assert!(key
            .auth_detail
            .contains(&iris_core_domain::observability::stable_hash(
                mapping.ssh_password.as_bytes()
            )));
    }

    #[tokio::test]
    async fn pooled_move_never_replays_committed_entries() {
        // Drive execute_sftp_plan itself: only lease provisioning is injected,
        // so the reused-lease retry gate and the resume point stay production code.
        for ambiguous in [false, true] {
            let (transfer, server) = memory_sftp_session().await;
            let control = memory_control_session(&server).await;
            let (retry_transfer, _) = memory_sftp_with_server(server.clone()).await;
            let retry_control = memory_control_session(&server).await;
            let temp = tempfile::tempdir().expect("tempdir");
            let entries = ["first", "second"].map(|name| SftpTransferEntry {
                local_path: temp.path().join(name),
                remote_path: format!("/{name}"),
                is_dir: false,
            });
            for entry in &entries {
                tokio::fs::write(&entry.local_path, entry.remote_path.as_bytes())
                    .await
                    .expect("write move source");
            }
            {
                let mut faults = server.faults.lock().unwrap();
                if ambiguous {
                    // The second publication committed but its reply is lost.
                    faults.fail_publish_reply_for = Some("/second".into());
                } else {
                    faults.fail_probe_at = Some(2);
                }
            }
            let plan = SftpTransferPlan {
                mapping: mapping_with_auth(SshAuthKind::Password),
                direction: SftpTransferDirection::Upload,
                delete_sources: true,
                pipeline_depth: DEFAULT_SFTP_PIPELINE_DEPTH,
                entries: entries.to_vec(),
            };
            let key = sftp_pool_key(&SftpConnectionOptions::from(&plan.mapping)).expect("pool key");
            let leases = Arc::new(Mutex::new(VecDeque::from([
                SftpConnectionLease {
                    key: key.clone(),
                    connected: Some(ConnectedSftp {
                        _handle: None,
                        session: control,
                        transfer_session: transfer,
                    }),
                    reused: true,
                },
                SftpConnectionLease {
                    key,
                    connected: Some(ConnectedSftp {
                        _handle: None,
                        session: retry_control,
                        transfer_session: retry_transfer,
                    }),
                    reused: false,
                },
            ])));
            let fresh_calls = Arc::new(Mutex::new(Vec::new()));
            let calls = Arc::clone(&fresh_calls);
            let _factory_guard = install_test_lease_factory(move |_options, fresh| {
                calls.lock().unwrap().push(fresh);
                leases
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| "unexpected extra lease checkout".to_string())
            });
            let result = execute_sftp_plan(&plan).await;
            if ambiguous {
                let error = result.expect_err("ambiguous failure must surface");
                assert!(sftp_error_is_connection_failure(&error), "{error}");
                assert!(entries[1].local_path.exists(), "uncertain source retained");
                assert_eq!(
                    *fresh_calls.lock().unwrap(),
                    vec![false],
                    "ambiguous failure is not retried"
                );
            } else {
                // The injected connection failure is consumed by the plan's
                // retry gate; a successful fresh retry makes the plan succeed.
                result.expect("fresh-lease retry completes remaining entry");
                assert!(
                    !entries[1].local_path.exists(),
                    "retry removed second source"
                );
                assert_eq!(
                    *fresh_calls.lock().unwrap(),
                    vec![false, true],
                    "safe failure gets one fresh lease"
                );
            }
            assert!(!entries[0].local_path.exists(), "first move source removed");
            assert_eq!(server.files.lock().await.get("/first").unwrap(), b"/first");
            assert_eq!(
                server.files.lock().await.get("/second").unwrap(),
                b"/second"
            );
            let faults = server.faults.lock().unwrap();
            assert_eq!(faults.published, ["/first", "/second"]);
            assert_eq!(
                faults
                    .published
                    .iter()
                    .filter(|path| path.as_str() == "/first")
                    .count(),
                1,
                "committed entry must never be replayed"
            );
            assert_eq!(faults.opened.len(), 2);
            assert!(faults
                .opened
                .iter()
                .all(|path| path.starts_with("/.iris-sftp-")));
        }
    }

    #[tokio::test]
    async fn upload_validates_source_before_opening_remote_destination() {
        let (session, server) = memory_sftp_session().await;
        server
            .files
            .lock()
            .await
            .insert("/existing".into(), b"keep me".to_vec());
        let temp = tempfile::tempdir().expect("tempdir");
        for source in [temp.path().join("missing"), temp.path().to_path_buf()] {
            pipelined_upload(
                Arc::clone(&session),
                &source,
                "/existing",
                DEFAULT_SFTP_PIPELINE_DEPTH,
            )
            .await
            .expect_err("missing or non-file source");
            assert_eq!(
                server.files.lock().await.get("/existing").unwrap(),
                b"keep me"
            );
            assert!(server.faults.lock().unwrap().opened.is_empty());
        }
        session.close_session().expect("close memory SFTP");
    }

    #[tokio::test]
    async fn staged_transfers_preserve_existing_files_on_transfer_and_close_failure() {
        for upload in [true, false] {
            for close_failure in [false, true] {
                let (session, server) = memory_sftp_session().await;
                let temp = tempfile::tempdir().unwrap();
                let local = temp.path().join("destination");
                let payload = vec![42; SFTP_PIPELINE_CHUNK_BYTES + 1];
                let (local_data, remote_data) = if upload {
                    (payload.as_slice(), b"existing".as_slice())
                } else {
                    (b"existing".as_slice(), payload.as_slice())
                };
                tokio::fs::write(&local, local_data).await.unwrap();
                server
                    .files
                    .lock()
                    .await
                    .insert("/destination".into(), remote_data.to_vec());
                {
                    let mut faults = server.faults.lock().unwrap();
                    faults.fail_io = !close_failure;
                    faults.fail_close_at = close_failure.then_some(1);
                }
                let result = if upload {
                    pipelined_upload(Arc::clone(&session), &local, "/destination", 1).await
                } else {
                    pipelined_download(
                        Arc::clone(&session),
                        "/destination",
                        &local,
                        payload.len() as u64,
                        1,
                    )
                    .await
                };
                let error = result.expect_err("injected transfer or close failure");
                assert!(
                    error.contains(if close_failure {
                        "failed to close"
                    } else {
                        "injected transfer failure"
                    }),
                    "{error}"
                );
                let files = server.files.lock().await;
                assert_eq!(files.len(), 1, "remote staging cleaned up");
                assert_eq!(files["/destination"], remote_data);
                assert_eq!(tokio::fs::read(&local).await.unwrap(), local_data);
                assert_eq!(
                    std::fs::read_dir(temp.path()).unwrap().count(),
                    1,
                    "local staging cleaned up"
                );
                let faults = server.faults.lock().unwrap();
                assert!(faults.published.is_empty());
                if upload {
                    assert_eq!(faults.removed, faults.opened);
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_preserve_destination_modes_and_keep_partial_content_private() {
        use std::os::unix::fs::PermissionsExt;

        for existing_mode in [None, Some(0o640), Some(0o751)] {
            let (session, server) = memory_sftp_session().await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("destination");
            // Compare against ordinary creation without changing the process-wide
            // umask, which would race other tests. Run under umask 027 to also
            // distinguish the new-file result from tempfile's default 0600.
            let reference = temp.path().join("ordinary");
            std::fs::File::create(&reference).unwrap();
            let expected = existing_mode.unwrap_or_else(|| {
                std::fs::metadata(&reference).unwrap().permissions().mode() & 0o777
            });
            if let Some(mode) = existing_mode {
                std::fs::write(&local, b"existing").unwrap();
                std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            server
                .files
                .lock()
                .await
                .insert("/source".into(), b"replacement".to_vec());
            server.faults.lock().unwrap().pause_io = true;
            let transfer = pipelined_download(Arc::clone(&session), "/source", &local, 11, 1);
            tokio::pin!(transfer);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut transfer => panic!("transfer unexpectedly finished: {result:?}"),
                    _ = server.io_started.notified() => {}
                }
            })
            .await
            .expect("reach in-flight read");
            let staging = std::fs::read_dir(temp.path())
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".iris-sftp-")
                })
                .expect("private staging file");
            assert_eq!(staging.metadata().unwrap().permissions().mode() & 0o077, 0);
            if existing_mode.is_some() {
                assert_eq!(std::fs::read(&local).unwrap(), b"existing");
                assert_eq!(
                    std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
                    expected
                );
            } else {
                assert!(!local.exists(), "partial file is not published");
            }
            server.faults.lock().unwrap().pause_io = false;
            server.io_resume.notify_one();
            transfer.await.expect("publish download");
            assert_eq!(std::fs::read(&local).unwrap(), b"replacement");
            assert_eq!(
                std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
                expected
            );
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                2,
                "staging and mode probe removed"
            );
        }
    }

    #[tokio::test]
    async fn uploads_preserve_rwx_without_privilege_bits_and_keep_new_file_defaults() {
        // OPEN may ignore attributes or narrow them with the server's umask.
        for (existing, ignore_open_mode, umask) in [
            (Some(0o644), false, 0),
            (Some(0o644), true, 0),
            (Some(0o600), false, 0),
            (Some(0o600), true, 0),
            (Some(0o7751), false, 0o077),
            (Some(0), false, 0),
            (None, false, 0),
            (None, false, 0o027),
        ] {
            let server = MemorySftpServer::default();
            {
                let mut faults = server.faults.lock().unwrap();
                faults.ignore_open_mode = ignore_open_mode;
                faults.create_umask = umask;
                if let Some(mode) = existing {
                    faults
                        .modes
                        .insert("/destination".into(), Some(0o100000 | mode));
                }
            }
            if existing.is_some() {
                server
                    .files
                    .lock()
                    .await
                    .insert("/destination".into(), b"keep".to_vec());
            }
            let (session, server) = memory_sftp_with_server(server).await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("source");
            let payload = vec![42; SFTP_PIPELINE_CHUNK_BYTES * 3 + 17];
            tokio::fs::write(&local, &payload).await.unwrap();
            pipelined_upload(session, &local, "/destination", 3)
                .await
                .unwrap();
            let files = server.files.lock().await;
            assert_eq!(files.len(), 1, "no staging files left");
            assert_eq!(files["/destination"], payload);
            let faults = server.faults.lock().unwrap();
            let expected = existing.map_or(0o644 & !umask, |mode| mode & 0o777);
            assert_eq!(faults.modes["/destination"], Some(0o100000 | expected));
            assert_eq!(
                faults.written_modes,
                vec![Some(0o100600); 4],
                "every payload write must observe private staging"
            );
            assert_eq!(faults.closed_modes, [Some(0o100600)]);
            assert_eq!(faults.lstatted[0], "/destination");
            assert_eq!(
                faults.mode_changes,
                usize::from(ignore_open_mode || existing.is_none())
            );
            assert_eq!(
                faults.path_mode_changes,
                if expected == 0o600 {
                    vec![]
                } else {
                    vec![expected]
                },
                "final permissions restored only after successful CLOSE"
            );
        }
    }

    #[tokio::test]
    async fn uploads_reject_unknown_symlink_and_non_regular_destinations_before_staging() {
        for (mode, denied) in [
            (None, false),
            (Some(0o600), false),    // mode without a type is not a regular file
            (Some(0o120777), false), // symlink, even if its referent might be regular
            (Some(0o040700), false), // directory
            (Some(0o010600), false), // FIFO
            (Some(0o100600), true),
        ] {
            let server = MemorySftpServer::default();
            server
                .files
                .lock()
                .await
                .insert("/destination".into(), b"keep".to_vec());
            {
                let mut faults = server.faults.lock().unwrap();
                faults.modes.insert("/destination".into(), mode);
                faults.fail_lstat = denied;
            }
            let (session, server) = memory_sftp_with_server(server).await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("source");
            tokio::fs::write(&local, b"replacement").await.unwrap();
            let error = pipelined_upload(session, &local, "/destination", 1)
                .await
                .unwrap_err();
            assert!(
                error.contains(if denied {
                    "failed to lstat"
                } else {
                    "LSTAT must report a regular file and its mode"
                }),
                "{error}"
            );
            let files = server.files.lock().await;
            assert_eq!(files.len(), 1);
            assert_eq!(files["/destination"], b"keep");
            let faults = server.faults.lock().unwrap();
            assert_eq!(faults.lstatted, ["/destination"]);
            assert_eq!(faults.modes["/destination"], mode);
            assert!(
                faults.opened.is_empty()
                    && faults.published.is_empty()
                    && faults.removed.is_empty()
            );
        }
    }

    #[tokio::test]
    async fn upload_mode_failures_retain_destination_and_clean_owned_staging() {
        for existing in [false, true] {
            for failure in [
                "fstat",
                "no-mode",
                "chmod-denied",
                "chmod-ignored",
                "mode-changed-during-write",
            ] {
                let server = MemorySftpServer::default();
                if existing {
                    server
                        .files
                        .lock()
                        .await
                        .insert("/destination".into(), b"keep".to_vec());
                }
                {
                    let mut faults = server.faults.lock().unwrap();
                    if existing {
                        faults.modes.insert("/destination".into(), Some(0o100644));
                    }
                    faults.fail_fstat = failure == "fstat";
                    faults.omit_fstat_mode = failure == "no-mode";
                    faults.ignore_open_mode = failure.starts_with("chmod-");
                    faults.fail_fsetstat = failure == "chmod-denied";
                    faults.ignore_fsetstat = failure == "chmod-ignored";
                    faults.broaden_mode_on_write = failure == "mode-changed-during-write";
                }
                let (session, server) = memory_sftp_with_server(server).await;
                let temp = tempfile::tempdir().unwrap();
                let local = temp.path().join("source");
                tokio::fs::write(&local, b"replacement").await.unwrap();
                let error = pipelined_upload(session, &local, "/destination", 1)
                    .await
                    .unwrap_err();
                assert!(error.contains("staging mode"), "{failure}: {error}");
                let files = server.files.lock().await;
                assert_eq!(
                    files.len(),
                    usize::from(existing),
                    "{failure}: owned staging removed"
                );
                if existing {
                    assert_eq!(files["/destination"], b"keep");
                }
                let faults = server.faults.lock().unwrap();
                if existing {
                    assert_eq!(faults.modes["/destination"], Some(0o100644));
                }
                assert_eq!(faults.closes, 1);
                assert_eq!(faults.removed, faults.opened);
                assert_eq!(faults.removed.len(), 1);
                assert!(faults.published.is_empty());
                assert_eq!(
                    faults.written_modes.len(),
                    usize::from(failure == "mode-changed-during-write")
                );
            }
        }
    }

    #[tokio::test]
    async fn upload_final_mode_and_close_failures_never_publish_and_reprivate_before_cleanup() {
        for existing in [false, true] {
            for failure in [
                "denied",
                "ignored",
                "wrong",
                "lost-reply",
                "lost-reply-cleanup",
                "verify",
                "close",
            ] {
                let server = MemorySftpServer::default();
                if existing {
                    server
                        .files
                        .lock()
                        .await
                        .insert("/destination".into(), b"keep".to_vec());
                    server
                        .faults
                        .lock()
                        .unwrap()
                        .modes
                        .insert("/destination".into(), Some(0o100644));
                }
                {
                    let mut faults = server.faults.lock().unwrap();
                    faults.final_mode_fault = Some(if failure == "lost-reply-cleanup" {
                        "lost-reply"
                    } else {
                        failure
                    });
                    faults.fail_remove = failure == "lost-reply-cleanup";
                    faults.fail_close_at = (failure == "close").then_some(1);
                }
                let (session, server) = memory_sftp_with_server(server).await;
                let temp = tempfile::tempdir().unwrap();
                let local = temp.path().join("source");
                tokio::fs::write(&local, b"replacement").await.unwrap();
                let error = pipelined_upload(session, &local, "/destination", 1)
                    .await
                    .unwrap_err();
                assert!(
                    error.contains(if failure == "close" {
                        "failed to close"
                    } else {
                        "staging mode"
                    }),
                    "{failure}: {error}"
                );
                let files = server.files.lock().await;
                assert_eq!(
                    files.len(),
                    usize::from(existing) + usize::from(failure == "lost-reply-cleanup"),
                    "{failure}: only owned staging can remain"
                );
                if existing {
                    assert_eq!(files["/destination"], b"keep");
                }
                let faults = server.faults.lock().unwrap();
                assert_eq!(faults.written_modes, [Some(0o100600)]);
                assert_eq!(faults.closed_modes, [Some(0o100600)]);
                assert!(faults.published.is_empty());
                assert_eq!(faults.removed, faults.opened);
                assert_eq!(faults.removed.len(), 1);
                if failure == "lost-reply-cleanup" {
                    assert!(error.contains("failed to clean SFTP staging file"));
                    assert_eq!(
                        faults.modes[&faults.opened[0]],
                        Some(0o100600),
                        "failed cleanup leaves re-privatized staging"
                    );
                }
                assert_eq!(
                    faults.path_mode_changes,
                    if failure == "close" {
                        vec![0o600]
                    } else {
                        vec![0o644, 0o600]
                    }
                );
                if existing {
                    assert_eq!(faults.modes["/destination"], Some(0o100644));
                }
            }
        }
    }

    #[tokio::test]
    async fn upload_publication_and_cleanup_fail_safely_without_deleting_unowned_files() {
        for mode in ["rename", "cleanup", "collision", "no-posix"] {
            let server = MemorySftpServer::default();
            {
                let mut faults = server.faults.lock().unwrap();
                faults.fail_publish = mode == "rename" || mode == "cleanup";
                faults.fail_remove = mode == "cleanup";
                faults.occupy_staging = mode == "collision";
                faults.no_posix_rename = mode == "no-posix";
            }
            let (session, server) = memory_sftp_with_server(server).await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("source");
            tokio::fs::write(&local, b"replacement").await.unwrap();
            server
                .files
                .lock()
                .await
                .insert("/existing".into(), b"keep".to_vec());
            let error = pipelined_upload(Arc::clone(&session), &local, "/existing", 1)
                .await
                .expect_err("publication must fail safely");
            {
                let files = server.files.lock().await;
                assert_eq!(files["/existing"], b"keep");
                let faults = server.faults.lock().unwrap();
                assert!(faults.published.is_empty());
                assert!(!faults.removed.iter().any(|path| path == "/existing"));
                if mode == "collision" {
                    assert!(
                        faults.removed.is_empty(),
                        "exclusive OPEN did not establish ownership"
                    );
                    assert_eq!(files[&faults.opened[0]], b"not owned by Iris");
                } else if mode == "cleanup" {
                    assert!(
                        error.contains("failed to clean SFTP staging file"),
                        "{error}"
                    );
                    assert_eq!(files.len(), 2, "unreachable staging cleanup is reported");
                    assert_eq!(faults.modes[&faults.opened[0]], Some(0o100600));
                } else {
                    assert_eq!(files.len(), 1);
                    assert!(
                        error.contains("publication outcome may be uncertain"),
                        "{error}"
                    );
                    assert!(
                        error.contains(if mode == "no-posix" {
                            "server did not advertise POSIX rename"
                        } else {
                            "server-advertised POSIX rename was attempted"
                        }),
                        "{error}"
                    );
                }
            }
            if mode == "no-posix" {
                pipelined_upload(Arc::clone(&session), &local, "/new", 1)
                    .await
                    .expect("standard rename can install a new file");
                assert_eq!(server.files.lock().await["/new"], b"replacement");
            }
        }
    }

    #[tokio::test]
    async fn cancellation_during_transfer_preserves_destination_and_cleans_staging() {
        for upload in [true, false] {
            let (session, server) = memory_sftp_session().await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("destination");
            tokio::fs::write(&local, b"local data").await.unwrap();
            server
                .files
                .lock()
                .await
                .insert("/destination".into(), b"remote data".to_vec());
            server.faults.lock().unwrap().pause_io = true;
            {
                let transfer = async {
                    if upload {
                        pipelined_upload(Arc::clone(&session), &local, "/destination", 1).await
                    } else {
                        pipelined_download(Arc::clone(&session), "/destination", &local, 11, 1)
                            .await
                    }
                };
                tokio::pin!(transfer);
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        result = &mut transfer => panic!("transfer unexpectedly finished: {result:?}"),
                        _ = server.io_started.notified() => {}
                    }
                }).await.expect("reach in-flight request");
                // Dropping this future cancels it, rather than allowing a detached
                // worker to finish the payload and replace the destination.
            }
            server.faults.lock().unwrap().pause_io = false;
            server.io_resume.notify_one();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let clean = if upload {
                        server.files.lock().await.len() == 1
                    } else {
                        std::fs::read_dir(temp.path()).unwrap().count() == 1
                    };
                    if clean {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("best-effort cancellation cleanup");
            assert_eq!(server.files.lock().await["/destination"], b"remote data");
            assert_eq!(tokio::fs::read(&local).await.unwrap(), b"local data");
            assert!(server.faults.lock().unwrap().published.is_empty());
        }
    }

    #[tokio::test]
    async fn recursive_transfers_stage_siblings_and_publish_individual_files() {
        let (session, server) = memory_sftp_session().await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        tokio::fs::create_dir_all(source.join("nested/deeper"))
            .await
            .unwrap();
        tokio::fs::write(source.join("nested/deeper/payload"), b"new data")
            .await
            .unwrap();
        tokio::fs::write(source.join("empty"), []).await.unwrap();
        server
            .files
            .lock()
            .await
            .insert("/tree/nested/deeper/payload".into(), b"old remote".to_vec());
        upload_directory_tree(
            &control,
            Arc::clone(&session),
            1,
            &source,
            "/tree",
            &mut RemoteDirCreateCache::default(),
        )
        .await
        .unwrap();
        {
            let files = server.files.lock().await;
            assert_eq!(files.len(), 2);
            assert_eq!(files["/tree/nested/deeper/payload"], b"new data");
            assert!(files["/tree/empty"].is_empty());
            let faults = server.faults.lock().unwrap();
            assert!(faults
                .opened
                .iter()
                .any(|path| path.starts_with("/tree/nested/deeper/.iris-sftp-")));
        }
        tokio::fs::create_dir_all(destination.join("nested/deeper"))
            .await
            .unwrap();
        tokio::fs::write(destination.join("nested/deeper/payload"), b"old local")
            .await
            .unwrap();
        download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read(destination.join("nested/deeper/payload"))
                .await
                .unwrap(),
            b"new data"
        );
        assert!(tokio::fs::read(destination.join("empty"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            std::fs::read_dir(destination.join("nested/deeper"))
                .unwrap()
                .count(),
            1
        );
        control.close().await.unwrap();
        session.close_session().unwrap();
    }

    #[test]
    fn download_entry_name_accepts_only_single_safe_components() {
        for valid in [
            "photo.jpg",
            "RAW_001.CR3",
            ".hidden",
            "album 2024",
            "\u{00e9}t\u{00e9}.pdf",
        ] {
            assert!(
                validate_download_entry_name(valid).is_ok(),
                "must accept {valid:?}"
            );
            assert!(
                validate_download_entry_name_on(valid, false).is_ok(),
                "must accept {valid:?} under Unix semantics"
            );
            assert!(
                validate_download_entry_name_on(valid, true).is_ok(),
                "must accept {valid:?} under Windows semantics"
            );
        }
        // `"..."` is a distinct Unix name but Win32 trims trailing dots.
        assert!(
            validate_download_entry_name_on("...", false).is_ok(),
            "must preserve \"...\" under Unix semantics"
        );
        assert!(
            validate_download_entry_name_on("...", true).is_err(),
            "must reject \"...\" under Windows semantics"
        );
        assert_eq!(
            validate_download_entry_name("...").is_ok(),
            !cfg!(windows),
            "\"...\" follows host Windows semantics"
        );
        // Unix-style traversal, separators, aliases, and NUL.
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "nested/escape",
            "/absolute",
            "\0evil",
            "evil\0",
        ] {
            assert!(
                validate_download_entry_name(invalid).is_err(),
                "must reject Unix-style traversal {invalid:?}"
            );
        }
        // Colon and backslash are ordinary Unix filename characters, but
        // Windows treats them as drive/ADS syntax or path separators.
        for valid_unix in ["holiday:2024.jpg", "back\\cover.jpg"] {
            assert!(
                validate_download_entry_name_on(valid_unix, false).is_ok(),
                "must preserve Unix component {valid_unix:?}"
            );
            assert!(
                validate_download_entry_name_on(valid_unix, true).is_err(),
                "must reject Windows component {valid_unix:?}"
            );
            assert_eq!(
                validate_download_entry_name(valid_unix).is_err(),
                cfg!(windows),
                "host semantics for {valid_unix:?}"
            );
        }
        for invalid_windows in [
            "..\\outside",
            "nested\\escape",
            "\\server\\share",
            "C:evil",
            "C:\\Windows\\evil",
            "C:/evil",
            "file:stream",
        ] {
            assert!(
                validate_download_entry_name_on(invalid_windows, true).is_err(),
                "must reject Windows-style name {invalid_windows:?}"
            );
        }
        // Replacement characters are ambiguous after russh-sftp lossy decoding,
        // so transfer paths cannot reliably address them on any host.
        for invalid in ["bad\u{FFFD}name", "\u{FFFD}"] {
            assert!(
                validate_download_entry_name(invalid).is_err(),
                "must reject replacement character name {invalid:?}"
            );
            assert!(
                validate_download_entry_name_on(invalid, false).is_err(),
                "must reject replacement character name {invalid:?} under Unix semantics"
            );
            assert!(
                validate_download_entry_name_on(invalid, true).is_err(),
                "must reject replacement character name {invalid:?} under Windows semantics"
            );
        }
    }

    #[test]
    fn download_entry_name_rejects_windows_trimmed_suffixes() {
        // Win32 trims trailing dots/spaces, so `".. "` aliases `".."`.
        for trimmed in [".. ", ". ", "...", "photo.", "photo ", "trailing. "] {
            assert!(
                validate_download_entry_name_on(trimmed, true).is_err(),
                "must reject Windows-trimmed name {trimmed:?} under Windows semantics"
            );
        }
        // Unix preserves those distinct names.
        for preserved in [".. ", ". ", "...", "photo.", "photo ", "trailing. "] {
            assert!(
                validate_download_entry_name_on(preserved, false).is_ok(),
                "must preserve {preserved:?} under Unix semantics"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_directory_tree_preserves_unix_filename_punctuation() {
        let server = MemorySftpServer::default();
        let entries = [
            ("holiday:2024.jpg", b"colon name".as_slice()),
            ("back\\cover.jpg", b"backslash name".as_slice()),
        ];
        {
            let mut files = server.files.lock().await;
            for (name, contents) in entries {
                files.insert(format!("/tree/{name}"), contents.to_vec());
            }
        }
        let (session, server) = memory_sftp_with_server(server).await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
            .await
            .expect("safe Unix filename punctuation must download");
        for (name, expected) in entries {
            assert_eq!(
                tokio::fs::read(destination.join(name)).await.unwrap(),
                expected,
                "downloaded Unix entry {name:?}"
            );
        }
        control.close().await.unwrap();
        session.close_session().unwrap();
    }

    #[tokio::test]
    async fn download_directory_tree_rejects_malicious_listing_without_touching_outside() {
        // A Unix traversal name must fail before any local write. Windows-only
        // separators and drive syntax are included on Windows; the validator's
        // platform-semantics unit test covers them on every host.
        let mut malicious_names = vec!["../outside"];
        if cfg!(windows) {
            malicious_names.extend(["..\\outside", "C:evil"]);
        }
        for malicious in malicious_names {
            let server = MemorySftpServer::default();
            server
                .files
                .lock()
                .await
                .insert("/tree/good".into(), b"good".to_vec());
            server
                .faults
                .lock()
                .unwrap()
                .injected_names
                .push(malicious.into());
            let (session, server) = memory_sftp_with_server(server).await;
            let control = memory_control_session(&server).await;
            let temp = tempfile::tempdir().unwrap();
            let destination = temp.path().join("destination");
            let outside = temp.path().join("outside");
            tokio::fs::write(&outside, b"sentinel").await.unwrap();
            let error =
                download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
                    .await
                    .expect_err("malicious listing must fail closed");
            assert!(
                error.contains("refusing unsafe remote directory entry"),
                "clear transfer error, got: {error}"
            );
            assert!(
                error.contains(&format!("{malicious:?}")),
                "error names the offending entry, got: {error}"
            );
            assert_eq!(
                tokio::fs::read(&outside).await.unwrap(),
                b"sentinel",
                "sibling/outside file must be untouched for {malicious:?}"
            );
            let child_names = std::fs::read_dir(&destination)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            assert!(
                !child_names
                    .iter()
                    .any(|name| name.to_string_lossy() == malicious),
                "malicious name must not materialize under the destination: {malicious:?}"
            );
            control.close().await.unwrap();
            session.close_session().unwrap();
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn download_directory_tree_rejects_top_level_local_symlink_before_writing() {
        let server = MemorySftpServer::default();
        server
            .files
            .lock()
            .await
            .insert("/tree/payload".into(), b"remote payload".to_vec());
        let (session, server) = memory_sftp_with_server(server).await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        std::fs::write(&sentinel, b"keep me").unwrap();
        let destination = temp.path().join("destination");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &destination).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&outside, &destination).unwrap();

        let error =
            download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
                .await
                .expect_err("top-level symlink must be rejected without following it");
        assert!(
            error.contains("without following symlinks")
                || error.contains("failed to create directory"),
            "expected the top-level link to be refused before remote traversal: {error}"
        );
        assert_eq!(tokio::fs::read(&sentinel).await.unwrap(), b"keep me");
        assert!(!outside.join("payload").exists());
        assert!(std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink());

        control.close().await.unwrap();
        session.close_session().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_directory_tree_refuses_preexisting_local_symlink_escape() {
        let server = MemorySftpServer::default();
        server
            .files
            .lock()
            .await
            .insert("/tree/sub/payload".into(), b"remote".to_vec());
        let (session, server) = memory_sftp_with_server(server).await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        std::fs::create_dir_all(&destination).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        std::fs::write(&sentinel, b"sentinel").unwrap();
        let mut outside_target = outside.as_os_str().to_os_string();
        outside_target.push("/");
        std::os::unix::fs::symlink(outside_target, destination.join("sub")).unwrap();
        let error =
            download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
                .await
                .expect_err("pre-existing symlink must fail closed");
        assert!(
            error.contains("symlink"),
            "must refuse symlink descent, got: {error}"
        );
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"sentinel",
            "outside sentinel must be untouched"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            1,
            "outside must gain no payload"
        );
        assert!(
            std::fs::symlink_metadata(destination.join("sub"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "pre-existing symlink must remain a symlink"
        );
        control.close().await.unwrap();
        session.close_session().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn child_directory_open_rejects_symlink_swap_before_open() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        std::fs::create_dir_all(&destination).unwrap();
        let parent = cap_std::fs::Dir::open_ambient_dir(&destination, cap_std::ambient_authority())
            .expect("open destination root");
        let other = destination.join("other");
        std::fs::create_dir(&other).unwrap();
        let sentinel = other.join("payload");
        std::fs::write(&sentinel, b"existing sibling data").unwrap();
        let renamed = destination.join("sub-renamed");

        std::fs::create_dir(destination.join("sub")).unwrap();
        std::fs::rename(destination.join("sub"), &renamed).unwrap();
        std::os::unix::fs::symlink("other", destination.join("sub")).unwrap();
        let error = open_cap_directory_nofollow(&parent, "sub")
            .expect_err("a replacement symlink must not redirect the child open");
        assert!(error.contains("without following symlinks"));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"existing sibling data");
        assert!(renamed.is_dir(), "the created directory remains intact");
        assert!(
            std::fs::symlink_metadata(destination.join("sub"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the replacement symlink must remain untouched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_through_retained_dir_handle_survives_path_swap() {
        let server = MemorySftpServer::default();
        server
            .files
            .lock()
            .await
            .insert("/tree/sub/payload".into(), b"retained".to_vec());
        let (session, _server) = memory_sftp_with_server(server).await;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        std::fs::create_dir_all(&destination).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        std::fs::write(&sentinel, b"sentinel").unwrap();
        let root = cap_std::fs::Dir::open_ambient_dir(&destination, cap_std::ambient_authority())
            .expect("open destination root");
        let retained = open_cap_child_dir(&root, "sub").expect("open child dir");
        // Deterministic in-root swap: the retained handle continues to refer
        // to the original directory, not the symlink planted at its old name.
        // This verifies identity binding, not confinement against an actor
        // moving the directory outside the selected root.
        let renamed = destination.join("sub-renamed");
        std::fs::rename(destination.join("sub"), &renamed).unwrap();
        std::os::unix::fs::symlink(&outside, destination.join("sub")).unwrap();
        pipelined_download_to_dir(
            Arc::clone(&session),
            "/tree/sub/payload",
            &retained,
            OsStr::new("payload"),
            8,
            1,
        )
        .await
        .expect("retained handle download");
        assert_eq!(
            std::fs::read(renamed.join("payload")).unwrap(),
            b"retained",
            "data must land in the renamed original directory"
        );
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"sentinel",
            "outside sentinel must be untouched"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            1,
            "outside must gain no payload"
        );
        assert!(
            std::fs::symlink_metadata(destination.join("sub"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "planted symlink must remain unreplaced"
        );
        session.close_session().unwrap();
    }

    #[tokio::test]
    async fn pipelined_transfer_round_trips_multiple_windows_and_short_reads() {
        let (session, server) = memory_sftp_session().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source.bin");
        let destination = temp.path().join("destination.bin");
        let payload_len = SFTP_PIPELINE_CHUNK_BYTES * (DEFAULT_SFTP_PIPELINE_DEPTH + 2) + 17_321;
        let payload = (0..payload_len)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        tokio::fs::write(&source, &payload)
            .await
            .expect("write source");

        server
            .files
            .lock()
            .await
            .insert("/roundtrip.bin".into(), b"old remote".to_vec());
        tokio::fs::write(&destination, b"old local").await.unwrap();
        pipelined_upload(
            Arc::clone(&session),
            &source,
            "/roundtrip.bin",
            DEFAULT_SFTP_PIPELINE_DEPTH,
        )
        .await
        .expect("pipelined upload");
        assert_eq!(
            server.files.lock().await.get("/roundtrip.bin").cloned(),
            Some(payload.clone())
        );

        pipelined_download(
            Arc::clone(&session),
            "/roundtrip.bin",
            &destination,
            payload.len() as u64,
            DEFAULT_SFTP_PIPELINE_DEPTH,
        )
        .await
        .expect("pipelined download");
        assert_eq!(
            tokio::fs::read(destination)
                .await
                .expect("read destination"),
            payload
        );
        session.close_session().expect("close memory SFTP");
    }

    fn synthetic_ed25519(seed_byte: u8, comment: &str) -> russh::keys::PrivateKey {
        russh::keys::PrivateKey::new(
            russh::keys::ssh_key::private::KeypairData::Ed25519(
                russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed_byte; 32]),
            ),
            comment,
        )
        .expect("synthetic ed25519 key")
    }

    #[derive(Clone)]
    struct LoopbackSshHandler {
        expected_user: String,
        expected_key: russh::keys::ssh_key::PublicKey,
        offered: Arc<std::sync::atomic::AtomicUsize>,
        verified: Arc<std::sync::atomic::AtomicUsize>,
        password: Arc<std::sync::atomic::AtomicUsize>,
        sftp: MemorySftpServer,
        channels: Arc<TokioMutex<HashMap<russh::ChannelId, russh::Channel<russh::server::Msg>>>>,
    }

    impl russh::server::Handler for LoopbackSshHandler {
        type Error = SftpHandlerError;

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            _offer: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.offered
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.verified
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Comments are not part of key identity; compare key material only.
            if user == self.expected_user
                && key.public_key.key_data() == self.expected_key.key_data()
            {
                Ok(russh::server::Auth::Accept)
            } else {
                Ok(russh::server::Auth::reject())
            }
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.password
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(russh::server::Auth::reject())
        }

        async fn channel_open_session(
            &mut self,
            channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.channels.lock().await.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.close(channel)?;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel_id: russh::ChannelId,
            name: &str,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if name != "sftp" {
                session.channel_failure(channel_id)?;
                return Ok(());
            }
            let channel = self
                .channels
                .lock()
                .await
                .remove(&channel_id)
                .expect("sftp channel must be tracked");
            session.channel_success(channel_id)?;
            russh_sftp::server::run(channel.into_stream(), self.sftp.clone()).await;
            Ok(())
        }
    }

    async fn start_loopback_ssh(
        host_key: russh::keys::PrivateKey,
        handler: LoopbackSshHandler,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback SSH");
        let port = listener.local_addr().expect("loopback port").port();
        let config = Arc::new(russh::server::Config {
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![host_key],
            ..Default::default()
        });
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let config = Arc::clone(&config);
                let handler = handler.clone();
                tokio::spawn(async move {
                    if let Ok(session) = russh::server::run_stream(config, socket, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        (port, task)
    }

    /// Synthetic trust/authentication regression through the real SFTP client
    /// boundary: `SftpClient::connect_with_paths` shares the exact production
    /// path used by `SftpClient::connect` (`connect` delegates to it with
    /// `None` overrides). Isolated temp paths stand in for `known_hosts` and
    /// `~/.ssh` without touching process-global `HOME` or real known hosts.
    #[tokio::test]
    async fn sftp_connect_enforces_known_hosts_before_auth_and_default_key_passphrase() {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncReadExt;

        let passphrase = "synthetic-loopback-passphrase";
        let client_key = synthetic_ed25519(0x33, "synthetic-client");
        let client_public = client_key.public_key().clone();
        let host_key = synthetic_ed25519(0x11, "synthetic-host");
        let host_public = host_key.public_key().clone();
        let other_host_key = synthetic_ed25519(0x77, "synthetic-other-host");
        let other_public = other_host_key.public_key().clone();

        // Isolated `~/.ssh` containing only the encrypted synthetic default key.
        let home = tempfile::tempdir().expect("isolated home");
        let ssh_dir = home.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).expect("isolated .ssh");
        client_key
            .encrypt_with(
                russh::keys::ssh_key::Cipher::Aes256Ctr,
                russh::keys::ssh_key::Kdf::Bcrypt {
                    salt: vec![7; 16],
                    rounds: 1,
                },
                0x1234_5678,
                passphrase,
            )
            .expect("encrypt synthetic client key")
            .write_openssh_file(
                ssh_dir.join("id_ed25519"),
                russh::keys::ssh_key::LineEnding::LF,
            )
            .expect("write synthetic client key");

        // Reuse the protocol fixture backend for SFTP reads/paging/cleanup.
        let sftp_backend = MemorySftpServer::default();
        sftp_backend
            .files
            .lock()
            .await
            .insert("/root/hello".into(), b"hello-loopback".to_vec());

        let offered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let verified = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let password = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = LoopbackSshHandler {
            expected_user: "synthetic-user".into(),
            expected_key: client_public,
            offered: Arc::clone(&offered),
            verified: Arc::clone(&verified),
            password: Arc::clone(&password),
            sftp: sftp_backend.clone(),
            channels: Arc::new(TokioMutex::new(HashMap::new())),
        };
        let (port, server_task) = start_loopback_ssh(host_key, handler).await;

        let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
        let known_good = known_hosts_dir.path().join("known_hosts_good");
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &host_public,
            &known_good,
        )
        .expect("record synthetic host key");
        let known_empty = known_hosts_dir.path().join("known_hosts_empty");
        std::fs::write(&known_empty, b"").expect("empty known_hosts");
        let known_wrong = known_hosts_dir.path().join("known_hosts_wrong");
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &other_public,
            &known_wrong,
        )
        .expect("record mismatched host key");

        let options_with = |password_value: &str| SftpConnectionOptions {
            host: "127.0.0.1".into(),
            port,
            username: "synthetic-user".into(),
            auth: SshAuthKind::DefaultKey,
            identity_file: String::new(),
            password: password_value.into(),
        };
        let reset_probes = || {
            offered.store(0, Ordering::Relaxed);
            verified.store(0, Ordering::Relaxed);
            password.store(0, Ordering::Relaxed);
        };
        let probe_counts = || {
            (
                offered.load(Ordering::Relaxed),
                verified.load(Ordering::Relaxed),
                password.load(Ordering::Relaxed),
            )
        };
        async fn bounded_connect(
            options: &SftpConnectionOptions,
            known_hosts: &Path,
            home: &Path,
        ) -> Result<SftpClient, String> {
            tokio::time::timeout(
                Duration::from_secs(10),
                SftpClient::connect_with_paths(options, Some(known_hosts), Some(home)),
            )
            .await
            .expect("loopback SSH stays bounded")
        }

        // Matching host key proceeds to the intended public-key path and
        // completes SFTP initialization (canonicalize, paged list, read).
        reset_probes();
        let client = bounded_connect(&options_with(passphrase), &known_good, home.path())
            .await
            .expect("matching known host proceeds to authentication");
        assert!(
            verified.load(Ordering::Relaxed) >= 1,
            "matching host must reach public-key authentication"
        );
        assert_eq!(password.load(Ordering::Relaxed), 0);
        assert_eq!(
            client
                .canonicalize("/root/hello")
                .await
                .expect("canonicalize over loopback SFTP")
                .as_str(),
            "/root/hello"
        );
        let mut cursor = client.open_dir("/root").await.expect("open loopback dir");
        let page = cursor
            .next_page(NonZeroUsize::new(8).expect("page limit"))
            .await
            .expect("paged read over loopback SFTP")
            .expect("one directory page");
        assert!(page.iter().any(|entry| entry.name == "hello"));
        cursor.close().await.expect("close loopback dir");
        let mut reader = client
            .open_read("/root/hello", 0, None)
            .await
            .expect("open loopback file");
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .expect("read loopback file");
        assert_eq!(contents, b"hello-loopback");

        // Unknown host key is rejected before the server sees credentials.
        // `check_known_hosts_path` reports no match as `Ok(false)`, which russh
        // surfaces as "Unknown server key" without contacting authentication.
        reset_probes();
        let error =
            match bounded_connect(&options_with(passphrase), &known_empty, home.path()).await {
                Err(error) => error,
                Ok(_) => panic!("unknown host key must be rejected"),
            };
        assert!(
            error.contains("Unknown server key") || error.contains("known_hosts"),
            "{error}"
        );
        assert_eq!(probe_counts(), (0, 0, 0));

        // Mismatched host key is rejected before the server sees credentials.
        reset_probes();
        let error =
            match bounded_connect(&options_with(passphrase), &known_wrong, home.path()).await {
                Err(error) => error,
                Ok(_) => panic!("mismatched host key must be rejected"),
            };
        assert!(error.contains("known_hosts"), "{error}");
        assert_eq!(probe_counts(), (0, 0, 0));

        // Encrypted default key refuses a wrong passphrase without contacting auth.
        reset_probes();
        let error = match bounded_connect(
            &options_with("wrong-passphrase"),
            &known_good,
            home.path(),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("wrong passphrase must fail"),
        };
        assert!(error.contains("failed to load SSH key"), "{error}");
        assert_eq!(probe_counts(), (0, 0, 0));

        // Encrypted default key refuses a missing passphrase without contacting auth.
        reset_probes();
        let error = match bounded_connect(&options_with(""), &known_good, home.path()).await {
            Err(error) => error,
            Ok(_) => panic!("missing passphrase must fail"),
        };
        assert!(error.contains("failed to load SSH key"), "{error}");
        assert_eq!(probe_counts(), (0, 0, 0));

        server_task.abort();
    }

    /// Shared synthetic agent protocol framing: length-prefixed strings/frames
    /// plus the minimal identity/signing replies both the duplex and the
    /// Windows named-pipe servers speak. Factoring this out keeps the two
    /// transports on one implementation instead of two copies.
    #[cfg(any(unix, windows))]
    fn synthetic_agent_push_string(buf: &mut Vec<u8>, data: &[u8]) {
        let len = u32::try_from(data.len()).expect("synthetic agent string fits in u32");
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(data);
    }

    #[cfg(any(unix, windows))]
    fn synthetic_agent_read_string(frame: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
        let len = u32::from_be_bytes(frame.get(*pos..*pos + 4)?.try_into().ok()?) as usize;
        *pos += 4;
        let end = (*pos).checked_add(len)?;
        let out = frame.get(*pos..end)?.to_vec();
        *pos = end;
        Some(out)
    }

    #[cfg(any(unix, windows))]
    async fn synthetic_agent_read_frame(
        stream: &mut (impl AsyncRead + Unpin),
        buf: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > 256 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "synthetic agent frame too large",
            ));
        }
        buf.resize(len, 0);
        stream.read_exact(buf).await.map(|_| ())
    }

    #[cfg(any(unix, windows))]
    fn synthetic_agent_push_frame(buf: &mut Vec<u8>, payload: &[u8]) {
        buf.extend_from_slice(
            &u32::try_from(payload.len())
                .expect("synthetic agent reply fits in u32")
                .to_be_bytes(),
        );
        buf.extend_from_slice(payload);
    }

    /// Reply frame (length prefix included) for one synthetic agent request.
    /// `11` lists the single synthetic identity, `13` signs with it when the
    /// blob matches, anything else is a generic failure (`5`).
    #[cfg(any(unix, windows))]
    fn synthetic_agent_reply(frame: &[u8], blob: &[u8], key: &russh::keys::PrivateKey) -> Vec<u8> {
        use russh::keys::signature::Signer as _;
        use russh::keys::ssh_encoding::Encode as _;

        let mut reply = Vec::new();
        match frame.first() {
            // SSH_AGENTC_REQUEST_IDENTITIES.
            Some(11) => {
                let mut payload = vec![12u8];
                payload.extend_from_slice(&1u32.to_be_bytes());
                synthetic_agent_push_string(&mut payload, blob);
                synthetic_agent_push_string(&mut payload, b"synthetic-agent-client");
                synthetic_agent_push_frame(&mut reply, &payload);
            }
            // SSH_AGENTC_SIGN_REQUEST: string key blob, string data, u32 flags.
            Some(13) => {
                let mut pos = 1;
                let blob_in = synthetic_agent_read_string(frame, &mut pos);
                let data = synthetic_agent_read_string(frame, &mut pos);
                let has_flags = frame.len() >= pos + 4;
                match (blob_in, data) {
                    (Some(blob_in), Some(data)) if has_flags && blob_in == blob => {
                        let signature: russh::keys::ssh_key::Signature = key
                            .key_data()
                            .try_sign(&data)
                            .expect("synthetic agent signs");
                        let mut encoded = Vec::new();
                        signature
                            .encode(&mut encoded)
                            .expect("encode synthetic signature");
                        let mut payload = vec![14u8];
                        synthetic_agent_push_string(&mut payload, &encoded);
                        synthetic_agent_push_frame(&mut reply, &payload);
                    }
                    _ => synthetic_agent_push_frame(&mut reply, &[5u8]),
                }
            }
            _ => synthetic_agent_push_frame(&mut reply, &[5u8]),
        }
        reply
    }

    /// Serve the synthetic agent protocol until the peer goes away, counting
    /// each request. Generic over the transport so the duplex test and the
    /// Windows named-pipe test share one implementation.
    #[cfg(any(unix, windows))]
    async fn run_synthetic_agent(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        blob: &[u8],
        key: &russh::keys::PrivateKey,
        requests: &Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::Ordering;
        let mut frame = Vec::new();
        loop {
            frame.clear();
            if synthetic_agent_read_frame(stream, &mut frame)
                .await
                .is_err()
            {
                break;
            }
            requests.fetch_add(1, Ordering::Relaxed);
            let reply = synthetic_agent_reply(&frame, blob, key);
            if stream.write_all(&reply).await.is_err() {
                break;
            }
        }
    }

    /// SSH-connect with isolated known-hosts checking, authenticate through
    /// the shared [`authenticate_with_agent_client`] helper, then open SFTP.
    /// Both the duplex and the named-pipe tests use this so host verification
    /// and key handling stay on one path.
    #[cfg(any(unix, windows))]
    async fn bounded_synthetic_agent_auth<S>(
        port: u16,
        known_hosts: &Path,
        agent: &mut russh::keys::agent::client::AgentClient<S>,
    ) -> Result<SftpClient, String>
    where
        S: russh::keys::agent::client::AgentStream + Unpin + Send,
    {
        let config = ssh_client_config();
        let handler = KnownHostsHandler {
            host: "127.0.0.1".into(),
            port,
            known_hosts_path: Some(known_hosts.to_path_buf()),
        };
        let mut handle = tokio::time::timeout(
            Duration::from_secs(10),
            russh::client::connect(Arc::new(config), ("127.0.0.1", port), handler),
        )
        .await
        .expect("loopback SSH stays bounded")
        .map_err(|error| format!("failed to connect SSH session: {error}"))?;
        tokio::time::timeout(
            Duration::from_secs(10),
            authenticate_with_agent_client(&mut handle, "synthetic-user", agent),
        )
        .await
        .expect("loopback agent auth stays bounded")?;
        let stream = open_sftp_channel(&handle).await?;
        SftpClient::init(stream, Some(handle))
            .await
            .map_err(|error| format!("failed to initialize SFTP session: {error}"))
    }

    /// Unique isolated synthetic pipe name. Never the shared OpenSSH pipe,
    /// never derived from `SSH_AUTH_SOCK` or any user agent state.
    #[cfg(windows)]
    fn unique_synthetic_pipe_name(tag: &str) -> String {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!(
            r"\\.\pipe\iris-synthetic-ssh-agent-{}-{}-{}",
            std::process::id(),
            n,
            tag
        )
    }

    /// Synthetic agent authentication through the shared production helper:
    /// an in-memory stream speaks the agent protocol (identity enumeration and
    /// signing) while the existing loopback SSH fixture verifies the host key
    /// and the offered key. The real named pipe is never contacted.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn agent_authenticates_over_loopback_with_synthetic_in_memory_agent() {
        use russh::keys::agent::client::AgentClient;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let client_key = synthetic_ed25519(0x44, "synthetic-agent-client");
        let client_public = client_key.public_key().clone();
        let key_blob = client_public.to_bytes().expect("synthetic public key blob");
        let host_key = synthetic_ed25519(0x55, "synthetic-agent-host");
        let host_public = host_key.public_key().clone();

        let agent_key = client_key.clone();
        let agent_blob = key_blob.clone();
        let agent_requests = Arc::new(AtomicUsize::new(0));
        let (agent_client_stream, mut agent_server_stream) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn({
            let agent_requests = Arc::clone(&agent_requests);
            async move {
                run_synthetic_agent(
                    &mut agent_server_stream,
                    &agent_blob,
                    &agent_key,
                    &agent_requests,
                )
                .await;
            }
        });

        let sftp_backend = MemorySftpServer::default();
        sftp_backend
            .files
            .lock()
            .await
            .insert("/root/hello".into(), b"hello-loopback".to_vec());
        let offered = Arc::new(AtomicUsize::new(0));
        let verified = Arc::new(AtomicUsize::new(0));
        let password = Arc::new(AtomicUsize::new(0));
        let handler = LoopbackSshHandler {
            expected_user: "synthetic-user".into(),
            expected_key: client_public,
            offered: Arc::clone(&offered),
            verified: Arc::clone(&verified),
            password: Arc::clone(&password),
            sftp: sftp_backend.clone(),
            channels: Arc::new(TokioMutex::new(HashMap::new())),
        };
        let (port, ssh_task) = start_loopback_ssh(host_key, handler).await;

        let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
        let known_good = known_hosts_dir.path().join("known_hosts_good");
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &host_public,
            &known_good,
        )
        .expect("record synthetic host key");
        let known_empty = known_hosts_dir.path().join("known_hosts_empty");
        std::fs::write(&known_empty, b"").expect("empty known_hosts");

        // Matching host key reaches the synthetic agent: enumeration, signing
        // and public-key authentication all succeed, then SFTP reads work.
        let mut agent = AgentClient::connect(agent_client_stream);
        let client = bounded_synthetic_agent_auth(port, &known_good, &mut agent)
            .await
            .expect("synthetic agent authenticates");
        assert!(
            verified.load(Ordering::Relaxed) >= 1,
            "synthetic agent must reach public-key authentication"
        );
        assert_eq!(password.load(Ordering::Relaxed), 0);
        assert_eq!(
            client
                .canonicalize("/root/hello")
                .await
                .expect("canonicalize over loopback SFTP")
                .as_str(),
            "/root/hello"
        );
        let mut reader = client
            .open_read("/root/hello", 0, None)
            .await
            .expect("open loopback file");
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .expect("read loopback file");
        assert_eq!(contents, b"hello-loopback");
        drop(client);

        // Unknown host key is rejected before the agent sees any request.
        let seen = agent_requests.load(Ordering::Relaxed);
        let mut agent = AgentClient::connect(tokio::io::duplex(256 * 1024).0);
        let error = match bounded_synthetic_agent_auth(port, &known_empty, &mut agent).await {
            Err(error) => error,
            Ok(_) => panic!("unknown host key must be rejected"),
        };
        assert!(
            error.contains("Unknown server key") || error.contains("known_hosts"),
            "{error}"
        );
        assert_eq!(agent_requests.load(Ordering::Relaxed), seen);

        ssh_task.abort();
        server_task.abort();
    }

    /// Windows-only synthetic named-pipe agent through the real
    /// `AgentClient::connect_named_pipe` transport: the isolated pipe server
    /// speaks the shared synthetic protocol, authentication goes through the
    /// shared production helper (via the private parameterized pipe helper
    /// with a short test timeout), and the existing loopback SSH fixture
    /// verifies the host key and the offered key. The real OpenSSH pipe,
    /// `SSH_AUTH_SOCK` and any user agent are never touched.
    #[cfg(windows)]
    #[tokio::test]
    async fn agent_authenticates_over_loopback_with_synthetic_named_pipe_agent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe = unique_synthetic_pipe_name("auth");
        assert_ne!(pipe, super::OPENSSH_AGENT_PIPE);
        assert!(!pipe.contains("openssh-ssh-agent"));

        let client_key = synthetic_ed25519(0x46, "synthetic-named-pipe-client");
        let client_public = client_key.public_key().clone();
        let key_blob = client_public.to_bytes().expect("synthetic public key blob");
        let host_key = synthetic_ed25519(0x47, "synthetic-named-pipe-host");
        let host_public = host_key.public_key().clone();

        let agent_key = client_key.clone();
        let agent_blob = key_blob.clone();
        let agent_requests = Arc::new(AtomicUsize::new(0));
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .expect("create isolated synthetic agent pipe");
        let pipe_task = tokio::spawn({
            let agent_requests = Arc::clone(&agent_requests);
            async move {
                let mut server = server;
                if server.connect().await.is_err() {
                    return;
                }
                run_synthetic_agent(&mut server, &agent_blob, &agent_key, &agent_requests).await;
            }
        });

        // Real named-pipe transport with a short test timeout; production
        // keeps the 5 second `AGENT_CONNECT_TIMEOUT` on the same helper.
        let mut agent = super::connect_agent_named_pipe(&pipe, Duration::from_millis(2000))
            .await
            .expect("synthetic named-pipe agent connects");

        let sftp_backend = MemorySftpServer::default();
        sftp_backend
            .files
            .lock()
            .await
            .insert("/root/hello".into(), b"hello-loopback".to_vec());
        let offered = Arc::new(AtomicUsize::new(0));
        let verified = Arc::new(AtomicUsize::new(0));
        let password = Arc::new(AtomicUsize::new(0));
        let handler = LoopbackSshHandler {
            expected_user: "synthetic-user".into(),
            expected_key: client_public,
            offered: Arc::clone(&offered),
            verified: Arc::clone(&verified),
            password: Arc::clone(&password),
            sftp: sftp_backend.clone(),
            channels: Arc::new(TokioMutex::new(HashMap::new())),
        };
        let (port, ssh_task) = start_loopback_ssh(host_key, handler).await;

        let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
        let known_good = known_hosts_dir.path().join("known_hosts_good");
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &host_public,
            &known_good,
        )
        .expect("record synthetic host key");
        let known_empty = known_hosts_dir.path().join("known_hosts_empty");
        std::fs::write(&known_empty, b"").expect("empty known_hosts");

        // Matching host key reaches the synthetic named-pipe agent, then SFTP
        // reads work over the same loopback fixture as the duplex test.
        let client = bounded_synthetic_agent_auth(port, &known_good, &mut agent)
            .await
            .expect("synthetic named-pipe agent authenticates");
        assert!(
            verified.load(Ordering::Relaxed) >= 1,
            "synthetic named-pipe agent must reach public-key authentication"
        );
        assert_eq!(password.load(Ordering::Relaxed), 0);
        assert_eq!(
            client
                .canonicalize("/root/hello")
                .await
                .expect("canonicalize over loopback SFTP")
                .as_str(),
            "/root/hello"
        );
        let mut reader = client
            .open_read("/root/hello", 0, None)
            .await
            .expect("open loopback file");
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .expect("read loopback file");
        assert_eq!(contents, b"hello-loopback");
        drop(client);

        // Unknown host key is rejected before the agent sees any new request,
        // reusing the same pipe-backed agent connection.
        offered.store(0, Ordering::Relaxed);
        verified.store(0, Ordering::Relaxed);
        password.store(0, Ordering::Relaxed);
        let seen = agent_requests.load(Ordering::Relaxed);
        let error = match bounded_synthetic_agent_auth(port, &known_empty, &mut agent).await {
            Err(error) => error,
            Ok(_) => panic!("unknown host key must be rejected"),
        };
        assert!(
            error.contains("Unknown server key") || error.contains("known_hosts"),
            "{error}"
        );
        assert_eq!(agent_requests.load(Ordering::Relaxed), seen);
        assert_eq!(offered.load(Ordering::Relaxed), 0);
        assert_eq!(verified.load(Ordering::Relaxed), 0);
        assert_eq!(password.load(Ordering::Relaxed), 0);

        ssh_task.abort();
        pipe_task.abort();
    }

    /// A busy synthetic pipe never blocks the caller: the production
    /// `connect_named_pipe` retry (50 ms poll, no deadline of its own) stays
    /// bounded behind the helper timeout. Uses an isolated pipe with a single
    /// instance held by a dummy client, so `ERROR_PIPE_BUSY` persists for the
    /// whole attempt without touching the real OpenSSH pipe.
    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipe_busy_connect_stays_bounded() {
        use std::time::Instant;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        // Production keeps its 5 second bound; the test only shortens the
        // deadline through the same private helper.
        assert_eq!(super::AGENT_CONNECT_TIMEOUT, Duration::from_secs(5));

        let pipe = unique_synthetic_pipe_name("busy");
        assert_ne!(pipe, super::OPENSSH_AGENT_PIPE);
        assert!(!pipe.contains("openssh-ssh-agent"));

        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&pipe)
            .expect("create isolated busy pipe");
        // Occupy the sole instance so the next open keeps hitting busy.
        let holder = ClientOptions::new()
            .open(&pipe)
            .expect("holder occupies synthetic pipe");
        server.connect().await.expect("holder connects");

        let start = Instant::now();
        let result = super::connect_agent_named_pipe(&pipe, Duration::from_millis(250)).await;
        let elapsed = start.elapsed();
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("busy synthetic pipe must not connect"),
        };
        assert!(error.contains("timed out"), "{error}");
        assert!(
            elapsed < Duration::from_secs(5),
            "busy connect stayed bounded, took {elapsed:?}"
        );

        drop(holder);
        drop(server);
    }
}
