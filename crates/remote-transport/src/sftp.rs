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

    // Re-exported for `read_client` (`use super::*;`) so the existing
    // read-path fixture keeps the production and protocol names it relied
    // on when the inline test module owned them.
    pub(super) use super::*;
    pub(super) use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Status, Version};
    pub(super) use russh_sftp::server::StatusReply;
    pub(super) use unit_tests::support::{mapping_with_auth, memory_ok};

    #[path = "../unit_tests/mod.rs"]
    mod unit_tests;
}
