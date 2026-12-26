use std::future::Future;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use russh_sftp::client::RawSftpSession;
use russh_sftp::protocol::{FileAttributes, Name, OpenFlags, StatusCode, VERSION};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::runtime::Handle as RuntimeHandle;
mod adapter;
mod connection;

pub use adapter::SftpAdapter;
pub use connection::SftpConnectionOptions;
use connection::{connect_ssh_with, open_sftp_channel, SshHandle, KEEPALIVE_SECS};
pub use russh_sftp::client::error::Error as SftpError;
pub use russh_sftp::protocol::{FileAttributes as SftpMetadata, StatusCode as SftpStatusCode};

// SFTP v3 recommends support for packets carrying 32 KiB reads/writes.
const SFTP_READ_CHUNK_BYTES: usize = 32 * 1024;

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
