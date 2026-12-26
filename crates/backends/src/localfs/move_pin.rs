//! Production Windows NTFS regular-file move-source pin.
//!
//! The pin binds to a validated root and a selected file identity, blocks
//! unnamed stream writers while held, serves stat/full/range reads from the pinned
//! handle via positional reads, and deletes only the pinned link by handle
//! after the caller has verified the copy. Local NTFS adapters advertise the
//! source pin capability on local Windows roots; per-file pinning still validates NTFS and every
//! identity-bound path component before it can authorize deletion.
//!
//! Race safety comes from retained ancestry plus component-wise
//! open-then-validate: the configured root is established through a
//! no-follow handle to its canonical final path, every physical ancestor
//! from the volume/drive root down to the configured root's parent is
//! derived from that canonical path and retained top-down, then the root,
//! every intermediate directory and the file are opened under the
//! already-retained parent. Each level is validated by handle (plain
//! directory, NTFS, same volume, final-path exact match for its prefix; the
//! root additionally matches the trusted identity captured at adapter
//! construction, the file identity is captured from the final no-follow handle
//! (and must match the optional expected identity when one is supplied) and
//! the requested relative name). Holding every ancestor blocks its own
//! rename/removal for the pin lifecycle only, so a parent-path replacement
//! cannot divert a descendant open to a same-text path under a different root
//! object: every descendant open resolves under an already-retained parent
//! and its final-path containment is checked against the live retained root,
//! not merely stale text. The file itself is opened with `FILE_SHARE_READ`
//! (denying unnamed stream writers, rename and unlink). A validate-then-resolve-by-path
//! check alone would leave a replacement window and is not used.
//!
//! Pinned reads use positional `read_at`/`seek_read` via
//! [`PinnedPositionalReader`], giving each stream an independent logical
//! offset. Windows `seek_read` updates the shared cursor of cloned handles, so
//! reads from one pin serialize through a shared lock. The async stream never
//! blocks the Tokio executor: each bounded chunk runs on the blocking pool,
//! and cancellation/drop closes the cloned handle when its task completes.
//!
//! The trusted root identity captured at adapter construction is required:
//! pinning without it fails closed instead of accepting a live root without
//! binding. `release_all` closes the file, the retained chain and the retained
//! ancestors immediately (idempotent), so a blocked root/intermediate/ancestor
//! rename proceeds while the pinned ref stays alive; drop is the backstop.
//! Ancestors are acquired and released only for the pin lifecycle, never for
//! the adapter lifetime.
//!
//! Only the unnamed data stream is copied. Stream enumeration at acquisition
//! and just before disposition is not atomic with deletion: sharing does not
//! guarantee exclusion of named stream creation after the last check.
//!
//! Deletion uses link-specific POSIX disposition
//! (`FILE_DISPOSITION_FLAG_POSIX_SEMANTICS`); a late hard link removes only
//! the pinned link and never shared data, and unsupported platforms fail
//! closed instead of falling back to legacy disposition.

use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::{ObjectContext, ObjectKey, ObjectRef, StableId};
use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Opaque pin held in an [`ObjectRef`] context. The directory chain (root +
/// every intermediate component) is retained while pinned so none of the
/// validated components can be renamed away mid-move; the ancestors above the
/// configured root (volume/drive root down to the root's parent) are retained
/// separately for the pin lifecycle only, so a parent-path replacement cannot
/// divert a descendant open to a same-text path under a different root object.
/// The file handle is taken on delete/release and closed on drop. The file,
/// the chain and the ancestors are behind interior mutability so `release_all`
/// can close everything immediately while the `Arc` (and its `ObjectRef`)
/// stays alive. Ancestors are never retained for the adapter lifetime.
pub struct LocalMoveSourcePin {
    pub key: ObjectKey,
    pub stable_id: StableId,
    chain: Mutex<Option<Vec<File>>>,
    ancestors: Mutex<Option<Vec<File>>>,
    file: Mutex<Option<File>>,
    read_cursor_lock: Arc<Mutex<()>>,
}

impl LocalMoveSourcePin {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn new(
        key: ObjectKey,
        stable_id: StableId,
        ancestors: Vec<File>,
        chain: Vec<File>,
        file: File,
    ) -> Self {
        Self {
            key,
            stable_id,
            chain: Mutex::new(Some(chain)),
            ancestors: Mutex::new(Some(ancestors)),
            file: Mutex::new(Some(file)),
            read_cursor_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Number of retained directory handles (root + intermediates). Zero
    /// after `release_all` or drop. Ancestors above the root are counted
    /// separately via [`Self::ancestor_len`].
    pub fn chain_len(&self) -> usize {
        self.chain
            .lock()
            .map(|guard| guard.as_ref().map(Vec::len).unwrap_or(0))
            .unwrap_or(0)
    }

    /// Number of retained ancestor handles (volume/drive root down to the
    /// root's parent). Zero for a drive/volume-root pin and after
    /// `release_all` or drop.
    pub fn ancestor_len(&self) -> usize {
        self.ancestors
            .lock()
            .map(|guard| guard.as_ref().map(Vec::len).unwrap_or(0))
            .unwrap_or(0)
    }

    /// Whether the retained chain has been released (closed immediately).
    pub fn is_chain_released(&self) -> bool {
        self.chain
            .lock()
            .map(|guard| guard.is_none())
            .unwrap_or(true)
    }

    /// Whether the retained ancestors have been released (closed immediately).
    pub fn is_ancestors_released(&self) -> bool {
        self.ancestors
            .lock()
            .map(|guard| guard.is_none())
            .unwrap_or(true)
    }

    /// Whether the file, the chain and the ancestors have all been released.
    pub fn is_fully_released(&self) -> bool {
        self.is_released() && self.is_chain_released() && self.is_ancestors_released()
    }

    /// Borrow the live file handle for handle-bound stat/read/delete.
    pub fn with_file<T>(&self, f: impl FnOnce(&File) -> io::Result<T>) -> io::Result<T> {
        let guard = self
            .file
            .lock()
            .map_err(|_| io::Error::other("move source pin is poisoned"))?;
        let file = guard.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "move source pin has been released")
        })?;
        f(file)
    }

    /// Borrow the pinned parent without consuming the chain needed for reads.
    #[cfg(windows)]
    pub fn with_parent<T>(&self, f: impl FnOnce(&File) -> io::Result<T>) -> io::Result<T> {
        let chain = self
            .chain
            .lock()
            .map_err(|_| io::Error::other("move source pin is poisoned"))?;
        let parent = chain
            .as_ref()
            .and_then(|handles| handles.last())
            .ok_or_else(|| io::Error::other("missing move source parent"))?;
        f(parent)
    }

    /// Clone the handle for pinned reads. Duplicated handles share the Windows
    /// file cursor, and `seek_read` updates it; all readers for this pin must
    /// use the same lock from [`Self::read_cursor_lock`].
    pub fn try_clone_file(&self) -> io::Result<File> {
        self.with_file(|file| file.try_clone())
    }

    /// Shared serialization for Windows `seek_read` calls across cloned handles.
    pub fn read_cursor_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.read_cursor_lock)
    }

    /// Take the file handle, closing it on drop. Idempotent.
    pub fn take_file(&self) -> Option<File> {
        self.file.lock().ok()?.take()
    }

    /// Take the retained chain, closing every directory handle on drop.
    /// Idempotent: returns `None` when already released.
    pub fn take_chain(&self) -> Option<Vec<File>> {
        self.chain.lock().ok()?.take()
    }

    /// Take the retained ancestors, closing every directory handle on drop.
    /// Idempotent: returns `None` when already released.
    pub fn take_ancestors(&self) -> Option<Vec<File>> {
        self.ancestors.lock().ok()?.take()
    }

    /// Close the file, the entire retained chain and the retained ancestors
    /// immediately. Idempotent: already-released handles are a no-op. After
    /// this returns, a root, intermediate or ancestor rename blocked by share
    /// reservations proceeds even while the pinned `ObjectRef`/`Arc` stays
    /// alive; drop is only the backstop.
    pub fn release_all(&self) {
        drop(self.take_file());
        drop(self.take_chain());
        drop(self.take_ancestors());
    }

    pub fn is_released(&self) -> bool {
        self.file
            .lock()
            .map(|guard| guard.is_none())
            .unwrap_or(true)
    }
}

impl Drop for LocalMoveSourcePin {
    fn drop(&mut self) {
        // Closing the file first, then the chain and ancestors, releases share
        // reservations; a blocked component/ancestor rename proceeds only after
        // the pin is gone. `release_all` already took these on the explicit
        // path; drop only covers the cancellation/drop path.
        if let Ok(mut guard) = self.file.try_lock() {
            drop(guard.take());
        }
        if let Ok(mut guard) = self.chain.try_lock() {
            drop(guard.take());
        }
        if let Ok(mut guard) = self.ancestors.try_lock() {
            drop(guard.take());
        }
    }
}

pub fn local_move_pin(object: &ObjectRef) -> Option<&Arc<LocalMoveSourcePin>> {
    object.context.as_ref()?.downcast_ref()
}

/// Native file identity for a LocalFS regular-file entry.
///
/// The entry's `ObjectKey.stable_id` is always the path-encoded directory
/// entry (one key per name, so hardlinks and symlinks never collide). The
/// native `dev:ino` / `volume:file_index` identity lives here, in a redacted
/// `ObjectContext`, and `pin_move_source` uses it as its optional expected
/// identity when present. Refs without native context are still pinnable:
/// the Move pin captures the identity from the final no-follow handle and
/// compares it when an expected identity was supplied.
#[derive(Clone)]
pub struct LocalNativeFileId(StableId);

impl LocalNativeFileId {
    pub fn new(id: StableId) -> Self {
        Self(id)
    }

    pub fn id(&self) -> &StableId {
        &self.0
    }
}

impl std::fmt::Debug for LocalNativeFileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalNativeFileId([redacted])")
    }
}

/// Attach an optional pre-captured native identity to a LocalFS ref for
/// comparison against the final handle at pin time.
pub fn native_file_context(id: StableId) -> ObjectContext {
    ObjectContext::new(LocalNativeFileId::new(id))
}

/// Expected native identity for `pin_move_source`, or `None` when the ref
/// carries no native context (name-only listings, UI L0 refs, ad-hoc paths).
/// Contextless refs are pinned via pin-time capture: the identity is read
/// from the retained file handle and returned as the pin's actual identity.
pub fn native_file_id(object: &ObjectRef) -> Option<&StableId> {
    object
        .context
        .as_ref()?
        .downcast_ref::<LocalNativeFileId>()
        .map(LocalNativeFileId::id)
}

pub(super) fn selected_entry(root: &Path, source: &ObjectRef) -> Result<PathBuf, BackendError> {
    source.ensure_operable()?;
    // Bind the opaque native file id to the exact directory entry selected
    // by this ref. A hardlink shares a native id with another name, but a
    // path-key mismatch must never let the pin/delete target that other
    // link instead. Rebuild component-wise so a forward-slash display
    // path encodes to the same native key produced by listings.
    let entry_path = join_validated_relative(root, std::path::Path::new(&source.display_path))
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    let expected_entry_key = StableId(iris_platform_integration::staging::encode_path(&entry_path));
    if source.key.stable_id != expected_entry_key {
        return Err(BackendError::Unsupported {
            operation: "local move source entry key does not match its path",
        });
    }
    Ok(entry_path)
}

// A name-only reference captures identity at open. Never silently downgrade
// a supplied context to a name-only reference.
pub(super) fn expected_file_id(source: &ObjectRef) -> Result<Option<&StableId>, BackendError> {
    match native_file_id(source) {
        None if source.context.is_some() => Err(BackendError::Unsupported {
            operation: "pin immutable move source with foreign context",
        }),
        id => Ok(id),
    }
}

/// Path operations on a pinned ref must never resolve by name.
pub fn reject_pinned_path_operation(object: &ObjectRef) -> Result<(), BackendError> {
    if local_move_pin(object).is_some() {
        return Err(BackendError::Unsupported {
            operation: "path operation on a pinned local move source",
        });
    }
    Ok(())
}

pub fn require_move_source_pin<'a>(
    object: &'a ObjectRef,
    backend_id: &iris_core_domain::types::object::BackendId,
) -> Result<&'a LocalMoveSourcePin, BackendError> {
    let pin = local_move_pin(object).ok_or(BackendError::Unsupported {
        operation: "local move source pin required",
    })?;
    if pin.key != object.key {
        return Err(BackendError::Unsupported {
            operation: "local move source pin belongs to a different object",
        });
    }
    // The pool check is structural: LocalFsAdapter has no pool, but the backend
    // id still binds the pin to its originating adapter instance family.
    if pin.key.backend_id != *backend_id {
        return Err(BackendError::Unsupported {
            operation: "local move source pin belongs to a different backend",
        });
    }
    Ok(pin)
}

/// Reject traversal, absolute and non-normal components. Regular-file pins only.
pub fn validate_relative_components(relative: &Path) -> io::Result<()> {
    // Components discard trailing separators and `/.`. Check the raw NT
    // leaf first, without rejecting internal `.` or filenames ending in `.`.
    if cfg!(windows) {
        let bytes = relative.as_os_str().as_encoded_bytes();
        let leaf = bytes.rsplit(|b| matches!(b, b'/' | b'\\')).next();
        if matches!(leaf, Some(b"" | b".")) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "move source must name a file",
            ));
        }
    }
    if relative.as_os_str().is_empty() || !relative.components().all(|component| {
        matches!(component, Component::Normal(name) if !cfg!(windows) || crate::common::is_nt_component(name))
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "move source must be relative with only normal file name components",
        ));
    }
    Ok(())
}

/// Join validated normal components under root without re-resolving by path.
pub fn join_validated_relative(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    validate_relative_components(relative)?;
    let mut full = root.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(name) = component {
            full.push(name);
        }
    }
    Ok(full)
}

/// Case-insensitive containment of a final handle path inside a root final path.
/// Returns the remainder after the root separator, or None when outside.
///
/// Trailing separators on root_final are ignored for the prefix match so a
/// volume root normalized with a trailing separator still contains children.
/// Empty remainders, duplicate boundary separators and sibling-prefix matches
/// are all rejected.
pub fn final_path_remainder<'a>(root_final: &'a str, file_final: &'a str) -> Option<&'a str> {
    // Both inputs come from the same normalization, so the prefix form
    // matches. Compare case-insensitively.
    let root_trimmed = root_final.trim_end_matches(['\\', '/']);
    if root_trimmed.is_empty() {
        return None;
    }
    let root_len = root_trimmed.len();
    let prefix = file_final.get(..root_len)?;
    if !prefix.eq_ignore_ascii_case(root_trimmed) {
        return None;
    }
    let rest = file_final.get(root_len..)?;
    let sep = rest.chars().next()?;
    if sep != '\\' && sep != '/' {
        return None;
    }
    let remainder = rest.get(1..)?;
    if remainder.is_empty() {
        return None;
    }
    // A second boundary separator means the child path had a doubled separator:
    // reject rather than returning a remainder with a leading separator.
    if remainder.starts_with(['\\', '/']) {
        return None;
    }
    Some(remainder)
}

/// Remainder must equal the requested relative path (separators normalized,
/// case-insensitive). Catches intermediate reparse traversal that lands back
/// inside the root with a different resolved name.
pub fn remainder_matches_relative(remainder: &str, relative: &Path) -> bool {
    let mut expected = String::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        if !expected.is_empty() {
            expected.push('\\');
        }
        // Strict fail-closed conversion: a non-Unicode component can never
        // equal the handle final-path remainder.
        let Some(name_str) = name.to_str() else {
            return false;
        };
        expected.push_str(name_str);
    }
    if remainder.len() != expected.len() {
        return false;
    }
    remainder.eq_ignore_ascii_case(&expected)
}

/// Filesystem gate for the pin: only NTFS volumes are supported.
pub fn is_ntfs_filesystem_name(name: &str) -> bool {
    name == "NTFS"
}

pub fn pinned_context(source: &ObjectRef, pin: Arc<LocalMoveSourcePin>) -> ObjectRef {
    ObjectRef {
        context: Some(ObjectContext::new(pin)),
        ..source.clone()
    }
}

// ---------------------------------------------------------------------------
// Positional read stream for pinned handles. Each stream owns an independent
// logical offset; the underlying `File` is only ever read positionally, so
// concurrent full/range/sequential streams never share a cursor. The async
// path never blocks the Tokio executor: each chunk runs on the blocking pool
// in a single bounded `spawn_blocking` task.
// ---------------------------------------------------------------------------

/// Max bytes per blocking positional chunk. Bounds the allocation and the
/// time a blocking-pool thread holds the cloned handle while preserving
/// positional correctness across polls.
const PINNED_READ_CHUNK: usize = 64 * 1024;

/// Read at a logical offset; Windows seek/read must hold the shared pin lock.
fn positional_read(
    file: &File,
    buf: &mut [u8],
    pos: u64,
    read_cursor_lock: &Mutex<()>,
) -> io::Result<usize> {
    #[cfg(unix)]
    {
        let _ = read_cursor_lock;
        use std::os::unix::fs::FileExt;
        file.read_at(buf, pos)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let _cursor = read_cursor_lock
            .lock()
            .map_err(|_| io::Error::other("pinned read cursor lock is poisoned"))?;
        file.seek_read(buf, pos)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, pos, read_cursor_lock);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "positional pinned reads require Unix or Windows",
        ))
    }
}

/// Independent-offset read stream over a pinned handle.
///
/// Unix uses cursor-independent `read_at`; Windows `seek_read` changes the
/// shared cursor, so readers over cloned handles must share a per-pin lock.
///
/// The synchronous `Read` impl performs the positional read inline (used by
/// tests and non-async callers). The `AsyncRead` impl never blocks the
/// executor: it offloads each positional chunk to the blocking pool with at
/// most one in-flight `spawn_blocking` task. The cloned handle moves into
/// that worker, so cancellation/drop still closes it (the worker owns it
/// until the chunk completes); no detached borrow outlives the reader.
pub struct PinnedPositionalReader {
    file: Option<File>,
    read_cursor_lock: Arc<Mutex<()>>,
    pos: u64,
    remaining: u64,
    stash: Vec<u8>,
    stash_off: usize,
    pending: Option<tokio::task::JoinHandle<(File, io::Result<Vec<u8>>)>>,
}

impl PinnedPositionalReader {
    /// Create a reader starting at `offset` serving exactly `length` bytes.
    /// `length` is the caller-computed content length (full size or range
    /// length); reads past EOF yield EOF without error. Readers over cloned
    /// handles from one pin must share the same lock on Windows.
    pub fn new(file: File, offset: u64, length: u64, read_cursor_lock: Arc<Mutex<()>>) -> Self {
        Self {
            file: Some(file),
            read_cursor_lock,
            pos: offset,
            remaining: length,
            stash: Vec::new(),
            stash_off: 0,
            pending: None,
        }
    }

    /// Bytes still to serve.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl std::io::Read for PinnedPositionalReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        // Serve already-read bytes first without touching the handle.
        if self.stash_off < self.stash.len() {
            let available = &self.stash[self.stash_off..];
            let to_copy = std::cmp::min(
                available.len() as u64,
                std::cmp::min(buf.len() as u64, self.remaining),
            ) as usize;
            buf[..to_copy].copy_from_slice(&available[..to_copy]);
            self.stash_off += to_copy;
            self.pos += to_copy as u64;
            self.remaining -= to_copy as u64;
            if self.stash_off >= self.stash.len() {
                self.stash.clear();
                self.stash_off = 0;
            }
            return Ok(to_copy);
        }
        if self.pending.is_some() {
            // An async chunk is in flight; a synchronous read must not race
            // its file position. Callers never mix sync and async on one
            // stream.
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "pinned async read is in flight",
            ));
        }
        let file = self.file.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "pinned reader has been released")
        })?;
        let to_read = std::cmp::min(buf.len() as u64, self.remaining) as usize;
        if to_read == 0 {
            return Ok(0);
        }
        match positional_read(file, &mut buf[..to_read], self.pos, &self.read_cursor_lock) {
            Ok(0) => {
                self.remaining = 0;
                Ok(0)
            }
            Ok(n) => {
                self.pos += n as u64;
                self.remaining -= n as u64;
                Ok(n)
            }
            Err(e) => Err(e),
        }
    }
}

impl tokio::io::AsyncRead for PinnedPositionalReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.remaining == 0 || buf.remaining() == 0 {
                return std::task::Poll::Ready(Ok(()));
            }
            // Serve bytes already read by the blocking worker first.
            if this.stash_off < this.stash.len() {
                let available_len = this.stash.len() - this.stash_off;
                let to_copy = std::cmp::min(
                    available_len as u64,
                    std::cmp::min(buf.remaining() as u64, this.remaining),
                ) as usize;
                if to_copy == 0 {
                    return std::task::Poll::Ready(Ok(()));
                }
                let dst = buf.initialize_unfilled();
                let n = std::cmp::min(dst.len(), to_copy);
                dst[..n].copy_from_slice(&this.stash[this.stash_off..this.stash_off + n]);
                buf.advance(n);
                this.stash_off += n;
                this.pos += n as u64;
                this.remaining -= n as u64;
                if this.stash_off >= this.stash.len() {
                    this.stash.clear();
                    this.stash_off = 0;
                }
                return std::task::Poll::Ready(Ok(()));
            }
            // Poll the in-flight blocking chunk, if any.
            if let Some(pending) = this.pending.as_mut() {
                match std::pin::Pin::new(pending).poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Ok((file, Ok(data)))) => {
                        this.file = Some(file);
                        this.pending = None;
                        if data.is_empty() {
                            // EOF before the claimed length: stop rather than spin.
                            this.remaining = 0;
                            return std::task::Poll::Ready(Ok(()));
                        }
                        this.stash = data;
                        this.stash_off = 0;
                        continue;
                    }
                    std::task::Poll::Ready(Ok((file, Err(e)))) => {
                        this.file = Some(file);
                        this.pending = None;
                        return std::task::Poll::Ready(Err(e));
                    }
                    std::task::Poll::Ready(Err(join)) => {
                        // The worker failed or was cancelled; its owned clone
                        // is closed with the task. Fail closed without spinning.
                        this.pending = None;
                        this.remaining = 0;
                        this.stash.clear();
                        this.stash_off = 0;
                        return std::task::Poll::Ready(Err(io::Error::other(format!(
                            "pinned read background task failed: {join}"
                        ))));
                    }
                }
            }
            // Start the next bounded positional chunk on the blocking pool.
            let file = match this.file.take() {
                Some(file) => file,
                None => {
                    return std::task::Poll::Ready(Err(io::Error::other(
                        "pinned read is already in flight",
                    )));
                }
            };
            let to_read = std::cmp::min(buf.remaining() as u64, this.remaining) as usize;
            let to_read = std::cmp::min(to_read, PINNED_READ_CHUNK);
            if to_read == 0 {
                this.file = Some(file);
                return std::task::Poll::Ready(Ok(()));
            }
            let pos = this.pos;
            let read_cursor_lock = Arc::clone(&this.read_cursor_lock);
            this.pending = Some(tokio::task::spawn_blocking(move || {
                let mut owned = vec![0u8; to_read];
                let out: io::Result<Vec<u8>> =
                    match positional_read(&file, &mut owned, pos, &read_cursor_lock) {
                        Ok(0) => Ok(Vec::new()),
                        Ok(n) => {
                            owned.truncate(n);
                            Ok(owned)
                        }
                        Err(e) => Err(e),
                    };
                (file, out)
            }));
            // Loop immediately to poll the new task and register the waker.
        }
    }
}

/// A normalized local volume path starts with a braced, hyphenated GUID.
/// The trailing backslash distinguishes the root directory from the volume.
fn volume_guid_root(path: &str) -> io::Result<&str> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "expected a volume GUID root");
    let (guid, tail) = path
        .strip_prefix(r"\\?\Volume{")
        .and_then(|s| s.split_once(r"}\"))
        .ok_or_else(invalid)?;
    if guid.len() != 36
        || !guid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return Err(invalid());
    }
    Ok(&path[..path.len() - tail.len()])
}

// Check the original spelling, before Path can collapse separators or dots.
fn recovery_path(path: &Path, directory: bool) -> io::Result<&str> {
    let invalid = || io::Error::other("invalid physical recovery path");
    let raw = path.to_str().ok_or_else(invalid)?;
    let tail = &raw[volume_guid_root(raw)?.len()..];
    if directory && tail.is_empty() {
        return Ok(raw);
    }
    if tail
        .split('\\')
        .any(|name| !crate::common::is_nt_component(name.as_ref()))
    {
        return Err(invalid());
    }
    Ok(raw)
}

fn recovery_name(value: u128) -> String {
    format!("iris-{value:032x}")
}

/// Both recorded names must have the writer's physical sibling layout.
/// This checks spelling only; identity and exact final paths require handles.
pub fn validate_recovery_locations(original: &Path, retained: &Path, id: &str) -> io::Result<()> {
    let invalid = || io::Error::other("invalid recovery location");
    let original = recovery_path(original, false)?;
    let retained = recovery_path(retained, false)?;
    let value = id
        .strip_prefix("iris-")
        .and_then(|hex| u128::from_str_radix(hex, 16).ok())
        .ok_or_else(invalid)?;
    let (parent, _) = original.rsplit_once('\\').ok_or_else(invalid)?;
    let (sibling, leaf) = retained.rsplit_once('\\').ok_or_else(invalid)?;
    if recovery_name(value) != id
        || leaf != id
        || sibling.rsplit_once('\\').map(|(p, _)| p) != Some(parent)
    {
        return Err(invalid());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Windows handle implementation. Only APIs already exercised by the existing
// synthetic probes are used, plus `GetFinalPathNameByHandleW` for the
// post-open containment check. No new dependencies or WDK features.
// ---------------------------------------------------------------------------

/// Holds the recorded file and its physical ancestry until dropped. This is
/// an identity proof only, not a move source or a guarantee about stream data.
#[must_use]
pub struct RecoveryFileProof {
    _file: File,
    _chain: Vec<File>,
    _ancestors: Vec<File>,
}

#[cfg(windows)]
#[path = "move_pin/windows.rs"]
pub mod windows;

#[cfg(not(windows))]
#[path = "move_pin/windows_stub.rs"]
pub mod windows;

#[cfg(test)]
mod tests;
