//! Process-session storage for Undo payloads. Keys stay in memory and are never recovered.
//!
//! Each frame is a little-endian u32 plaintext length, followed by that many ciphertext
//! bytes and a 16-byte ChaCha20-Poly1305 tag. The length is associated data. The nonce is
//! four zero bytes followed by a big-endian u64 frame index, starting at zero under a
//! fresh key per snapshot. Data frames hold 1 to 65,536 bytes; an authenticated
//! zero-length frame must be followed by physical EOF. At most u64::MAX frames, including
//! the end frame, are allowed so the nonce counter cannot wrap.
//!
//! Capture streams bounded chunks from an async reader into Tokio file I/O without
//! buffering whole files or writing plaintext. Replay is an async reader that decrypts
//! and authenticates frames streaming from Tokio file I/O and can be boxed directly
//! into a transfer [`ReadHandle`](iris_core_domain::types::read_handle::ReadHandle).
//! The lease exposes the exact plaintext length for transfer `content_length`.
//! Concurrent captures share an operation read guard; shutdown takes the write guard
//! and returns `WouldBlock` while any capture or replay is in flight, so it never
//! races an in-flight capture. No paths or keys are logged.

use iris_core_domain::types::read_handle::ReadHandle;
use ring::{aead, rand};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const PREFIX: &str = "iris-undo-snapshots-";
const NAME_SUFFIX: usize = 24;
const OWNER: &str = "owner.lock";

#[derive(Clone)]
pub(crate) struct SnapshotStore(Arc<Session>);

struct Session {
    dir: PathBuf,
    owner: Mutex<Option<Arc<File>>>,
    ops: Arc<tokio::sync::RwLock<()>>,
}

#[derive(Clone)]
pub(crate) struct SnapshotLease(Arc<Snapshot>);

impl std::fmt::Debug for SnapshotLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotLease")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

struct Snapshot {
    path: PathBuf,
    key: aead::LessSafeKey,
    len: u64,
    session: Arc<Session>,
}

impl SnapshotStore {
    pub(crate) fn new() -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    pub(crate) fn new_in(base: &Path) -> io::Result<Self> {
        let root = private_root(&std::path::absolute(base)?)?;
        let _gate = lock_gate(&root)?;
        reap_stale(&root)?;

        let mut builder = tempfile::Builder::new();
        builder.prefix(PREFIX).rand_bytes(NAME_SUFFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(root).map_err(without_path)?;
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join(OWNER))?;
        owner.lock()?;
        Ok(Self(Arc::new(Session {
            dir: dir.keep(),
            owner: Mutex::new(Some(Arc::new(owner))),
            ops: Arc::new(tokio::sync::RwLock::new(())),
        })))
    }

    /// Stream `source` into a new encrypted snapshot without buffering the whole
    /// payload. Holds an operation read guard so concurrent captures proceed while
    /// [`shutdown`](Self::shutdown) reports `WouldBlock` instead of racing.
    #[allow(
        clippy::await_holding_lock,
        reason = "operation guard must span async I/O to exclude shutdown"
    )]
    pub(crate) async fn capture<R>(&self, mut source: R) -> io::Result<SnapshotLease>
    where
        R: AsyncRead + Unpin,
    {
        let session = self.0.clone();
        let _op = session.ops.read().await;
        if session.owner()?.is_none() {
            return Err(closed());
        }
        let key = rand::generate::<[u8; 32]>(&rand::SystemRandom::new())
            .map_err(|_| io::Error::other("undo snapshot key generation failed"))?
            .expose();
        let key = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key)
            .map(aead::LessSafeKey::new)
            .map_err(|_| io::Error::other("undo snapshot key initialization failed"))?;

        let mut draft = create_snapshot_file(&session.dir).await?;
        let mut buf = vec![0u8; CHUNK];
        let mut index: u64 = 0;
        let mut total: u64 = 0;
        loop {
            let mut len = 0usize;
            while len < CHUNK {
                match source.read(&mut buf[len..]).await {
                    Ok(0) => break,
                    Ok(n) => len += n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
            total = total
                .checked_add(len as u64)
                .ok_or_else(|| io::Error::other("undo snapshot too large"))?;
            let header = (len as u32).to_le_bytes();
            let tag = key
                .seal_in_place_separate_tag(
                    nonce(&mut index)?,
                    aead::Aad::from(header),
                    &mut buf[..len],
                )
                .map_err(|_| io::Error::other("undo snapshot encryption failed"))?;
            draft.file_mut().write_all(&header).await?;
            draft.file_mut().write_all(&buf[..len]).await?;
            draft.file_mut().write_all(tag.as_ref()).await?;
            if len == 0 {
                break;
            }
        }
        draft.file_mut().flush().await?;
        let path = draft.persist();
        Ok(SnapshotLease(Arc::new(Snapshot {
            path,
            key,
            len: total,
            session: session.clone(),
        })))
    }

    /// Final teardown after the GUI executor stops.
    pub(crate) fn close(&self) -> io::Result<()> {
        self.0.close()
    }

    /// Remove the session and invalidate all leases. If a capture or reader is in
    /// flight, returns `WouldBlock`; retry after it completes so deletion also
    /// works on Windows. If directory removal fails, startup cleanup can retry it.
    #[cfg(test)]
    pub(crate) async fn shutdown(&self) -> io::Result<()> {
        self.0.shutdown_async().await
    }
}

impl Session {
    fn owner(&self) -> io::Result<std::sync::MutexGuard<'_, Option<Arc<File>>>> {
        self.owner
            .lock()
            .map_err(|_| io::Error::other("undo snapshot session lock poisoned"))
    }

    #[cfg(test)]
    async fn shutdown_async(&self) -> io::Result<()> {
        let _write = self.ops.try_write().map_err(|_| would_block())?;
        let dir = self.dir.clone();
        {
            let mut owner = self.owner()?;
            let Some(handle) = owner.as_ref() else {
                return if dir.try_exists()? {
                    Err(io::Error::other(
                        "undo snapshot session still awaits cleanup",
                    ))
                } else {
                    Ok(())
                };
            };
            if Arc::strong_count(handle) > 1 {
                return Err(would_block());
            }
            // Close the owner handle before deletion on Windows. The gate still
            // excludes all other setup and cleanup until removal finishes.
            // The operation write guard excludes new captures/readers until the
            // directory is gone and the owner is cleared.
            drop(owner.take());
        }
        let root = dir.parent().ok_or_else(closed)?.to_owned();
        let _gate = lock_gate(&root)?;
        match tokio::fs::remove_dir_all(&dir).await {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn close(&self) -> io::Result<()> {
        // Best-effort synchronous cleanup for `Drop`: never block on in-flight
        // async operations, leave the directory for startup cleanup instead.
        let Ok(_write) = self.ops.try_write() else {
            return Err(would_block());
        };
        let mut owner = self.owner()?;
        let Some(handle) = owner.as_ref() else {
            return if self.dir.try_exists()? {
                Err(io::Error::other(
                    "undo snapshot session still awaits cleanup",
                ))
            } else {
                Ok(())
            };
        };
        if Arc::strong_count(handle) > 1 {
            return Err(would_block());
        }
        let root = self.dir.parent().ok_or_else(closed)?;
        let _gate = lock_gate(root)?;
        // Close the owner handle before deletion on Windows. The gate still excludes
        // all other setup and cleanup until removal finishes.
        drop(owner.take());
        remove_session(&self.dir)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Ok(owner) = self.session.owner() {
            if owner.is_some() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

impl SnapshotLease {
    #[cfg(test)]
    pub(crate) fn test_path(&self) -> &Path {
        &self.0.path
    }

    /// Exact plaintext length, for transfer `content_length`.
    pub(crate) fn len(&self) -> u64 {
        self.0.len
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.len == 0
    }

    /// Open an independent sequential reader. Read to EOF to verify the whole snapshot.
    /// Holds an operation read guard so shutdown reports `WouldBlock` while open.
    #[allow(
        clippy::await_holding_lock,
        reason = "operation guard must span open to close the shutdown race"
    )]
    pub(crate) async fn reader(&self) -> io::Result<SnapshotReader> {
        let session = self.0.session.clone();
        let op = session.ops.clone().read_owned().await;
        let handle = session.owner()?.as_ref().ok_or_else(closed)?.clone();
        let file = match tokio::fs::File::open(&self.0.path).await {
            Ok(file) => file,
            Err(err) => return Err(err),
        };
        // `op` must be moved into the reader; on open failure it is dropped above.
        Ok(SnapshotReader {
            file,
            _op: op,
            _owner: handle,
            _lease: self.clone(),
            buf: vec![0u8; CHUNK + TAG],
            pending: 0..0,
            header: [0u8; 4],
            header_filled: 0,
            body_needed: None,
            body_filled: 0,
            awaiting_eof: false,
            index: 0,
            finished: false,
            failed: false,
        })
    }

    /// Replay handle for transfer restores: async stream plus exact length.
    pub(crate) async fn read_handle(&self) -> io::Result<ReadHandle> {
        let reader = self.reader().await?;
        Ok(ReadHandle {
            stream: Box::pin(reader),
            content_length: Some(self.len()),
            content_range: None,
        })
    }
}

pub(crate) struct SnapshotReader {
    // Close the file before allowing shutdown or releasing the last lease.
    file: tokio::fs::File,
    _op: tokio::sync::OwnedRwLockReadGuard<()>,
    _owner: Arc<File>,
    _lease: SnapshotLease,
    buf: Vec<u8>,
    pending: Range<usize>,
    header: [u8; 4],
    header_filled: usize,
    body_needed: Option<usize>,
    body_filled: usize,
    awaiting_eof: bool,
    index: u64,
    finished: bool,
    failed: bool,
}

impl AsyncRead for SnapshotReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(corrupt()));
        }
        if this.finished {
            return Poll::Ready(Ok(()));
        }
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if !this.pending.is_empty() {
                let n = out.remaining().min(this.pending.len());
                out.put_slice(&this.buf[this.pending.start..this.pending.start + n]);
                this.pending.start += n;
                return Poll::Ready(Ok(()));
            }
            if this.awaiting_eof {
                let mut one = [0u8; 1];
                let mut probe = ReadBuf::new(&mut one);
                match Pin::new(&mut this.file).poll_read(cx, &mut probe) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => {
                        this.failed = true;
                        return Poll::Ready(Err(err));
                    }
                    Poll::Ready(Ok(())) => {
                        if probe.filled().is_empty() {
                            this.finished = true;
                            this.awaiting_eof = false;
                            return Poll::Ready(Ok(()));
                        }
                        this.failed = true;
                        return Poll::Ready(Err(corrupt()));
                    }
                }
            }
            if this.body_needed.is_none() && this.header_filled < 4 {
                let n = {
                    let slice = &mut this.header[this.header_filled..];
                    let mut head = ReadBuf::new(slice);
                    match Pin::new(&mut this.file).poll_read(cx, &mut head) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => {
                            this.failed = true;
                            return Poll::Ready(Err(err));
                        }
                        Poll::Ready(Ok(())) => head.filled().len(),
                    }
                };
                if n == 0 {
                    this.failed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "invalid undo snapshot frame",
                    )));
                }
                this.header_filled += n;
                if this.header_filled < 4 {
                    continue;
                }
                let len = u32::from_le_bytes(this.header) as usize;
                if len > CHUNK {
                    this.failed = true;
                    return Poll::Ready(Err(corrupt()));
                }
                this.body_needed = Some(len + TAG);
                this.body_filled = 0;
                continue;
            }
            if let Some(needed) = this.body_needed {
                if this.body_filled < needed {
                    let n = {
                        let slice = &mut this.buf[this.body_filled..needed];
                        let mut body = ReadBuf::new(slice);
                        match Pin::new(&mut this.file).poll_read(cx, &mut body) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(err)) => {
                                this.failed = true;
                                return Poll::Ready(Err(err));
                            }
                            Poll::Ready(Ok(())) => body.filled().len(),
                        }
                    };
                    if n == 0 {
                        this.failed = true;
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "invalid undo snapshot frame",
                        )));
                    }
                    this.body_filled += n;
                    if this.body_filled < needed {
                        continue;
                    }
                    let len = needed - TAG;
                    let header = this.header;
                    let nonce = match nonce(&mut this.index) {
                        Ok(nonce) => nonce,
                        Err(err) => {
                            this.failed = true;
                            return Poll::Ready(Err(err));
                        }
                    };
                    let body = &mut this.buf[..needed];
                    if this
                        ._lease
                        .0
                        .key
                        .open_in_place(nonce, aead::Aad::from(header), body)
                        .is_err()
                    {
                        this.failed = true;
                        return Poll::Ready(Err(corrupt()));
                    }
                    if len == 0 {
                        this.awaiting_eof = true;
                        this.header_filled = 0;
                        this.body_needed = None;
                        this.body_filled = 0;
                        continue;
                    }
                    this.pending = 0..len;
                    this.header_filled = 0;
                    this.body_needed = None;
                    this.body_filled = 0;
                    continue;
                }
            }
        }
    }
}

struct SnapshotDraft {
    path: PathBuf,
    file: Option<tokio::fs::File>,
    keep: bool,
}

impl SnapshotDraft {
    fn file_mut(&mut self) -> &mut tokio::fs::File {
        self.file.as_mut().expect("snapshot draft remains open")
    }

    fn persist(mut self) -> PathBuf {
        self.file.take();
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for SnapshotDraft {
    fn drop(&mut self) {
        // Close before unlinking so canceled captures are removed on Windows too.
        self.file.take();
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn create_snapshot_file(dir: &Path) -> io::Result<SnapshotDraft> {
    loop {
        let suffix = random_suffix()?;
        let candidate = dir.join(format!(".snap-{suffix}.tmp"));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        match options.open(&candidate).await {
            Ok(file) => {
                return Ok(SnapshotDraft {
                    path: candidate,
                    file: Some(file),
                    keep: false,
                });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn random_suffix() -> io::Result<String> {
    let bytes = rand::generate::<[u8; 16]>(&rand::SystemRandom::new())
        .map_err(|_| io::Error::other("undo snapshot file creation failed"))?
        .expose();
    let mut suffix = String::with_capacity(32);
    for byte in bytes {
        suffix.push_str(&format!("{byte:02x}"));
    }
    Ok(suffix)
}

fn nonce(index: &mut u64) -> io::Result<aead::Nonce> {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&index.to_be_bytes());
    *index = index
        .checked_add(1)
        .ok_or_else(|| io::Error::other("undo snapshot frame limit reached"))?;
    Ok(aead::Nonce::assume_unique_for_key(bytes))
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "undo snapshot session closed")
}

fn would_block() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "undo snapshot reader still open")
}

fn corrupt() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid undo snapshot frame")
}

// Tempfile errors carry the filename; propagate only the kind.
fn without_path(error: io::Error) -> io::Error {
    error.kind().into()
}

// Use a dedicated namespace under the OS temp directory. On Unix the base can be
// shared, so scope the namespace by the owner of a file we just created and verify
// its ownership and privacy before using it. Windows uses the user's temp ACLs.
fn private_root(base: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let (root, uid) = {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let uid = tempfile::tempfile_in(base)
            .map_err(without_path)?
            .metadata()?
            .uid();
        builder.mode(0o700);
        (base.join(format!("iris-undo-snapshot-store-{uid}")), uid)
    };
    #[cfg(not(unix))]
    let root = base.join("iris-undo-snapshot-store");
    match builder.create(&root) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err),
    }
    let metadata = root.symlink_metadata()?;
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() == uid && metadata.mode() & 0o077 == 0
    };
    #[cfg(not(unix))]
    let private = true;
    if !private || !metadata.is_dir() || !plain_entry(&metadata) {
        return Err(unsafe_storage());
    }
    Ok(root)
}

fn unsafe_storage() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "unsafe undo snapshot storage",
    )
}

fn plain_entry(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: includes junctions as well as symlinks.
        metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

// The stable gate file stays in the private namespace. Unlinking it could split
// waiters across two locks. Sessions themselves have independent lifetime locks.
fn lock_gate(root: &Path) -> io::Result<File> {
    let path = root.join("sessions.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let gate = match options.clone().create_new(true).open(&path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = path.symlink_metadata()?;
            if !metadata.is_file() || !plain_entry(&metadata) {
                return Err(unsafe_storage());
            }
            options.open(path)?
        }
        result => result?,
    };
    gate.lock()?;
    Ok(gate)
}

// Called only under the gate. A missing owner file means creation or removal was
// interrupted, not that a live session has yet to lock its file.
fn reap_stale(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)?.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
            continue;
        };
        if suffix.len() != NAME_SUFFIX || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let dir = entry.path();
        if !dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && plain_entry(&m))
        {
            continue;
        }
        let marker = dir.join(OWNER);
        match marker.symlink_metadata() {
            Ok(m) if m.is_file() && plain_entry(&m) => {
                let Ok(file) = OpenOptions::new().read(true).write(true).open(marker) else {
                    continue;
                };
                if file.try_lock().is_err() {
                    continue;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            _ => continue,
        }
        // A failure here must not prevent a new session (e.g. transient locks).
        let _ = remove_session(&dir);
    }
    Ok(())
}

fn remove_session(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests;
