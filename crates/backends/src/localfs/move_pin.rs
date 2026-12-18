//! Production Windows NTFS regular-file move-source pin.
//!
//! The pin binds to a validated root and a selected file identity, blocks
//! unnamed stream writers while held, serves stat/full/range reads from the pinned
//! handle via positional reads, and deletes only the pinned link by handle
//! after the caller has verified the copy. Capabilities stay disabled
//! (`can_pin_move_source` and `can_conditional_trash` remain false) until a
//! later step enables the cross-backend Move path; this module only provides
//! the lifecycle.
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
pub mod windows {
    use super::*;
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::types::object::BackendId;
    use std::mem::size_of;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, FileDispositionInfo, FileDispositionInfoEx, FileStandardInfo,
        FileStreamInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
        GetVolumeInformationByHandleW, SetFileInformationByHandle, DELETE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_INFO_BY_HANDLE_CLASS, FILE_NAME_NORMALIZED, FILE_SHARE_MODE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_STANDARD_INFO, VOLUME_NAME_GUID,
    };

    pub fn open_for_disposition(path: &Path, sharing: FILE_SHARE_MODE) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    pub fn pin_file(path: &Path) -> io::Result<File> {
        open_for_disposition(path, FILE_SHARE_READ)
    }

    /// Retain a directory without requesting DELETE permission. Sharing read
    /// and write permits unrelated child creation while omitting
    /// FILE_SHARE_DELETE so the directory itself cannot be renamed/replaced
    /// until the handle closes.
    pub fn pin_directory(path: &Path) -> io::Result<File> {
        hold_directory(path, GENERIC_READ)
    }

    fn hold_directory(path: &Path, access: u32) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    trait FileInformationRecord {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS;
    }

    // FILE_STREAM_INFO with inline UTF-16 storage for exactly ::$DATA.
    // A larger result must fail the query or report another entry.
    #[repr(C, align(8))]
    #[derive(Default)]
    struct StreamInfo {
        next_offset: u32,
        name_bytes: u32,
        stream_size: i64,
        allocation_size: i64,
        name: [u16; 7],
    }

    impl FileInformationRecord for StreamInfo {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileStreamInfo;
    }

    fn require_unnamed_stream_only(handle: &File) -> io::Result<()> {
        let info = file_information::<StreamInfo>(handle)?;
        if info.next_offset != 0
            || info.name_bytes as usize != std::mem::size_of_val(&info.name)
            || info.name != (*b"::$DATA").map(u16::from)
        {
            return Err(io::Error::other(
                "move source requires only the unnamed data stream",
            ));
        }
        Ok(())
    }

    impl FileInformationRecord for FILE_STANDARD_INFO {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileStandardInfo;
    }

    impl FileInformationRecord for FILE_ATTRIBUTE_TAG_INFO {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileAttributeTagInfo;
    }

    impl FileInformationRecord for FILE_DISPOSITION_INFO {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileDispositionInfo as FILE_INFO_BY_HANDLE_CLASS;
    }

    impl FileInformationRecord for FILE_DISPOSITION_INFO_EX {
        const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileDispositionInfoEx as FILE_INFO_BY_HANDLE_CLASS;
    }

    fn file_information<T: FileInformationRecord + Default>(handle: &File) -> io::Result<T> {
        let mut info = T::default();
        // SAFETY: `handle` owns a live handle; `FileInformationRecord` ties
        // this record's initialized layout to the matching Windows class.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                T::CLASS,
                (&raw mut info).cast(),
                size_of::<T>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    pub fn file_link_count(handle: &File) -> io::Result<u32> {
        Ok(file_information::<FILE_STANDARD_INFO>(handle)?.NumberOfLinks)
    }

    pub fn file_attribute_tag(handle: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
        file_information(handle)
    }

    pub fn require_single_link(links: u32) -> io::Result<()> {
        if links != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("refusing a file with {links} links"),
            ));
        }
        Ok(())
    }

    pub fn require_plain_directory(handle: &File) -> io::Result<()> {
        let tag = file_attribute_tag(handle)?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory component is a reparse point",
            ));
        }
        if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory component is not a directory",
            ));
        }
        Ok(())
    }

    pub fn require_plain_regular_file(handle: &File) -> io::Result<()> {
        let tag = file_attribute_tag(handle)?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source is a reparse point",
            ));
        }
        if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source is a directory",
            ));
        }
        Ok(())
    }

    pub fn volume_filesystem_name(handle: &File) -> io::Result<String> {
        const FS_NAME_CAP: u32 = 64;
        let mut fs_name = [0u16; 64];
        // SAFETY: `handle` owns a live handle, the name buffer and length match.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_name.as_mut_ptr(),
                FS_NAME_CAP,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        String::from_utf16(&fs_name[..len]).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("volume filesystem name is not valid UTF-16: {error}"),
            )
        })
    }

    pub fn require_ntfs_volume(handle: &File) -> io::Result<()> {
        let name = volume_filesystem_name(handle)?;
        if !super::is_ntfs_filesystem_name(&name) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("move source volume '{name}' is not NTFS"),
            ));
        }
        Ok(())
    }

    pub fn final_path_by_handle(handle: &File) -> io::Result<String> {
        // Shares have no volume GUID path, even when mapped to a drive letter.
        // Require this namespace on both calls, without a DOS fallback.
        let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_GUID;
        // SAFETY: the first call queries with a null, zero-length buffer; the
        // second receives storage sized from that result plus a terminator.
        let (written, buf) = unsafe {
            let needed =
                GetFinalPathNameByHandleW(handle.as_raw_handle(), std::ptr::null_mut(), 0, flags);
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u16; needed as usize + 1];
            let written = GetFinalPathNameByHandleW(
                handle.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                flags,
            );
            (written, buf)
        };
        if written == 0 || written as usize >= buf.len() {
            return Err(io::Error::last_os_error());
        }
        let path = String::from_utf16(&buf[..written as usize]).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("final handle path is not valid UTF-16: {error}"),
            )
        })?;
        volume_guid_root(&path)?;
        Ok(path)
    }

    pub fn stable_id_string(handle: &File) -> io::Result<String> {
        super::super::stable_id::get_stable_id_from_handle_io(handle.as_handle()).map(|id| id.0)
    }

    fn volume_of_stable_id(stable: &str) -> Option<&str> {
        stable.split_once(':').map(|(volume, _)| volume)
    }

    fn map_pin_error(error: io::Error) -> BackendError {
        BackendError::Internal(Box::new(error))
    }

    pub(crate) enum PinPurpose<'a> {
        Move(Option<&'a StableId>),
        Recovery(&'a StableId),
    }

    fn pin_directory_info(path: &Path) -> io::Result<(File, String, String)> {
        let handle = pin_directory(path)?;
        require_plain_directory(&handle)?;
        require_ntfs_volume(&handle)?;
        let final_path = final_path_by_handle(&handle)?;
        let id = stable_id_string(&handle)?;
        Ok((handle, final_path, id))
    }

    fn rename_directory(path: &Path, expected: &StableId) -> io::Result<File> {
        use windows_sys::Win32::Storage::FileSystem::FILE_ADD_FILE;
        let directory = hold_directory(path, GENERIC_READ | FILE_ADD_FILE)?;
        if directory_identity(&directory, path)? != *expected {
            return Err(io::Error::other("rename directory changed"));
        }
        Ok(directory)
    }

    fn directory_identity(directory: &File, path: &Path) -> io::Result<StableId> {
        require_plain_directory(directory)?;
        require_ntfs_volume(directory)?;
        if Path::new(&final_path_by_handle(directory)?).as_os_str() != path.as_os_str() {
            return Err(io::Error::other("directory path changed"));
        }
        super::super::stable_id::get_stable_id_from_handle_io(directory.as_handle())
    }

    /// Existing recovery directory next to the pinned source. Never create or
    /// remove it by path. Its parent must remain pinned by the caller.
    pub struct RecoverySibling {
        directory: File,
        name: String,
        target: crate::common::WindowsRenameTarget,
    }

    fn verify_recovery_directory(directory: &File, newly_created: bool) -> io::Result<()> {
        crate::common::windows_security_operation(
            crate::common::WindowsSecurityOperation::VerifyRecoveryDirectory {
                handle: directory.as_handle(),
                newly_created,
            },
        )
    }

    /// A fresh unpredictable recovery name in the writer's `iris-<hex>`
    /// layout, from the OS random source. Used for both the pre-created
    /// private sibling leaf and the retained name recorded in the journal.
    pub fn new_recovery_name() -> io::Result<String> {
        use ring::rand::{SecureRandom, SystemRandom};

        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("randomness unavailable"))?;
        Ok(recovery_name(u128::from_le_bytes(bytes)))
    }

    impl RecoverySibling {
        /// Explicit setup only. Keep the original parent and its ancestry pinned
        /// throughout. Even on verification failure the folder is user-managed.
        pub fn create_directory(parent: &File, leaf: &str) -> io::Result<StableId> {
            require_plain_directory(parent)?;
            require_ntfs_volume(parent)?;
            let parent_id = stable_id_string(parent)?;
            let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
            let directory = crate::common::create_recovery_directory(parent.as_handle(), leaf)?;
            let id = directory_identity(&directory, &path)?;
            if id.0 == parent_id || volume_of_stable_id(&id.0) != volume_of_stable_id(&parent_id) {
                return Err(io::Error::other("unexpected recovery directory identity"));
            }
            verify_recovery_directory(&directory, true)?;
            Ok(id)
        }

        pub fn hold(parent: &File, leaf: &Path, expected: &StableId) -> io::Result<Self> {
            use crate::common::WindowsRenameTarget;
            WindowsRenameTarget::new(leaf.as_os_str())?;
            let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
            let directory = rename_directory(&path, expected)?;
            verify_recovery_directory(&directory, false)?;
            let name = new_recovery_name()?;
            let target = WindowsRenameTarget::new(name.as_ref())?;
            Ok(Self {
                directory,
                name,
                target,
            })
        }

        pub fn directory(&self) -> &File {
            &self.directory
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn rename_no_replace(self, source: &File) -> io::Result<()> {
            verify_recovery_directory(&self.directory, false)?;
            self.target
                .rename_no_replace(source.as_handle(), self.directory.as_handle())
        }

        /// Delete this exact app-created sibling if it is still empty.
        /// The directory is opened by identity with DELETE access and
        /// sharing that excludes DELETE, so it cannot be renamed or
        /// replaced while held. After the identity and emptiness checks,
        /// FileDispositionInfo marks that verified handle; deletion takes
        /// effect on close. A replacement directory at the same path is
        /// never touched. Returns false when the directory is not empty.
        pub fn discard_if_empty(
            parent: &File,
            leaf: &Path,
            expected: &StableId,
        ) -> io::Result<bool> {
            use crate::common::WindowsRenameTarget;
            WindowsRenameTarget::new(leaf.as_os_str())?;
            let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
            let directory = open_for_disposition(&path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
            if directory_identity(&directory, &path)? != *expected {
                return Err(io::Error::other("recovery directory changed"));
            }
            verify_recovery_directory(&directory, false)?;
            if std::fs::read_dir(&path)?.next().is_some() {
                return Ok(false);
            }
            mark_for_deletion(&directory)?;
            drop(directory);
            Ok(true)
        }
    }

    /// Reopen one recorded rename leaf under its absolute parent after restart.
    /// Recovery preserves the entire file, including any late named streams.
    pub fn hold_recovery_file(
        parent: &Path,
        leaf: &Path,
        parent_id: &StableId,
        file_id: &StableId,
    ) -> Result<RecoveryFileProof, BackendError> {
        // Validate the original spelling before Path components normalize it.
        if leaf.to_str().is_none() {
            return Err(map_pin_error(io::Error::other("invalid recovery leaf")));
        }
        crate::common::WindowsRenameTarget::new(leaf.as_os_str()).map_err(map_pin_error)?;
        let (ancestors, chain, file, _) = pin_ntfs_regular_file_capture_with_seam(
            parent,
            leaf,
            PinPurpose::Recovery(file_id),
            Some(parent_id),
            None,
        )?;
        Ok(RecoveryFileProof {
            _file: file,
            _chain: chain,
            _ancestors: ancestors,
        })
    }

    /// Outcome of an identity-bound discard of a retained Move original.
    /// `Discarded` carries the marked proof: it doubles as the journal guard
    /// during row removal, and the file disappears when the proof handles
    /// close. `Absent` means the leaf open reported I/O `NotFound` after the
    /// parent chain was verified in the same walk; it never covers a missing
    /// or replaced parent, whose walk failure is always an error.
    pub enum RecoveryDiscard {
        Discarded(RecoveryFileProof),
        Absent,
    }

    /// Delete the retained original by identity without touching the
    /// destination. The leaf spelling is validated exactly like
    /// [`hold_recovery_file`]. The parent chain (including its identity) and
    /// the leaf open share a single walk via the staged capture core: `Absent`
    /// means the leaf open itself reported I/O `NotFound` after the parent
    /// chain was verified in that same walk. Any parent-walk failure —
    /// including a parent or ancestor removed between two walks in the old
    /// two-phase shape — is an error and never `Absent`. A substituted file
    /// at the same leaf stays an error and is never reported as absent.
    pub fn discard_recovery_file(
        parent: &Path,
        leaf: &Path,
        parent_id: &StableId,
        file_id: &StableId,
    ) -> Result<RecoveryDiscard, BackendError> {
        discard_recovery_file_with_seam(parent, leaf, parent_id, file_id, None)
    }

    /// Test seam over [`discard_recovery_file`]. `seam`, when present, runs
    /// synchronously after ancestors + root are retained but before any
    /// descendant opens, while ancestor share reservations are held.
    /// Production uses `None`.
    pub(crate) fn discard_recovery_file_with_seam(
        parent: &Path,
        leaf: &Path,
        parent_id: &StableId,
        file_id: &StableId,
        seam: Option<&dyn Fn()>,
    ) -> Result<RecoveryDiscard, BackendError> {
        // Validate the original spelling before Path components normalize it.
        if leaf.to_str().is_none() {
            return Err(map_pin_error(io::Error::other("invalid recovery leaf")));
        }
        crate::common::WindowsRenameTarget::new(leaf.as_os_str()).map_err(map_pin_error)?;
        // Single walk: the staged core distinguishes leaf-absence from any
        // parent-walk failure, so no preliminary `retain_parent` phase runs
        // here and nothing is verified twice.
        match pin_ntfs_regular_file_capture_staged(
            parent,
            leaf,
            PinPurpose::Recovery(file_id),
            Some(parent_id),
            seam,
        ) {
            CaptureOutcome::Pinned(ancestors, chain, file, _) => {
                mark_for_deletion(&file).map_err(map_pin_error)?;
                Ok(RecoveryDiscard::Discarded(RecoveryFileProof {
                    _file: file,
                    _chain: chain,
                    _ancestors: ancestors,
                }))
            }
            CaptureOutcome::LeafAbsent => Ok(RecoveryDiscard::Absent),
            CaptureOutcome::Failed(error) => Err(error),
        }
    }

    /// Keeps both sides pinned across the caller's final journal check.
    pub struct RecoveryRestore {
        proof: RecoveryFileProof,
        directory: File,
        target: crate::common::WindowsRenameTarget,
    }

    impl RecoveryRestore {
        pub fn hold(
            retained: &Path,
            recovery_id: &str,
            recovery_parent: &StableId,
            source: &StableId,
            original: &Path,
            original_parent: &StableId,
        ) -> io::Result<Self> {
            let invalid = || io::Error::other("invalid recovery location");
            validate_recovery_locations(original, retained, recovery_id)?;
            let sibling = retained.parent().ok_or_else(invalid)?;
            let proof =
                hold_recovery_file(sibling, Path::new(recovery_id), recovery_parent, source)
                    .map_err(|_| invalid())?;
            // The sibling is the pin root. Its immediate physical parent is
            // the last retained ancestor, not a caller-selected directory.
            let parent = proof._ancestors.last().ok_or_else(invalid)?;
            let path = PathBuf::from(final_path_by_handle(parent)?);
            let leaf = original.file_name().ok_or_else(invalid)?;
            let target = crate::common::WindowsRenameTarget::new(leaf)?;
            if sibling.parent().map(Path::as_os_str) != Some(path.as_os_str())
                || path.join(leaf).as_os_str() != original.as_os_str()
                || stable_id_string(parent)? != original_parent.0
            {
                return Err(invalid());
            }
            let directory = rename_directory(&path, original_parent)?;
            Ok(Self {
                proof,
                directory,
                target,
            })
        }

        pub fn rename_no_replace(self) -> io::Result<()> {
            self.target
                .rename_no_replace(self.proof._file.as_handle(), self.directory.as_handle())
        }
    }

    /// Retained-ancestry NTFS regular-file pin with pin-time identity capture.
    ///
    /// Ancestors are opened top-down and retained after handle validation;
    /// the configured root must match its trusted identity. Descendants are
    /// opened under retained parents and checked against the live root. The
    /// final no-follow regular-file handle provides the `StableId`; if an
    /// expected identity is supplied, it must match, and when absent the
    /// captured ID becomes the pin identity. Returns
    /// `(ancestors, chain, file, actual)`. Any failure closes all opened
    /// handles. Use [`pin_ntfs_regular_file_capture_with_seam`] to exercise the
    /// retained-ancestry race seam in synthetic tests.
    pub fn pin_ntfs_regular_file_capture(
        root: &Path,
        relative: &Path,
        expected_stable_id: Option<&StableId>,
        expected_root_id: Option<&StableId>,
    ) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
        pin_ntfs_regular_file_capture_with_seam(
            root,
            relative,
            PinPurpose::Move(expected_stable_id),
            expected_root_id,
            None,
        )
    }

    /// Strict NTFS regular-file pin requiring an expected identity.
    ///
    /// Wrapper over [`pin_ntfs_regular_file_capture`] that discards the
    /// captured identity after the comparison; kept so existing Windows
    /// tests stay explicit about the expected identity.
    pub fn pin_ntfs_regular_file(
        root: &Path,
        relative: &Path,
        expected_stable_id: &StableId,
        expected_root_id: Option<&StableId>,
    ) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
        let (ancestors, chain, file, _) = pin_ntfs_regular_file_capture(
            root,
            relative,
            Some(expected_stable_id),
            expected_root_id,
        )?;
        Ok((ancestors, chain, file))
    }
    /// Keep the verbatim root separator explicitly, independent of how
    /// `Path::ancestors` represents the volume prefix.
    fn ancestor_chain_paths(root: &str) -> io::Result<Vec<&Path>> {
        let anchor = Path::new(volume_guid_root(root)?);
        let mut chain: Vec<_> = Path::new(root)
            .ancestors()
            .take_while(|path| path.as_os_str().len() > anchor.as_os_str().len())
            .collect();
        chain.push(anchor);
        chain.reverse();
        Ok(chain)
    }

    /// Strict NTFS regular-file pin with a deterministic test seam.
    ///
    /// Wrapper over [`pin_ntfs_regular_file_capture_with_seam`] that
    /// requires an expected identity and discards the captured identity
    /// after the comparison.
    pub fn pin_ntfs_regular_file_with_seam(
        root: &Path,
        relative: &Path,
        expected_stable_id: &StableId,
        expected_root_id: Option<&StableId>,
        seam: Option<&dyn Fn()>,
    ) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
        let (ancestors, chain, file, _) = pin_ntfs_regular_file_capture_with_seam(
            root,
            relative,
            PinPurpose::Move(Some(expected_stable_id)),
            expected_root_id,
            seam,
        )?;
        Ok((ancestors, chain, file))
    }

    struct ParentWalk {
        ancestors: Vec<File>,
        chain: Vec<File>,
        root_final: String,
        root_volume: String,
        prev_dir_final: String,
        current: PathBuf,
    }

    fn retain_parent(
        root: &Path,
        relative: &Path,
        purpose: &PinPurpose<'_>,
        expected_root_id: Option<&StableId>,
        seam: Option<&dyn Fn()>,
    ) -> Result<ParentWalk, BackendError> {
        validate_relative_components(relative).map_err(map_pin_error)?;
        let expected_root = expected_root_id.ok_or_else(|| {
            map_pin_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source root identity is unavailable",
            ))
        })?;
        let components: Vec<_> = relative.iter().collect();
        if !root.is_absolute() {
            return Err(map_pin_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "move source root must be absolute",
            )));
        }
        let (probe_handle, canonical_root_final) = match purpose {
            // Configured roots can have lexical aliases. Hold the trusted
            // root while acquiring its physical ancestry.
            PinPurpose::Move(_) => {
                let (probe, path, id) = pin_directory_info(root).map_err(map_pin_error)?;
                if id != expected_root.0 {
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "move source root identity changed",
                    )));
                }
                (Some(probe), path)
            }
            // Never probe a journal-supplied parent ahead of its ancestors.
            PinPurpose::Recovery(_) => (
                None,
                recovery_path(root, true).map_err(map_pin_error)?.to_owned(),
            ),
        };
        let ancestor_paths = ancestor_chain_paths(&canonical_root_final).map_err(map_pin_error)?;
        let mut ancestors: Vec<File> = Vec::new();
        let mut chain: Vec<File> = Vec::with_capacity(components.len() + 1);
        let mut drive_final: Option<String> = None;
        let mut drive_volume: Option<String> = None;
        let mut root_final = String::new();
        let mut root_volume = String::new();
        // Retained-parent anchor: each ancestor's final path must remain under
        // the previously retained ancestor's final path. `drive_final` alone
        // proves containment in the volume; this proves the chain itself was
        // not diverted between opens.
        let mut prev_ancestor_final: Option<String> = None;
        for (index, ancestor_path) in ancestor_paths.iter().copied().enumerate() {
            let is_root = index + 1 == ancestor_paths.len();
            let (handle, final_path, id) =
                pin_directory_info(ancestor_path).map_err(map_pin_error)?;
            if matches!(purpose, PinPurpose::Recovery(_))
                && Path::new(&final_path).as_os_str() != ancestor_path.as_os_str()
            {
                return Err(map_pin_error(io::Error::other(
                    "recovery directory path changed",
                )));
            }
            if index == 0 {
                drive_final = Some(final_path.clone());
                drive_volume = Some(volume_of_stable_id(&id).unwrap_or("").to_string());
            } else {
                let drive_volume_ref = drive_volume.as_deref().unwrap_or("");
                if volume_of_stable_id(&id).unwrap_or("") != drive_volume_ref {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component is on a different volume",
                    )));
                }
                let drive_final_ref = drive_final.as_deref().unwrap_or("");
                let Some(remainder) = super::final_path_remainder(drive_final_ref, &final_path)
                else {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component escaped its volume root",
                    )));
                };
                let drive_root_path = ancestor_paths[0];
                let expected_rel = ancestor_path.strip_prefix(drive_root_path).map_err(|_| {
                    map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component is not under its volume root",
                    ))
                })?;
                if expected_rel.as_os_str().is_empty() {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component has an empty volume-relative name",
                    )));
                }
                if !super::remainder_matches_relative(remainder, expected_rel) {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component traversed a reparse component",
                    )));
                }
            }
            // Each ancestor beyond the volume root must remain under the
            // previously retained ancestor's live final path.
            if let Some(prev) = prev_ancestor_final.as_deref() {
                let Some(parent_remainder) = super::final_path_remainder(prev, &final_path) else {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component escaped its retained parent",
                    )));
                };
                let file_name = ancestor_path.file_name().ok_or_else(|| {
                    map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component has no final name",
                    ))
                })?;
                if !super::remainder_matches_relative(parent_remainder, Path::new(file_name)) {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ancestor component is not under its retained parent",
                    )));
                }
            }
            // Retain the live final path for the next parent check before the
            // handle moves into its owner.
            let live_final = final_path.clone();
            if is_root {
                if id != expected_root.0 {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "move source root identity changed",
                    )));
                }
                if !final_path.eq_ignore_ascii_case(&canonical_root_final) {
                    drop(handle);
                    return Err(map_pin_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "move source root was replaced",
                    )));
                }
                root_final = canonical_root_final.clone();
                root_volume = volume_of_stable_id(&id).unwrap_or("").to_string();
                chain.push(handle);
            } else {
                ancestors.push(handle);
            }
            prev_ancestor_final = Some(live_final);
        }
        // The canonical root is now retained; the probe only blocked the
        // lexical rename window while the physical chain was acquired.
        drop(probe_handle);
        if let Some(hook) = seam {
            hook();
        }
        // Retained-parent anchor for descendants: each intermediate must remain
        // under the previously retained directory's live final path, not just
        // under the root text. Descendants open from the canonical root so a
        // lexical reparse prefix cannot divert them.
        let mut prev_dir_final = root_final.clone();
        let mut current = PathBuf::from(&canonical_root_final);
        let mut prefix = PathBuf::new();
        for name in &components[..components.len() - 1] {
            current.push(name);
            prefix.push(name);
            let handle = pin_directory(&current).map_err(map_pin_error)?;
            let validated = (|| -> io::Result<String> {
                require_plain_directory(&handle)?;
                require_ntfs_volume(&handle)?;
                let id = stable_id_string(&handle)?;
                if volume_of_stable_id(&id).unwrap_or("") != root_volume {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory component is on a different volume",
                    ));
                }
                let final_path = final_path_by_handle(&handle)?;
                let Some(remainder) = super::final_path_remainder(&root_final, &final_path) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory component escaped its root",
                    ));
                };
                if !super::remainder_matches_relative(remainder, &prefix) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory component traversed a reparse component",
                    ));
                }
                // Prove containment under the retained parent's live path.
                let Some(parent_remainder) =
                    super::final_path_remainder(&prev_dir_final, &final_path)
                else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory component escaped its retained parent",
                    ));
                };
                if !super::remainder_matches_relative(parent_remainder, Path::new(name)) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory component is not under its retained parent",
                    ));
                }
                Ok(final_path)
            })();
            let cur_final = match validated {
                Ok(cur_final) => cur_final,
                Err(error) => {
                    drop(handle);
                    return Err(map_pin_error(error));
                }
            };
            prev_dir_final = cur_final;
            chain.push(handle);
        }
        Ok(ParentWalk {
            ancestors,
            chain,
            root_final,
            root_volume,
            prev_dir_final,
            current,
        })
    }

    /// Holds every physical ancestor through the destination parent, not the leaf.
    #[must_use]
    pub struct MoveDestinationReservation {
        _chain: Vec<File>,
        _ancestors: Vec<File>,
        path: PathBuf,
        adapter: LocalFsAdapter,
        leaf: ObjectRef,
    }

    impl MoveDestinationReservation {
        /// Borrow the GUID-rooted adapter and its exact entry for a no-replace relay.
        /// Keep this reservation alive through verification; the leaf is not locked.
        pub fn relay_target(&self) -> (&LocalFsAdapter, &ObjectRef) {
            (&self.adapter, &self.leaf)
        }

        pub fn physical_path(&self) -> &Path {
            &self.path
        }
    }

    pub(in crate::localfs) fn reserve_move_destination(
        root: &Path,
        relative: &Path,
        expected_root: &StableId,
        backend_id: &BackendId,
    ) -> Result<MoveDestinationReservation, BackendError> {
        let leaf = relative
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| {
                iris_path_service::file_name_problem(name).is_none()
                    && name.encode_utf16().count() <= 255
            }) // NTFS component limit
            .ok_or(BackendError::Unsupported {
                operation: "invalid move destination name",
            })?;
        let held = retain_parent(
            root,
            relative,
            &PinPurpose::Move(None),
            Some(expected_root),
            None,
        )?;
        let parent = PathBuf::from(held.prev_dir_final);
        let path = parent.join(leaf);
        let adapter = LocalFsAdapter::new(parent, backend_id.clone());
        let leaf = adapter.make_object_ref(&path, None)?;
        Ok(MoveDestinationReservation {
            adapter,
            leaf,
            _chain: held.chain,
            _ancestors: held.ancestors,
            path,
        })
    }

    /// Staged outcome distinguishing leaf-absence from parent-walk failure
    /// within ONE parent walk. `Pinned` carries the retained handles and the
    /// captured identity; `LeafAbsent` means only the leaf open reported I/O
    /// `NotFound` after the parent chain was verified in that same walk;
    /// `Failed` covers every other failure, including ANY `retain_parent`
    /// error (never `LeafAbsent`).
    pub(crate) enum CaptureOutcome {
        Pinned(Vec<File>, Vec<File>, File, StableId),
        LeafAbsent,
        Failed(BackendError),
    }

    /// Single-walk core for [`pin_ntfs_regular_file_capture_with_seam`].
    /// Stages, in order: `retain_parent` (`Err` => `Failed`, any variant);
    /// `pin_file` (`NotFound` => `LeafAbsent`, else `Failed`); the validated
    /// closure (plain-file, NTFS, stable-id/volume, single-link,
    /// unnamed-stream/purpose-expected and containment checks, exactly as
    /// before; `Err` => `Failed`); success => `Pinned`. The `seam` passes
    /// through to `retain_parent` unchanged.
    pub(crate) fn pin_ntfs_regular_file_capture_staged(
        root: &Path,
        relative: &Path,
        purpose: PinPurpose<'_>,
        expected_root_id: Option<&StableId>,
        seam: Option<&dyn Fn()>,
    ) -> CaptureOutcome {
        let ParentWalk {
            ancestors,
            chain,
            root_final,
            root_volume,
            prev_dir_final,
            mut current,
        } = match retain_parent(root, relative, &purpose, expected_root_id, seam) {
            Ok(walk) => walk,
            Err(error) => return CaptureOutcome::Failed(error),
        };
        let file_name = Path::new(relative.file_name().expect("validated relative file name"));
        current.push(file_name);
        let file_handle = match pin_file(&current) {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return CaptureOutcome::LeafAbsent;
            }
            Err(error) => return CaptureOutcome::Failed(map_pin_error(error)),
        };
        let validated = (|| -> io::Result<String> {
            require_plain_regular_file(&file_handle)?;
            require_ntfs_volume(&file_handle)?;
            let id = stable_id_string(&file_handle)?;
            if volume_of_stable_id(&id).unwrap_or("") != root_volume {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source is on a different volume",
                ));
            }
            require_single_link(file_link_count(&file_handle)?)?;
            let expected_stable_id = match purpose {
                PinPurpose::Move(expected) => {
                    require_unnamed_stream_only(&file_handle)?;
                    expected
                }
                PinPurpose::Recovery(expected) => Some(expected),
            };
            let actual = StableId(id.clone());
            if let Some(expected) = expected_stable_id {
                if actual.0 != expected.0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "move source identity changed",
                    ));
                }
            }
            let file_final = final_path_by_handle(&file_handle)?;
            if matches!(purpose, PinPurpose::Recovery(_))
                && Path::new(&file_final).as_os_str() != current.as_os_str()
            {
                return Err(io::Error::other("recovery file path changed"));
            }
            let Some(remainder) = super::final_path_remainder(&root_final, &file_final) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source escaped its root",
                ));
            };
            if !super::remainder_matches_relative(remainder, relative) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source traversed a reparse component",
                ));
            }
            // Prove the file remains under its retained parent directory.
            let Some(parent_remainder) = super::final_path_remainder(&prev_dir_final, &file_final)
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source escaped its retained parent",
                ));
            };
            if !super::remainder_matches_relative(parent_remainder, file_name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source is not under its retained parent",
                ));
            }
            Ok(id)
        })();
        let actual_id = match validated {
            Ok(id) => StableId(id),
            Err(error) => {
                drop(file_handle);
                return CaptureOutcome::Failed(map_pin_error(error));
            }
        };
        CaptureOutcome::Pinned(ancestors, chain, file_handle, actual_id)
    }

    /// Test seam for the retained-ancestry pin. `seam`, when present, runs
    /// synchronously after ancestors + root are retained but before any
    /// descendant opens, while ancestor share reservations are held.
    /// Production uses `None`; synthetic ancestor-rename tests attempt the
    /// parent rename/replacement and prove the vulnerable window is closed.
    fn pin_ntfs_regular_file_capture_with_seam(
        root: &Path,
        relative: &Path,
        purpose: PinPurpose<'_>,
        expected_root_id: Option<&StableId>,
        seam: Option<&dyn Fn()>,
    ) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
        match pin_ntfs_regular_file_capture_staged(root, relative, purpose, expected_root_id, seam)
        {
            CaptureOutcome::Pinned(ancestors, chain, file, id) => Ok((ancestors, chain, file, id)),
            CaptureOutcome::LeafAbsent => Err(map_pin_error(io::Error::new(
                io::ErrorKind::NotFound,
                "move source file not found",
            ))),
            CaptureOutcome::Failed(error) => Err(error),
        }
    }
    pub fn create_pin(
        key: ObjectKey,
        stable_id: StableId,
        ancestors: Vec<File>,
        chain: Vec<File>,
        file_handle: File,
    ) -> Arc<LocalMoveSourcePin> {
        Arc::new(LocalMoveSourcePin::new(
            key,
            stable_id,
            ancestors,
            chain,
            file_handle,
        ))
    }

    fn set_file_information<T: FileInformationRecord>(
        handle: &File,
        information: &T,
    ) -> io::Result<()> {
        // SAFETY: `handle` is live, the record stays borrowed for this call,
        // and `FileInformationRecord` binds its layout to the Windows class.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw_handle(),
                T::CLASS,
                (information as *const T).cast(),
                size_of::<T>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn mark_for_deletion(handle: &File) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        set_file_information(handle, &info)
    }

    pub fn mark_for_posix_deletion(handle: &File) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        set_file_information(handle, &info)
    }

    pub fn mark_file_for_deletion(handle: &File) -> io::Result<()> {
        require_single_link(file_link_count(handle)?)?;
        mark_for_deletion(handle)
    }

    pub fn mark_pinned_for_deletion(pin: &LocalMoveSourcePin) -> Result<(), BackendError> {
        // Link-specific POSIX disposition removes only the pinned link: a late
        // hard link created after pinning is preserved. No link-count gate is
        // used here (it would be racy); unsupported platforms fail closed.
        pin.with_file(|handle| {
            require_unnamed_stream_only(handle)?;
            mark_for_posix_deletion(handle)
        })
        .map_err(map_pin_error)?;
        // Take effect on close: drop the file handle, keep the chain until the
        // pin itself is dropped.
        pin.take_file();
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod windows {
    use super::*;
    pub fn hold_recovery_file(
        _parent: &Path,
        _leaf: &Path,
        _parent_id: &StableId,
        _file_id: &StableId,
    ) -> Result<RecoveryFileProof, BackendError> {
        Err(BackendError::Unsupported {
            operation: "hold recovery file",
        })
    }

    /// Never constructed here: discarding a retained Move original is
    /// Windows-only, so this stub always fails with `Unsupported` and never
    /// reports `Absent` (not even for a missing parent or leaf).
    pub enum RecoveryDiscard {
        Discarded(RecoveryFileProof),
        Absent,
    }

    pub fn discard_recovery_file(
        _parent: &Path,
        _leaf: &Path,
        _parent_id: &StableId,
        _file_id: &StableId,
    ) -> Result<RecoveryDiscard, BackendError> {
        Err(BackendError::Unsupported {
            operation: "discard recovery file",
        })
    }

    #[allow(dead_code)]
    pub(crate) fn discard_recovery_file_with_seam(
        _parent: &Path,
        _leaf: &Path,
        _parent_id: &StableId,
        _file_id: &StableId,
        _seam: Option<&dyn Fn()>,
    ) -> Result<RecoveryDiscard, BackendError> {
        Err(BackendError::Unsupported {
            operation: "discard recovery file",
        })
    }

    pub fn pin_ntfs_regular_file(
        _root: &Path,
        _relative: &Path,
        _expected_stable_id: &StableId,
        _expected_root_id: Option<&StableId>,
    ) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
        Err(BackendError::Unsupported {
            operation: "pin immutable move source",
        })
    }

    pub fn pin_ntfs_regular_file_with_seam(
        _root: &Path,
        _relative: &Path,
        _expected_stable_id: &StableId,
        _expected_root_id: Option<&StableId>,
        _seam: Option<&dyn Fn()>,
    ) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
        Err(BackendError::Unsupported {
            operation: "pin immutable move source",
        })
    }

    pub fn pin_ntfs_regular_file_capture(
        _root: &Path,
        _relative: &Path,
        _expected_stable_id: Option<&StableId>,
        _expected_root_id: Option<&StableId>,
    ) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
        Err(BackendError::Unsupported {
            operation: "pin immutable move source",
        })
    }

    pub fn create_pin(
        _key: ObjectKey,
        _stable_id: StableId,
        _ancestors: Vec<File>,
        _chain: Vec<File>,
        _file_handle: File,
    ) -> Arc<LocalMoveSourcePin> {
        unreachable!("local move pins are Windows-only")
    }

    pub fn mark_pinned_for_deletion(_pin: &LocalMoveSourcePin) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "delete immutable move source",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn relative_validation_rejects_traversal_and_absolute() {
        assert!(validate_relative_components(Path::new("a/b.txt")).is_ok());
        assert!(validate_relative_components(Path::new("")).is_err());
        assert!(validate_relative_components(Path::new("..")).is_err());
        assert!(validate_relative_components(Path::new("../a")).is_err());
        assert!(validate_relative_components(Path::new("a/../b")).is_err());
        // `CurDir` normalizes away in `components()` and stays within root.
        assert!(validate_relative_components(Path::new("a/./b")).is_ok());
        #[cfg(not(windows))]
        assert!(validate_relative_components(Path::new(r"a:b\c/.")).is_ok());
        #[cfg(windows)]
        assert!(validate_relative_components(Path::new("C:\\a")).is_err());
        #[cfg(not(windows))]
        assert!(validate_relative_components(Path::new("/a")).is_err());
    }

    #[test]
    fn join_validated_relative_builds_native_entry_key() {
        // Regression for Windows forward-slash display paths: the entry key
        // must be rebuilt component-wise so `sub/file` encodes to the same
        // native path produced by directory listings, not to a mixed
        // `root.join("sub/file")` form.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let entry = join_validated_relative(root, Path::new("sub/file")).unwrap();
        assert_eq!(entry, root.join("sub").join("file"));
        // Forward-slash and single-component forms converge on the native
        // entry; traversal, absolute and empty inputs fail closed.
        assert!(join_validated_relative(root, Path::new("../outside")).is_err());
        assert!(join_validated_relative(root, Path::new("")).is_err());
        #[cfg(windows)]
        {
            assert!(join_validated_relative(root, Path::new("C:\\a")).is_err());
            assert_eq!(
                join_validated_relative(root, Path::new("sub\\file")).unwrap(),
                root.join("sub").join("file"),
            );
        }
        #[cfg(not(windows))]
        {
            assert!(join_validated_relative(root, Path::new("/a")).is_err());
        }
    }

    #[test]
    fn recovery_requires_raw_physical_sibling_paths() {
        let root = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\";
        let id = recovery_name(123);
        let retained = format!(r"{root}saved\{id}");
        let valid = |original: &str, saved: &str| {
            validate_recovery_locations(Path::new(original), Path::new(saved), &id).is_ok()
        };
        assert!(recovery_path(Path::new(root), true).is_ok());
        let original = format!("{root}原本");
        assert!(valid(&original, &retained));
        assert!(!valid(&original, &format!(r"{root}saved\other")));
        assert!(!valid(&original, &format!(r"{root}other\saved\{id}")));
        for tail in [
            "", ".", "..", "x\0", "x:y", "x::$DATA", r"\x", r"x\", r"a\\x", r"a\.\x", r"a\..\x",
            r"a:b\x", "a/x",
        ] {
            assert!(!valid(&format!("{root}{tail}"), &retained), "{tail:?}");
            assert!(
                !valid(&original, &format!(r"{root}{tail}\{id}")),
                "{tail:?}"
            );
        }
    }

    #[test]
    fn move_requires_a_volume_guid_directory() {
        for path in [
            r"C:\file",
            r"\\.\C:\file",
            r"\\?\GLOBALROOT\Device\file",
            r"\\server\share\file",
            r"\\?\UNC\server\share\file",
            r"\\?\Z:\file",
            r"\\?\Volume{}\file",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdeg}\file",
            r"\\?\Volume{01234567889ab-cdef-0123-456789abcdef}\file",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
        ] {
            assert!(volume_guid_root(path).is_err(), "{path}");
        }
    }

    #[test]
    fn final_path_containment_is_case_insensitive_with_separator() {
        let root = "\\\\?\\C:\\root";
        let file = "\\\\?\\C:\\ROOT\\sub\\file.txt";
        let remainder = final_path_remainder(root, file).unwrap();
        assert!(remainder.eq_ignore_ascii_case("sub\\file.txt"));
        assert!(remainder_matches_relative(
            remainder,
            Path::new("sub/file.txt")
        ));
        assert!(!remainder_matches_relative(
            remainder,
            Path::new("sub/other.txt")
        ));
        assert!(final_path_remainder(root, "\\\\?\\C:\\other\\file.txt").is_none());
        assert!(final_path_remainder(root, root).is_none());
        // Prefix without separator must not match (`root2` is not inside `root`).
        assert!(final_path_remainder(root, "\\\\?\\C:\\root2\\file.txt").is_none());
    }

    #[test]
    fn final_path_remainder_handles_trailing_separator_and_rejects_degenerate() {
        assert_eq!(
            final_path_remainder("C:/root/", "C:/root/sub/file.txt"),
            Some("sub/file.txt")
        );
        assert_eq!(
            final_path_remainder("C:/root", "C:/root/sub/file.txt"),
            Some("sub/file.txt")
        );
        assert!(final_path_remainder("C:/root", "C:/root").is_none());
        assert!(final_path_remainder("C:/root", "C:/root/").is_none());
        assert!(final_path_remainder("C:/root/", "C:/root/").is_none());
        assert!(final_path_remainder("C:/root", "C:/root//file").is_none());
        assert!(final_path_remainder("C:/root/", "C:/root//file").is_none());
        assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root\\\\file").is_none());
        assert!(final_path_remainder("C:/root", "C:/root2/file").is_none());
        assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root2\\file").is_none());
        assert_eq!(final_path_remainder("C:/ROOT/", "c:/root/sub"), Some("sub"));
        assert_eq!(
            final_path_remainder("\\\\?\\C:\\", "\\\\?\\C:\\file.txt"),
            Some("file.txt")
        );
        assert_eq!(
            final_path_remainder("\\\\?\\C:\\root\\", "\\\\?\\C:\\root\\sub\\file.txt"),
            Some("sub\\file.txt")
        );
        assert!(final_path_remainder("\\\\?\\C:\\", "\\\\?\\C:\\").is_none());
        assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root\\").is_none());
    }

    #[test]
    fn ntfs_gate_accepts_only_ntfs() {
        assert!(is_ntfs_filesystem_name("NTFS"));
        assert!(!is_ntfs_filesystem_name("FAT32"));
        assert!(!is_ntfs_filesystem_name("ReFS"));
        assert!(!is_ntfs_filesystem_name("exFAT"));
        assert!(!is_ntfs_filesystem_name(""));
    }

    #[test]
    fn remainder_mismatch_catches_resolved_reparse_name() {
        // A link `root\link -> root\target` resolving inside the root still
        // changes the final name; the remainder will not match the request.
        let root = "\\\\?\\C:\\root";
        let resolved = "\\\\?\\C:\\root\\target\\child";
        let remainder = final_path_remainder(root, resolved).unwrap();
        assert!(!remainder_matches_relative(
            remainder,
            Path::new("link/child")
        ));
        assert!(remainder_matches_relative(
            remainder,
            Path::new("target/child")
        ));
    }

    #[tokio::test]
    async fn positional_reader_serves_full_range_and_sequential_with_exact_bytes() {
        use tokio::io::AsyncReadExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bytes.bin");
        let bytes: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        std::fs::write(&path, &bytes).unwrap();

        // Full read.
        let file = std::fs::File::open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        let mut reader = PinnedPositionalReader::new(file, 0, len, Arc::new(Mutex::new(())));
        let mut full = Vec::new();
        reader.read_to_end(&mut full).await.unwrap();
        assert_eq!(full, bytes);
        assert_eq!(full.len() as u64, len);

        // Range read with explicit offset/length.
        let file = std::fs::File::open(&path).unwrap();
        let mut ranged = PinnedPositionalReader::new(file, 100, 50, Arc::new(Mutex::new(())));
        let mut part = Vec::new();
        ranged.read_to_end(&mut part).await.unwrap();
        assert_eq!(part, bytes[100..150]);
        assert_eq!(part.len(), 50);

        // Cloned handles share Windows' cursor, so independent logical offsets
        // use the same lock around each seek/read operation.
        let base = std::fs::File::open(&path).unwrap();
        let first_clone = base.try_clone().unwrap();
        let second_clone = base.try_clone().unwrap();
        drop(base);
        let read_cursor_lock = Arc::new(Mutex::new(()));
        let mut first =
            PinnedPositionalReader::new(first_clone, 0, 16, Arc::clone(&read_cursor_lock));
        let mut second = PinnedPositionalReader::new(second_clone, 16, 16, read_cursor_lock);
        let mut a = Vec::new();
        let mut b = Vec::new();
        first.read_to_end(&mut a).await.unwrap();
        second.read_to_end(&mut b).await.unwrap();
        assert_eq!(a, bytes[..16]);
        assert_eq!(b, bytes[16..32]);
    }

    #[tokio::test]
    async fn positional_readers_have_independent_concurrent_offsets() {
        use tokio::io::AsyncReadExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("concurrent.bin");
        let bytes: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();

        let base = std::fs::File::open(&path).unwrap();
        let file_a = base.try_clone().unwrap();
        let file_b = base.try_clone().unwrap();
        let total = base.metadata().unwrap().len();
        drop(base);
        let read_cursor_lock = Arc::new(Mutex::new(()));
        let mut reader_a =
            PinnedPositionalReader::new(file_a, 0, total, Arc::clone(&read_cursor_lock));
        let mut reader_b =
            PinnedPositionalReader::new(file_b, 1024, 512, Arc::clone(&read_cursor_lock));
        let (out_a, out_b) = tokio::join!(
            async {
                let mut v = Vec::new();
                reader_a.read_to_end(&mut v).await.unwrap();
                v
            },
            async {
                let mut v = Vec::new();
                reader_b.read_to_end(&mut v).await.unwrap();
                v
            }
        );
        assert_eq!(out_a, bytes);
        assert_eq!(out_b, bytes[1024..1536]);
        assert_eq!(out_a.len() as u64, total);
        assert_eq!(out_b.len(), 512);

        // Interleaved small reads also advance independent logical offsets.
        let base = std::fs::File::open(&path).unwrap();
        let file_c = base.try_clone().unwrap();
        let file_d = base.try_clone().unwrap();
        let read_cursor_lock = Arc::new(Mutex::new(()));
        let mut reader_c = PinnedPositionalReader::new(file_c, 0, 8, Arc::clone(&read_cursor_lock));
        let mut reader_d = PinnedPositionalReader::new(file_d, 8, 8, read_cursor_lock);
        let mut buf_c = [0u8; 3];
        let mut buf_d = [0u8; 3];
        reader_c.read_exact(&mut buf_c).await.unwrap();
        reader_d.read_exact(&mut buf_d).await.unwrap();
        assert_eq!(&buf_c, &bytes[..3]);
        assert_eq!(&buf_d, &bytes[8..11]);
        let mut rest_c = Vec::new();
        let mut rest_d = Vec::new();
        reader_c.read_to_end(&mut rest_c).await.unwrap();
        reader_d.read_to_end(&mut rest_d).await.unwrap();
        assert_eq!(rest_c, bytes[3..8]);
        assert_eq!(rest_d, bytes[11..16]);
    }

    #[cfg(unix)]
    #[test]
    fn file_ext_read_at_does_not_change_shared_cursor() {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::unix::fs::FileExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cursor.bin");
        let bytes = b"0123456789abcdef";
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(bytes).unwrap();
        }
        let file = std::fs::File::open(&path).unwrap();
        let mut probe = file.try_clone().unwrap();
        probe.seek(SeekFrom::Start(10)).unwrap();
        let mut direct = [0u8; 4];
        file.read_at(&mut direct, 2).unwrap();
        assert_eq!(&direct, b"2345");
        let mut cursor_buf = [0u8; 1];
        probe.read_exact(&mut cursor_buf).unwrap();
        assert_eq!(&cursor_buf, b"a");
    }
}
