use std::future::Future;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use tokio_util::io::{InspectReader, StreamReader};
use tokio_util::sync::CancellationToken;

use russh_sftp::client::{rawsession::Limits, RawSftpSession};
use russh_sftp::protocol::SftpHandle as HandleId;
use russh_sftp::protocol::{FileAttributes, Name, OpenFlags, StatusCode, VERSION};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::runtime::Handle as RuntimeHandle;
mod adapter;
mod connection;
mod upload;
pub use upload::{StageUpload, StageUploadEvent, StageUploadTrace, StageUploadTransferParameters};

pub use adapter::SftpAdapter;
pub use connection::SftpConnectionOptions;
use connection::{connect_ssh_with, open_sftp_channel, SshHandle, KEEPALIVE_SECS};
pub use russh_sftp::client::error::Error as SftpError;
pub use russh_sftp::protocol::{FileAttributes as SftpMetadata, StatusCode as SftpStatusCode};

// SFTP v3 recommends support for packets carrying 32 KiB reads/writes.
const SFTP_READ_CHUNK_BYTES: usize = 32 * 1024;
const SFTP_READDIR_WINDOW: usize = 4;
const SFTP_LISTING_HEAD_SIZE: NonZeroUsize = NonZeroUsize::new(100).unwrap();

// Bound both request count and in-flight payload for negotiated sizes. A
// 256 KiB peer is limited to 64 requests by the 16 MiB budget; a 32 KiB peer
// can use 256 requests (8 MiB) to cover more round trips within the payload budget.
const TRANSFER_BUDGET_BYTES: usize = 16 * 1024 * 1024;

fn transfer_window(payload: usize) -> usize {
    const MAX_REQUESTS: usize = 256;
    (TRANSFER_BUDGET_BYTES / payload.max(1)).clamp(1, MAX_REQUESTS)
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Reusable SFTP connection. Cursors and readers keep it alive independently.
#[derive(Clone)]
pub struct SftpClient(Arc<SftpSession>);

fn validate_sftp_path(path: &str) -> Result<(), SftpError> {
    if path.contains('\0') || path.contains('\u{FFFD}') {
        return Err(SftpError::UnexpectedBehavior(
            "SFTP path contains an unsupported NUL or U+FFFD character".into(),
        ));
    }
    Ok(())
}

struct SftpSession {
    raw: RawSftpSession,
    closed: CancellationToken,
    timed_out: Arc<AtomicBool>,
    limits: Limits,
    fsync: bool,
    read_size: usize,
    ssh: Option<SshHandle>,
    runtime: RuntimeHandle,
    setup_timeout: std::time::Duration,
    // Retained only so a move upload can pool a separate verifier
    // connection on the same terms as this session. Test sessions have none.
    connection_options: Option<SftpConnectionOptions>,
    verifier: tokio::sync::Mutex<Option<SftpClient>>,
}

impl SftpSession {
    // SSH keepalives can succeed while its SFTP subsystem is stalled. Stop
    // admitting new work, but let existing handles finish and never replay
    // an uncertain operation. A file-specific STATUS is still a reply.
    fn reply<T>(&self, result: Result<T, SftpError>) -> Result<T, SftpError> {
        if matches!(result, Err(SftpError::Timeout)) {
            self.timed_out.store(true, Ordering::Relaxed);
        }
        result
    }
}

// SSH_FXP_DATA carries length, type, request ID and string length. WRITE
// also carries a length-prefixed handle and a 64-bit offset.
const DATA_HEADER: u64 = 4 + 1 + 4 + 4;

fn payload_size(packet: Option<u64>, payload: Option<u64>, header: u64) -> Option<usize> {
    let size = packet
        .unwrap_or(u64::MAX)
        .min(u64::from(
            russh_sftp::client::Config::default().max_packet_len,
        ))
        .saturating_sub(header)
        .min(payload.unwrap_or(SFTP_READ_CHUNK_BYTES as u64));
    (size != 0).then_some(size as usize)
}

impl SftpClient {
    /// No longer accepting new handles. Existing reads may still finish.
    pub fn is_retired(&self) -> bool {
        self.has_timed_out()
            || self.0.closed.is_cancelled()
            || self.0.ssh.as_ref().is_some_and(SshHandle::is_closed)
    }

    /// A request went unanswered, as distinct from an idle disconnect.
    pub fn has_timed_out(&self) -> bool {
        self.0.timed_out.load(Ordering::Relaxed)
    }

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
        Self::connect_inner(
            options,
            known_hosts_path,
            home_override,
            Arc::new(AtomicBool::new(false)),
        )
        .await
    }

    async fn connect_inner(
        options: &SftpConnectionOptions,
        known_hosts_path: Option<&Path>,
        home_override: Option<&Path>,
        timed_out: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        options.validate()?;
        tokio::time::timeout(options.setup_timeout, async {
            let ssh = connect_ssh_with(
                options,
                &options.resolved_username()?,
                known_hosts_path,
                home_override,
            )
            .await?;
            let stream = open_sftp_channel(&ssh).await?;
            Self::init_with_timeout(
                stream,
                Some(ssh),
                options.setup_timeout,
                timed_out,
                Some(options.clone()),
            )
            .await
            .map_err(|error| format!("failed to initialize SFTP session: {error}"))
        })
        .await
        .map_err(|_| "SFTP connection timed out".to_owned())?
    }

    #[cfg(test)]
    async fn init(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        ssh: Option<SshHandle>,
    ) -> Result<Self, SftpError> {
        Self::init_with_timeout(
            stream,
            ssh,
            SftpConnectionOptions::DEFAULT_SETUP_TIMEOUT,
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await
    }

    async fn init_with_timeout(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        ssh: Option<SshHandle>,
        setup_timeout: std::time::Duration,
        timed_out: Arc<AtomicBool>,
        connection_options: Option<SftpConnectionOptions>,
    ) -> Result<Self, SftpError> {
        // The peer can end just the SFTP subsystem. The raw session owns
        // both halves of the channel but exposes no liveness query. Signal
        // on EOF or when its workers release the stream after an error.
        let closed = CancellationToken::new();
        let mut guard = Some(closed.clone().drop_guard());
        let stream = InspectReader::new(stream, move |bytes| {
            if bytes.is_empty() {
                guard.take();
            }
        });
        let mut raw = RawSftpSession::new(stream);
        let hello = raw.init().await?;
        let version = hello.version;
        if version != VERSION {
            return Err(SftpError::UnexpectedBehavior(format!(
                "unsupported SFTP version {version}"
            )));
        }
        let supports_v1 = |name: &str| hello.extensions.get(name).is_some_and(|v| v == "1");
        let limits = if supports_v1(russh_sftp::extensions::LIMITS) {
            let limits = Limits::from(raw.limits().await?);
            raw.set_limits(limits);
            limits
        } else {
            Limits::default()
        };
        let read_size = payload_size(limits.packet_len, limits.read_len, DATA_HEADER)
            .ok_or_else(|| SftpError::Limited("no room for SFTP data".into()))?;
        raw.set_timeout(KEEPALIVE_SECS);
        Ok(Self(Arc::new(SftpSession {
            raw,
            closed,
            timed_out,
            limits,
            fsync: supports_v1(russh_sftp::extensions::FSYNC),
            read_size,
            ssh,
            runtime: RuntimeHandle::current(),
            setup_timeout,
            connection_options,
            verifier: tokio::sync::Mutex::new(None),
        })))
    }

    fn check_path(&self, path: &str) -> Result<(), SftpError> {
        validate_sftp_path(path)?;
        if self.is_retired() {
            return Err(SftpError::IO("SFTP session needs reconnecting".into()));
        }
        Ok(())
    }

    /// Resolve a path on the server (including symbolic links).
    pub async fn canonicalize(&self, path: &str) -> Result<String, SftpError> {
        self.check_path(path)?;
        let mut files = self
            .0
            .reply(self.0.raw.realpath(path).await)?
            .files
            .into_iter();
        let file = match (files.next(), files.next()) {
            (Some(file), None) => file,
            _ => return Err(SftpError::UnexpectedPacket),
        };
        validate_sftp_path(&file.filename)?;
        Ok(file.filename)
    }

    /// Fetch metadata, following the final symbolic link.
    pub async fn stat(&self, path: &str) -> Result<SftpMetadata, SftpError> {
        self.check_path(path)?;
        Ok(self.0.reply(self.0.raw.stat(path).await)?.attrs)
    }

    /// Fetch metadata without following a symbolic link in the final path component.
    pub async fn lstat(&self, path: &str) -> Result<SftpMetadata, SftpError> {
        self.check_path(path)?;
        Ok(self.0.reply(self.0.raw.lstat(path).await)?.attrs)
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
        let matches_mount = |attrs: &FileAttributes| {
            attrs.file_type().is_file()
                && attrs.size == Some(size)
                && attrs.mtime.map(u64::from) == Some(seconds)
        };
        if !matches_mount(&attrs) {
            return None;
        }
        let handle = Arc::new(self.open_handle(path, Some(OpenFlags::READ)).await.ok()?);
        // LSTAT rejects links, but the path may have changed before OPEN.
        let opened = self
            .0
            .reply(self.0.raw.fstat(handle.id.as_ref()?).await)
            .ok()?;
        if !matches_mount(&opened.attrs) {
            return None;
        }
        Some(handle.full_read(size))
    }

    /// Open an opaque cursor. No directory entries are fetched until `next_page`.
    pub async fn open_dir(&self, path: &str) -> Result<SftpDirCursor, SftpError> {
        Ok(SftpDirCursor {
            handle: self.open_handle(path, None).await?,
            pending: stream::FuturesOrdered::new(),
            entries: Default::default(),
            pipeline_enabled: false,
        })
    }

    /// Read at most `length` bytes starting at `offset`, stopping early at server EOF.
    /// `None` reads until EOF. Await CLOSE at end of stream; dropping a reader
    /// earlier schedules a best-effort CLOSE.
    pub async fn open_read(
        &self,
        path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<impl AsyncRead + Unpin + Send + 'static, SftpError> {
        let handle = self.open_handle(path, Some(OpenFlags::READ)).await?;
        let chunks = stream::try_unfold(
            (handle, offset, length),
            |(mut handle, offset, remaining)| async move {
                let length = remaining
                    .unwrap_or(u64::MAX)
                    .min(handle.session.read_size.min(SFTP_READ_CHUNK_BYTES) as u64);
                let data = if length == 0 {
                    Vec::new()
                } else {
                    handle.read(offset, length as u32).await?
                };
                if data.is_empty() {
                    handle.close().await?;
                    return Ok::<_, io::Error>(None);
                }
                let count = data.len() as u64;
                let next = offset.checked_add(count).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "SFTP read offset overflow")
                })?;
                Ok(Some((
                    Cursor::new(data),
                    (handle, next, remaining.map(|n| n - count)),
                )))
            },
        );
        Ok(StreamReader::new(Box::pin(chunks)))
    }

    // Keep awaiting OPEN after caller cancellation so a late handle is still closed.
    async fn open_handle(
        &self,
        path: &str,
        flags: Option<OpenFlags>,
    ) -> Result<SftpHandle, SftpError> {
        self.check_path(path)?;
        let session = Arc::clone(&self.0);
        let path = path.to_owned();
        self.0
            .runtime
            .spawn(async move {
                let reply = session.reply(match flags {
                    Some(flags) => session.raw.open(path, flags, FileAttributes::empty()).await,
                    None => session.raw.opendir(path).await,
                })?;
                Ok(SftpHandle {
                    id: Some(reply.handle),
                    session,
                })
            })
            .await
            .map_err(|error| SftpError::UnexpectedBehavior(error.to_string()))?
    }
}

struct SftpHandle {
    id: Option<HandleId>,
    session: Arc<SftpSession>,
}

impl SftpHandle {
    async fn close(&mut self) -> Result<(), SftpError> {
        if let Some(id) = self.id.take() {
            // raw.close sends before awaiting its reply. Do not retry an
            // uncertain close: the server may already have reused the ID.
            self.session.reply(self.session.raw.close(id).await)?;
        }
        Ok(())
    }
}

impl Drop for SftpHandle {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let session = Arc::clone(&self.session);
            self.session.runtime.spawn(async move {
                let _ = session.reply(session.raw.close(id).await);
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

/// Owns one server directory handle and a bounded ordered window of SFTP replies.
/// Dropping the cursor schedules a best-effort CLOSE.
pub struct SftpDirCursor {
    handle: SftpHandle,
    pending: stream::FuturesOrdered<BoxFuture<'static, Result<Name, SftpError>>>,
    entries: std::vec::IntoIter<russh_sftp::protocol::File>,
    pipeline_enabled: bool,
}

impl SftpDirCursor {
    fn queue_readdir_window(&mut self) {
        let Some(id) = self.handle.id.as_ref().cloned() else {
            return;
        };
        let count = if self.pipeline_enabled {
            SFTP_READDIR_WINDOW
        } else {
            1
        };
        for _ in 0..count {
            let session = Arc::clone(&self.handle.session);
            let id = id.clone();
            self.pending.push_back(Box::pin(async move {
                session.reply(session.raw.readdir(id).await)
            }));
        }
    }

    /// Return up to `limit` children (possibly fewer), in server order, excluding `.` and `..`.
    /// `None` indicates EOF. The first READDIR stays lazy; later pages use a bounded ordered
    /// request window. A canceled call can be resumed on this cursor without losing replies.
    pub async fn next_page(
        &mut self,
        limit: NonZeroUsize,
    ) -> Result<Option<Vec<SftpDirEntry>>, SftpError> {
        loop {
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

            self.entries = Default::default();
            if self.handle.id.is_none() {
                return Ok(None);
            }
            if self.pending.is_empty() {
                self.queue_readdir_window();
            }
            let Some(reply) = self.pending.next().await else {
                return Ok(None);
            };
            match reply {
                Ok(reply) if !reply.files.is_empty() => {
                    // Avoid speculative requests for small folders; a full head indicates more work.
                    self.pipeline_enabled |= reply.files.len() >= SFTP_LISTING_HEAD_SIZE.get();
                    self.entries = reply.files.into_iter();
                }
                Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                    self.pending = stream::FuturesOrdered::new();
                    self.handle.close().await?;
                    return Ok(None);
                }
                Err(error) => {
                    // Also close on error: a failed READDIR may have already advanced the cursor.
                    self.pending = stream::FuturesOrdered::new();
                    let _ = self.handle.close().await;
                    return Err(error);
                }
                Ok(_) => {
                    self.pending = stream::FuturesOrdered::new();
                    let _ = self.handle.close().await;
                    return Err(SftpError::UnexpectedPacket);
                }
            }
        }
    }

    /// Close immediately without reading remaining pages; report the server's close result.
    pub async fn close(mut self) -> Result<(), SftpError> {
        self.pending = stream::FuturesOrdered::new();
        self.handle.close().await
    }
}

impl Drop for SftpDirCursor {
    fn drop(&mut self) {
        // Cancel outstanding READDIRs before SftpHandle schedules CLOSE.
        self.pending = stream::FuturesOrdered::new();
    }
}

impl SftpHandle {
    async fn read(&self, offset: u64, length: u32) -> Result<Vec<u8>, SftpError> {
        let id = self.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
        match self
            .session
            .reply(self.session.raw.read(id, offset, length).await)
        {
            Ok(data) if !data.data.is_empty() && data.data.len() <= length as usize => {
                Ok(data.data)
            }
            Ok(_) => Err(SftpError::UnexpectedPacket),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    async fn finish_transfer(self: Arc<Self>) -> io::Result<()> {
        Arc::try_unwrap(self)
            .map_err(|_| io::Error::other("SFTP handle still in use"))?
            .close()
            .await?;
        Ok(())
    }

    fn full_read(self: Arc<Self>, size: u64) -> iris_core_domain::types::read_handle::ReadHandle {
        // Buffered retains its handle even after exhaustion. Release it and
        // finish CLOSE before EOF so the next OPEN can reuse the quota.
        let chunks = Arc::clone(&self).transfer_chunks(size, None);
        let reads = stream::try_unfold((self, chunks), |(handle, mut chunks)| async move {
            if let Some(chunk) = chunks.next().await {
                return Ok::<_, io::Error>(Some((chunk?, (handle, chunks))));
            }
            drop(chunks);
            handle.finish_transfer().await?;
            Ok(None)
        });
        iris_core_domain::types::read_handle::ReadHandle {
            stream: Box::pin(StreamReader::new(reads)),
            content_length: Some(size),
            content_range: None,
        }
    }

    // Poll ranges together rather than letting a task per packet scramble the
    // request sequence. The session drives queued I/O while the consumer is
    // busy. Dropping the reader drops all outstanding request futures.
    // During upload no READ is issued for a range whose WRITE
    // has not been acknowledged yet. `acked` is the contiguous acknowledged
    // prefix on the writing channel; one offset stream gates ranges before
    // bounded read futures so each watch update has a single waiter rather
    // than waking one receiver per in-flight range.
    fn transfer_chunks(
        self: Arc<Self>,
        size: u64,
        acked: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> impl stream::Stream<Item = io::Result<Cursor<Vec<u8>>>> + Unpin {
        let read_size = self.session.read_size;
        let window = transfer_window(read_size);
        let offsets = (0..size).step_by(read_size).chain([size]);
        let offsets = Box::pin(stream::try_unfold(
            (offsets, acked),
            move |(mut offsets, mut gate)| async move {
                let Some(offset) = offsets.next() else {
                    return Ok::<_, io::Error>(None);
                };
                if let Some(gate) = gate.as_mut() {
                    let end = offset.saturating_add(read_size as u64).min(size);
                    let ready = gate.wait_for(|prefix| *prefix >= end).await;
                    if ready.is_err() {
                        return Err(io::Error::other("upload acknowledgement closed"));
                    }
                }
                Ok(Some((offset, (offsets, gate))))
            },
        ));
        offsets
            .map(move |offset| {
                let handle = Arc::clone(&self);
                async move { handle.transfer_chunk(offset?, size).await.map(Cursor::new) }
            })
            .buffered(window)
    }

    async fn transfer_chunk(&self, offset: u64, size: u64) -> io::Result<Vec<u8>> {
        let length = (size - offset).min(self.session.read_size as u64) as usize;
        // The last request checks EOF, including for an initially empty file.
        let mut data = self.read(offset, length.max(1) as u32).await?;
        if data.len() > length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SFTP source grew",
            ));
        }
        while data.len() < length {
            if data.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let more = self
                .read(offset + data.len() as u64, (length - data.len()) as u32)
                .await?;
            if more.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            data.extend_from_slice(&more);
        }
        Ok(data)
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
