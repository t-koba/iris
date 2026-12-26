use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use russh_sftp::client::{RawSftpSession, SftpSession};
use russh_sftp::protocol::{FileAttributes, Name, OpenFlags, StatusCode, VERSION};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::runtime::Handle as RuntimeHandle;
use tokio::task::JoinSet;
use tracing::debug;

use crate::RemoteTransportMapping;

mod adapter;
mod connection;
mod local_download;
mod pipeline;

pub use adapter::SftpAdapter;
use connection::test_lease;
pub use connection::SftpConnectionOptions;
use connection::{
    connect_ssh_with, open_sftp_channel, SftpConnectionLease, SftpTransferSession, SshHandle,
    KEEPALIVE_SECS, SFTP_PIPELINE_CHUNK_BYTES,
};
use pipeline::*;

#[cfg(all(test, unix))]
use local_download::open_cap_directory_nofollow;
#[cfg(test)]
use local_download::validate_download_entry_name_on;
use local_download::{
    open_cap_child_dir, open_local_directory, open_local_download_root,
    validate_download_entry_name, LocalStagingGuard,
};

pub use russh_sftp::client::error::Error as SftpError;
pub use russh_sftp::protocol::{FileAttributes as SftpMetadata, StatusCode as SftpStatusCode};

// SFTP v3 recommends support for packets carrying 32 KiB reads/writes.
const SFTP_READ_CHUNK_BYTES: usize = 32 * 1024;
pub const DEFAULT_SFTP_PIPELINE_DEPTH: usize = 8;
pub const MAX_SFTP_PIPELINE_DEPTH: usize = 16;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

    /// A mapping is user-configured, not an identity proof. Decline stale or
    /// inconsistent candidates before handing a stream to the destination.
    pub async fn open_mapped_read(
        &self,
        path: &str,
        size: u64,
        modified: std::time::SystemTime,
    ) -> Option<iris_core_domain::types::read_handle::ReadHandle> {
        let attrs = self.lstat(path).await.ok()?;
        let seconds = modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        if !attrs.file_type().is_file()
            || attrs.size != Some(size)
            || u64::from(attrs.mtime?) != seconds
        {
            return None;
        }
        Some(iris_core_domain::types::read_handle::ReadHandle {
            stream: Box::pin(self.open_read(path, 0, None).await.ok()?),
            content_length: Some(size),
            content_range: None,
        })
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

// Preserve readiness errors until the retry decision; server status text is not transport evidence.
enum SftpPlanError {
    Readiness(SftpError),
    Operation(String),
}

impl SftpPlanError {
    fn is_transport_failure(&self) -> bool {
        matches!(self, Self::Readiness(SftpError::IO(_) | SftpError::Timeout))
    }

    fn into_string(self) -> String {
        match self {
            Self::Readiness(error) => {
                format!("SFTP entry readiness check failed: {error}")
            }
            Self::Operation(error) => error,
        }
    }
}

impl From<String> for SftpPlanError {
    fn from(error: String) -> Self {
        Self::Operation(error)
    }
}

impl SftpPlanProgress {
    fn can_retry(&self, reused: bool, error: &SftpPlanError) -> bool {
        reused && !self.entry_started && error.is_transport_failure()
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
    let mut readiness_checked = lease.readiness_checked;
    let mut result = execute_sftp_entries(
        plan,
        lease.session(),
        lease.transfer_session(),
        pipeline_depth,
        &mut progress,
        &mut readiness_checked,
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
        readiness_checked = lease.readiness_checked;
        result = execute_sftp_entries(
            plan,
            lease.session(),
            lease.transfer_session(),
            pipeline_depth,
            &mut progress,
            &mut readiness_checked,
        )
        .await;
    }
    if result.is_ok() {
        lease.return_to_pool();
    } else {
        lease.close().await;
    }

    result.map_err(SftpPlanError::into_string)
}

fn normalize_pipeline_depth(requested: usize) -> usize {
    requested.clamp(DEFAULT_SFTP_PIPELINE_DEPTH, MAX_SFTP_PIPELINE_DEPTH)
}

impl RemoteDirCreateCache {
    fn pending_chain(&mut self, remote_path: &str) -> Vec<String> {
        remote_dir_chain(remote_path)
            .into_iter()
            .filter(|dir| self.attempted.insert(dir.clone()))
            .collect()
    }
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
