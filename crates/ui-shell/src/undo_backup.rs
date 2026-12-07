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
mod tests {
    use super::*;
    use std::future::Future;
    use tokio::sync::oneshot;

    async fn read_all(mut reader: SnapshotReader) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await?;
        Ok(out)
    }

    #[tokio::test]
    async fn streams_multiple_chunks_and_empty_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let payload: Vec<_> = (0..=250u8).cycle().take(CHUNK * 2 + 15).collect();
        // Chain uneven input segments and read back in small pieces across frame boundaries.
        let (first, rest) = payload.split_at(CHUNK - 7);
        let combined: Vec<u8> = first.iter().chain(rest.iter()).copied().collect();
        let lease = store.capture(&combined[..]).await.unwrap();
        assert_eq!(lease.len(), (CHUNK * 2 + 15) as u64);
        let mut reader = lease.reader().await.unwrap();
        for expected in payload.chunks(333) {
            let mut out = vec![0u8; expected.len()];
            reader.read_exact(&mut out).await.unwrap();
            assert_eq!(&out, expected);
        }
        let mut eof = [0u8; 1];
        assert_eq!(reader.read(&mut eof).await.unwrap(), 0);
        let empty = store.capture(tokio::io::empty()).await.unwrap();
        // Empty payload through the async API.
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
        let mut empty_reader = empty.reader().await.unwrap();
        assert_eq!(empty_reader.read(&mut eof).await.unwrap(), 0);
        // Empty replay through the transfer handle carries zero length.
        let handle = empty.read_handle().await.unwrap();
        assert_eq!(handle.content_length, Some(0));
        assert!(handle.content_range.is_none());
    }

    // `std::io::empty` is sync; provide an async empty for capture tests.
    struct EmptyAsync;
    impl AsyncRead for EmptyAsync {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn async_empty_capture_has_zero_length() {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let lease = store.capture(EmptyAsync).await.unwrap();
        assert_eq!(lease.len(), 0);
    }

    #[tokio::test]
    async fn canceling_capture_unlinks_partial_ciphertext() {
        struct StallAfterChunk {
            sent: bool,
            started: Option<oneshot::Sender<()>>,
            release: oneshot::Receiver<()>,
        }

        impl AsyncRead for StallAfterChunk {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buffer: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if !self.sent {
                    let bytes = vec![0x5a; buffer.remaining()];
                    buffer.put_slice(&bytes);
                    self.sent = true;
                    return Poll::Ready(Ok(()));
                }
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                match Pin::new(&mut self.release).poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(_) => Poll::Ready(Ok(())),
                }
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let dir = store.0.dir.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let capture_store = store.clone();
        let task = tokio::spawn(async move {
            capture_store
                .capture(StallAfterChunk {
                    sent: false,
                    started: Some(started_tx),
                    release: release_rx,
                })
                .await
        });
        started_rx.await.unwrap();
        assert_eq!(
            fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(".snap-"))
                .count(),
            1,
            "the capture should have written an encrypted frame before stalling"
        );

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            fs::read_dir(&dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(".snap-"))
                .count(),
            0,
            "canceling a capture must not leave a ciphertext file behind"
        );
        drop(release_tx);
    }

    #[tokio::test]
    async fn same_plaintext_is_stored_as_distinct_ciphertext() {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let marker = b"synthetic overwrite payload, not for disk";
        let payload = marker.repeat(100);
        let first = store.capture(&payload[..]).await.unwrap();
        let second = store.capture(&payload[..]).await.unwrap();
        assert_eq!(first.len(), payload.len() as u64);
        assert_eq!(second.len(), payload.len() as u64);
        let a = fs::read(&first.0.path).unwrap();
        let b = fs::read(&second.0.path).unwrap();
        assert!(!a.windows(marker.len()).any(|window| window == marker));
        assert!(!b.windows(marker.len()).any(|window| window == marker));
        assert_ne!(a, b);
        // Replay through the transfer handle preserves bytes and length.
        let handle = first.read_handle().await.unwrap();
        assert_eq!(handle.content_length, Some(payload.len() as u64));
        assert!(handle.content_range.is_none());
        let mut stream = handle.stream;
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, payload);
    }

    #[tokio::test]
    async fn rejects_tampered_truncated_reordered_and_extended_streams() {
        use tokio::io::AsyncReadExt as _;
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let source: Vec<u8> = std::iter::repeat_n(7u8, 2 * CHUNK).collect();
        let lease = store.capture(&source[..]).await.unwrap();
        assert_eq!(lease.len(), (2 * CHUNK) as u64);
        let raw = fs::read(&lease.0.path).unwrap();
        let mut flipped = raw.clone();
        flipped[4] ^= 1;
        let mut bad_header = raw.clone();
        bad_header[0] = 1; // CHUNK + 1, must be rejected before reading its body.
        let mut extended = raw.clone();
        extended.push(0);
        let frame = 4 + CHUNK + TAG;
        let reordered = [&raw[frame..2 * frame], &raw[..frame], &raw[2 * frame..]].concat();
        for (bytes, kind) in [
            (&flipped[..], io::ErrorKind::InvalidData),
            (&bad_header[..], io::ErrorKind::InvalidData),
            (&reordered[..], io::ErrorKind::InvalidData),
            (&raw[..raw.len() - 1], io::ErrorKind::UnexpectedEof),
            (&raw[..2 * frame], io::ErrorKind::UnexpectedEof),
            (&extended[..], io::ErrorKind::InvalidData),
        ] {
            fs::write(&lease.0.path, bytes).unwrap();
            let mut reader = lease.reader().await.unwrap();
            let mut sink = tokio::io::sink();
            assert_eq!(
                tokio::io::copy(&mut reader, &mut sink)
                    .await
                    .unwrap_err()
                    .kind(),
                kind
            );
            let mut probe = [0u8; 1];
            assert_eq!(
                reader.read(&mut probe).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[tokio::test]
    async fn last_lease_unlinks_ciphertext_and_reader_pins_lease() {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let lease = store.capture(&b"data"[..]).await.unwrap();
        assert_eq!(lease.len(), 4);
        let path = lease.0.path.to_path_buf();
        let copy = lease.clone();
        drop(lease);
        assert!(path.is_file());
        let mut reader = copy.reader().await.unwrap();
        drop(copy);
        assert!(path.is_file());
        assert_eq!(
            tokio::io::copy(&mut reader, &mut tokio::io::sink())
                .await
                .unwrap(),
            4
        );
        drop(reader);
        assert!(!path.exists());
        let dir = store.0.dir.clone();
        drop(store);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn explicit_shutdown_removes_directory_and_invalidates_leases() {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let lease = store.capture(&b"data"[..]).await.unwrap();
        let reader = lease.reader().await.unwrap();
        assert_eq!(
            store.shutdown().await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(reader);
        store.shutdown().await.unwrap();
        assert!(!store.0.dir.exists());
        assert!(lease.reader().await.is_err());
        assert!(store.capture(&b"data"[..]).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_storage_permissions_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let lease = store.capture(&b"data"[..]).await.unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.0.dir.parent().unwrap()), 0o700);
        assert_eq!(mode(&store.0.dir), 0o700);
        assert_eq!(mode(&lease.0.path), 0o600);
    }

    struct GateReader {
        entered: Option<oneshot::Sender<()>>,
        release: oneshot::Receiver<()>,
        payload: Vec<u8>,
        pos: usize,
        released: bool,
    }

    impl AsyncRead for GateReader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if !this.released {
                match Pin::new(&mut this.release).poll(cx) {
                    Poll::Pending => {
                        if let Some(tx) = this.entered.take() {
                            let _ = tx.send(());
                        }
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok(())) => this.released = true,
                    Poll::Ready(Err(_)) => this.released = true,
                }
            }
            if this.pos >= this.payload.len() {
                return Poll::Ready(Ok(()));
            }
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let n = buf.remaining().min(this.payload.len() - this.pos);
            buf.put_slice(&this.payload[this.pos..this.pos + n]);
            this.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn shutdown_returns_would_block_while_capture_in_flight_and_concurrent_captures_proceed()
    {
        let temp = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new_in(temp.path()).unwrap();
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = GateReader {
            entered: Some(entered_tx),
            release: release_rx,
            payload: b"hello race".to_vec(),
            pos: 0,
            released: false,
        };
        let gated_store = store.clone();
        let gated = tokio::spawn(async move { gated_store.capture(gate).await });
        // The gated capture signals once it is inside its first read, which happens
        // only after it holds the operation read guard.
        entered_rx.await.unwrap();
        // A second capture shares the read guard and must still proceed.
        let concurrent = store.capture(&b"concurrent"[..]).await.unwrap();
        assert_eq!(concurrent.len(), 10);
        assert_eq!(
            read_all(concurrent.reader().await.unwrap()).await.unwrap(),
            b"concurrent"
        );
        // Shutdown must not race the in-flight capture: it reports WouldBlock.
        assert_eq!(
            store.shutdown().await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Releasing the gate lets the first capture finish with its exact length.
        release_tx.send(()).unwrap();
        let first = gated.await.unwrap().unwrap();
        assert_eq!(first.len(), 10);
        assert_eq!(
            read_all(first.reader().await.unwrap()).await.unwrap(),
            b"hello race"
        );
        let handle = first.read_handle().await.unwrap();
        assert_eq!(handle.content_length, Some(10));
        let mut stream = handle.stream;
        let mut out = Vec::new();
        use tokio::io::AsyncReadExt as _;
        stream.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"hello race");
        // Once captures and replays drain, shutdown succeeds and the session closes.
        drop(stream);
        drop(first);
        drop(concurrent);
        store.shutdown().await.unwrap();
        assert!(store.capture(&b"late"[..]).await.is_err());
    }

    #[tokio::test]
    async fn startup_reaps_crashed_sessions_but_leaves_live_and_unrelated_paths() {
        const CRASH_FIXTURE: &str = "IRIS_UNDO_BACKUP_TEST_CRASH_BASE";
        if let Some(base) = std::env::var_os(CRASH_FIXTURE) {
            let store = SnapshotStore::new_in(Path::new(&base)).unwrap();
            let payload: Vec<u8> = b"crash fixture".to_vec();
            let _lease = store.capture(&payload[..]).await.unwrap();
            std::process::exit(0); // Simulate process loss without any destructors.
        }

        let temp = tempfile::tempdir().unwrap();
        let live = SnapshotStore::new_in(temp.path()).unwrap();
        let live_payload: Vec<u8> = b"keep".to_vec();
        let live_lease = live.capture(&live_payload[..]).await.unwrap();
        let root = live.0.dir.parent().unwrap().to_owned();
        let interrupted = root.join(format!("{PREFIX}{}", "0".repeat(NAME_SUFFIX)));
        fs::create_dir(&interrupted).unwrap(); // No owner file yet.
        let unrelated = root.join(format!("{PREFIX}notes"));
        fs::create_dir(&unrelated).unwrap();
        let external = temp
            .path()
            .join(format!("{PREFIX}{}", "1".repeat(NAME_SUFFIX)));
        fs::create_dir(&external).unwrap();
        #[cfg(unix)]
        let link = {
            let link = root.join(external.file_name().unwrap());
            std::os::unix::fs::symlink(&external, &link).unwrap();
            link
        };
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "undo_backup::tests::startup_reaps_crashed_sessions_but_leaves_live_and_unrelated_paths"])
            .env(CRASH_FIXTURE, temp.path())
            .output()
            .unwrap();
        assert!(child.status.success());
        assert!(!interrupted.exists());
        let stale = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| *path != live.0.dir && *path != unrelated && path.join(OWNER).is_file())
            .unwrap();
        assert!(stale.is_dir());
        let _next = SnapshotStore::new_in(temp.path()).unwrap();
        assert!(!stale.exists());
        assert_eq!(
            read_all(live_lease.reader().await.unwrap()).await.unwrap(),
            b"keep"
        );
        assert!(unrelated.is_dir());
        assert!(external.is_dir());
        #[cfg(unix)]
        assert!(link.is_symlink());
    }
}
