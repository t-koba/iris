use std::collections::VecDeque;
use std::future::{ready, Future};
use std::io;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use iris_core_domain::types::list::{
    EntryNameOnly, EntryWithMeta, ListCursor, ListPage, ListedEntry,
};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{OperationTicket, WriteOutcome};
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use russh_sftp::protocol::FileType;
use tokio::io::AsyncRead;
use tokio::sync::{OnceCell, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::{sleep_until, Instant};

use super::{
    SftpClient, SftpConnectionOptions, SftpDirCursor, SftpError, SftpMetadata, SftpStatusCode,
};

fn remote_parent(path: &str) -> Option<String> {
    let (parent, _) = path.trim_end_matches('/').rsplit_once('/')?;
    Some(if parent.is_empty() { "/" } else { parent }.into())
}

fn join_remote_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        return segment.to_owned();
    }
    format!("{}/{segment}", base.trim_end_matches('/'))
}

const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const MAX_LISTING_PROBES: usize = 4;
const MAX_IDLE_CURSORS: usize = 16;
const CURSOR_TTL: Duration = Duration::from_secs(30);

/// Read-only SFTP backend. Call [`BackendAdapter::connect`] before using [`Self::root_ref`].
/// Object keys are absolute remote paths; display paths are relative to the canonical root.
/// The root restricts references lexically, not through server-side symlinks.
///
/// Paths use `/` separators on every platform. UTF-8 names are not normalized or rewritten.
/// Any name containing U+FFFD is unsupported: `russh-sftp` decodes filename bytes with
/// `String::from_utf8(...).unwrap_or_else(|_| String::from_utf8_lossy(...))`, so invalid
/// bytes and a literal U+FFFD are indistinguishable after decoding. The adapter fails
/// closed and never addresses such names on the wire: a canonical root containing U+FFFD
/// is rejected, listed entries containing it are surfaced only as `is_inaccessible`, and
/// every other operation rejects such paths before any network I/O. `local_path_is_lossy`
/// stays `false` (it describes local filesystem paths) and is not used for this check.
///
/// Entries whose READDIR attributes lack a recognized type are checked with LSTAT and,
/// if still untyped, OPENDIR and CLOSE. Per-object status failures that leave type
/// genuinely unknown (NoSuchFile, PermissionDenied, Failure) do not make the entry
/// inaccessible; network and protocol failures propagate as [`BackendError`].
/// Unknown-type probes run with at most four concurrent entries per page, preserving
/// server order while holding only one chunk's futures at once. Known types need no
/// extra I/O and never touch the probe semaphore.
///
/// List cursors are single-use and bound to their directory. At most 16 idle cursors are
/// retained per adapter, for up to 30 seconds since their last page. A final page may be empty
/// when the server returns EOF separately from the last batch of names.
pub struct SftpAdapter {
    backend_id: BackendId,
    options: SftpConnectionOptions,
    remote_root: String,
    connected: OnceCell<Connected>,
    cursors: CursorRegistry,
}

struct Connected {
    client: SftpClient,
    root: String,
    listing_probes: Semaphore,
}

impl Connected {
    /// Resolve directory navigability for an entry whose READDIR attributes were untyped.
    ///
    /// `is_type_known` remains false after OPENDIR succeeds: it proves the target
    /// is navigable as a directory but cannot distinguish a directory from a
    /// symlink to one. Per-object status failures leave both facts uncertain;
    /// network and protocol failures abort the page.
    async fn probe_listed_kind(
        &self,
        object: &ObjectRef,
    ) -> Result<(FileType, bool), BackendError> {
        let _permit = self
            .listing_probes
            .acquire()
            .await
            .map_err(|_| internal(io::Error::other("SFTP listing probes shut down")))?;
        let path = &object.key.stable_id.0;
        // LSTAT preserves link identity whenever the server reports type bits.
        let attrs = match self.client.lstat(path).await {
            Ok(attrs) => attrs,
            Err(error) => {
                check_untyped_status(error, object)?;
                return Ok((FileType::Other, false));
            }
        };
        let kind = attrs.file_type();
        if !kind.is_other() {
            return Ok((kind, true));
        }
        // READDIR/LSTAT gave no type. OPENDIR success proves navigability but
        // cannot rule out a symlink; a status failure proves neither type nor access.
        let cursor = match self.client.open_dir(path).await {
            Ok(cursor) => cursor,
            Err(error) => {
                check_untyped_status(error, object)?;
                return Ok((FileType::Other, false));
            }
        };
        cursor
            .close()
            .await
            .map_err(|error| protocol_error(error, object, "determine listed entry type"))?;
        Ok((FileType::Dir, false))
    }
}

/// Status failures cannot establish a type. Every other failure, including
/// connection loss and protocol errors, propagates as [`BackendError`].
fn check_untyped_status(error: SftpError, object: &ObjectRef) -> Result<(), BackendError> {
    match &error {
        SftpError::Status(status)
            if matches!(
                status.status_code,
                SftpStatusCode::NoSuchFile
                    | SftpStatusCode::PermissionDenied
                    | SftpStatusCode::Failure
            ) =>
        {
            Ok(())
        }
        _ => Err(protocol_error(error, object, "determine listed entry type")),
    }
}

impl SftpAdapter {
    /// Configure an absolute remote root. Call `connect` to resolve it and verify that
    /// it is a directory before constructing or using references.
    pub fn new(
        backend_id: BackendId,
        options: SftpConnectionOptions,
        remote_root: impl Into<String>,
    ) -> Result<Self, BackendError> {
        let remote_root = remote_root.into();
        if !remote_root.starts_with('/')
            || remote_root.contains('\0')
            || remote_root.contains('\u{FFFD}')
        {
            return Err(invalid_input("SFTP root must be an absolute remote path"));
        }
        Ok(Self {
            backend_id,
            options,
            remote_root,
            connected: OnceCell::new(),
            cursors: CursorRegistry::default(),
        })
    }

    /// No network probe: reject sessions already known to be unusable.
    pub fn has_session(&self) -> bool {
        self.connected
            .get()
            .is_some_and(|session| !session.client.is_retired())
    }

    /// Return the connected backend's root reference (with an empty display path).
    pub fn root_ref(&self) -> Result<ObjectRef, BackendError> {
        Ok(self.make_ref(&self.connected()?.root, "", None))
    }

    async fn connect_with(
        &self,
        client: impl Future<Output = Result<SftpClient, String>>,
    ) -> Result<BackendSession, BackendError> {
        let connected = self
            .connected
            .get_or_try_init(|| async {
                let client = client
                    .await
                    .map_err(|error| internal(io::Error::other(error)))?;
                let configured = self.make_ref(&self.remote_root, &self.remote_root, None);
                let root = client
                    .canonicalize(&self.remote_root)
                    .await
                    .map_err(|error| protocol_error(error, &configured, "canonicalize"))?;
                if root.contains('\u{FFFD}') {
                    return Err(invalid_input(
                        "SFTP root contains an unsupported U+FFFD character",
                    ));
                }
                if relative_to_root("/", &root).is_none() {
                    return Err(invalid_input("SFTP server returned a non-canonical root"));
                }
                probe_directory(&client, &root)
                    .await
                    .map_err(|error| protocol_error(error, &configured, "verify root directory"))?;
                Ok(Connected {
                    client,
                    root,
                    listing_probes: Semaphore::new(MAX_LISTING_PROBES),
                })
            })
            .await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: format!(
                "SFTP: {}:{}{}",
                self.options.host, self.options.port, connected.root
            ),
        })
    }

    fn connected(&self) -> Result<&Connected, BackendError> {
        self.connected.get().ok_or_else(|| {
            internal(io::Error::new(
                io::ErrorKind::NotConnected,
                "SFTP adapter is not connected",
            ))
        })
    }

    fn resolve<'a>(
        &self,
        object: &'a ObjectRef,
    ) -> Result<(&Connected, &'a str, &'a str), BackendError> {
        if object.key.backend_id != self.backend_id {
            return Err(invalid_input("SFTP reference belongs to another backend"));
        }
        object.ensure_operable()?;
        let path = &object.key.stable_id.0;
        if path.contains('\u{FFFD}') {
            return Err(invalid_input(
                "SFTP path contains an unsupported U+FFFD character",
            ));
        }
        let connected = self.connected()?;
        let relative = relative_to_root(&connected.root, path).ok_or_else(|| {
            invalid_input("SFTP reference is not a canonical path within the root")
        })?;
        Ok((connected, path, relative))
    }

    fn make_ref(
        &self,
        path: &str,
        relative: &str,
        parent_stable_id: Option<StableId>,
    ) -> ObjectRef {
        ObjectRef {
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(path.to_owned()),
            },
            display_path: relative.to_owned(),
            parent_stable_id,
            context: None,
            local_path_is_lossy: false,
        }
    }

    fn child_ref(&self, path: &str, relative: &str, name: &str) -> Result<ObjectRef, BackendError> {
        if !valid_name(name) {
            return Err(invalid_input("invalid SFTP child name"));
        }
        Ok(self.make_ref(
            &join_remote_path(path, name),
            &join_remote_path(relative, name),
            Some(StableId(path.to_owned())),
        ))
    }
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0']) && !name.contains('\u{FFFD}')
}

fn relative_to_root<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if path == root {
        return Some("");
    }
    let relative = path
        .strip_prefix(root.trim_end_matches('/'))?
        .strip_prefix('/')?;
    relative.split('/').all(valid_name).then_some(relative)
}

// Match BackendAdapter's boxed futures without a proc-macro dependency.
type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + Send + 'a>>;

// Reject required mutation methods immediately, including the default buffering write.
macro_rules! unsupported_operations {
    ($(fn $op:ident [$($borrow:lifetime),+] ($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $op<'s, $($borrow,)+ 'a>(&'s self, $($arg: $ty),*) -> BackendFuture<'a, $out>
        where 's: 'a, $($borrow: 'a,)+ Self: 'a,
        {
            Box::pin(ready(Err(BackendError::Unsupported { operation: stringify!($op) })))
        }
    )*};
}

impl BackendAdapter for SftpAdapter {
    fn connect<'s, 'a>(&'s self) -> BackendFuture<'a, BackendSession>
    where
        's: 'a,
        Self: 'a,
    {
        Box::pin(self.connect_with(SftpClient::connect(&self.options)))
    }

    fn list_names<'s, 'o, 'a>(
        &'s self,
        dir: &'o ObjectRef,
        cursor: Option<ListCursor>,
    ) -> BackendFuture<'a, ListPage>
    where
        's: 'a,
        'o: 'a,
        Self: 'a,
    {
        Box::pin(async move {
            let (connected, path, relative) = self.resolve(dir)?;
            let mut cursor = match cursor {
                Some(token) => self.cursors.take(token, path)?,
                None => connected
                    .client
                    .open_dir(path)
                    .await
                    .map_err(|error| protocol_error(error, dir, "open directory"))?,
            };
            let Some(entries) = cursor
                .next_page(PAGE_SIZE)
                .await
                .map_err(|error| protocol_error(error, dir, "read directory"))?
            else {
                return Ok(ListPage {
                    entries: Vec::new(),
                    next_cursor: None,
                });
            };
            struct PendingEntry {
                object_ref: ObjectRef,
                name: String,
                kind: FileType,
                type_known: bool,
                size: Option<u64>,
                mtime: Option<SystemTime>,
                ambiguous: bool,
            }
            let mut pending: Vec<PendingEntry> = Vec::with_capacity(entries.len());
            let mut probe_positions: Vec<usize> = Vec::new();
            for entry in entries {
                let ambiguous_name = entry.name.contains('\u{FFFD}');
                let object_ref = if ambiguous_name {
                    // Surface the name for display only. `resolve` rejects the
                    // embedded path before I/O; `local_path_is_lossy` stays false.
                    self.make_ref(
                        &join_remote_path(path, &entry.name),
                        &join_remote_path(relative, &entry.name),
                        Some(StableId(path.to_owned())),
                    )
                } else {
                    self.child_ref(path, relative, &entry.name)?
                };
                let kind = entry.metadata.file_type();
                let type_known = !kind.is_other();
                if !type_known && !ambiguous_name {
                    probe_positions.push(pending.len());
                }
                pending.push(PendingEntry {
                    object_ref,
                    name: entry.name,
                    kind,
                    type_known,
                    size: entry.metadata.size,
                    mtime: entry.metadata.modified().ok(),
                    ambiguous: ambiguous_name,
                });
            }
            // Unknown-type probes run with at most MAX_LISTING_PROBES entries in
            // flight per page (and per connection via the probe semaphore),
            // preserving server order. Only one chunk's futures exist at once, so
            // no unbounded queue of tasks or futures is ever held. Known types
            // take the fast path above with zero extra I/O.
            for chunk in probe_positions.chunks(MAX_LISTING_PROBES) {
                match chunk {
                    [a] => {
                        let (kind, type_known) =
                            connected.probe_listed_kind(&pending[*a].object_ref).await?;
                        pending[*a].kind = kind;
                        pending[*a].type_known = type_known;
                    }
                    [a, b] => {
                        let (first, second) = tokio::join!(
                            connected.probe_listed_kind(&pending[*a].object_ref),
                            connected.probe_listed_kind(&pending[*b].object_ref)
                        );
                        let first = first?;
                        let second = second?;
                        pending[*a].kind = first.0;
                        pending[*a].type_known = first.1;
                        pending[*b].kind = second.0;
                        pending[*b].type_known = second.1;
                    }
                    [a, b, c] => {
                        let (first, second, third) = tokio::join!(
                            connected.probe_listed_kind(&pending[*a].object_ref),
                            connected.probe_listed_kind(&pending[*b].object_ref),
                            connected.probe_listed_kind(&pending[*c].object_ref)
                        );
                        let first = first?;
                        let second = second?;
                        let third = third?;
                        pending[*a].kind = first.0;
                        pending[*a].type_known = first.1;
                        pending[*b].kind = second.0;
                        pending[*b].type_known = second.1;
                        pending[*c].kind = third.0;
                        pending[*c].type_known = third.1;
                    }
                    [a, b, c, d] => {
                        let (first, second, third, fourth) = tokio::join!(
                            connected.probe_listed_kind(&pending[*a].object_ref),
                            connected.probe_listed_kind(&pending[*b].object_ref),
                            connected.probe_listed_kind(&pending[*c].object_ref),
                            connected.probe_listed_kind(&pending[*d].object_ref)
                        );
                        let first = first?;
                        let second = second?;
                        let third = third?;
                        let fourth = fourth?;
                        pending[*a].kind = first.0;
                        pending[*a].type_known = first.1;
                        pending[*b].kind = second.0;
                        pending[*b].type_known = second.1;
                        pending[*c].kind = third.0;
                        pending[*c].type_known = third.1;
                        pending[*d].kind = fourth.0;
                        pending[*d].type_known = fourth.1;
                    }
                    _ => unreachable!("chunks are bounded by MAX_LISTING_PROBES"),
                }
            }
            let listed = pending
                .into_iter()
                .map(|entry| {
                    let is_inaccessible = entry.ambiguous;
                    let name = EntryNameOnly {
                        object_ref: entry.object_ref,
                        name: entry.name,
                        is_dir: entry.kind.is_dir(),
                        is_symlink: entry.kind.is_symlink(),
                        is_type_known: entry.type_known,
                        is_inaccessible,
                    };
                    if entry.type_known {
                        ListedEntry::NameOnly(name)
                    } else {
                        // READDIR metadata is useful even when type flags and the
                        // bounded probes cannot establish whether this is a file,
                        // directory, or symlink. Do not trigger background reads
                        // or label it inaccessible merely because type is unknown.
                        ListedEntry::WithMeta(EntryWithMeta {
                            name,
                            size: entry.size,
                            mtime: entry.mtime,
                            ctime: None,
                        })
                    }
                })
                .collect();
            Ok(ListPage {
                entries: listed,
                next_cursor: Some(
                    self.cursors
                        .insert(path, cursor, Instant::now() + CURSOR_TTL),
                ),
            })
        })
    }

    fn stat<'s, 'o, 'a>(&'s self, object: &'o ObjectRef) -> BackendFuture<'a, MetadataResult>
    where
        's: 'a,
        'o: 'a,
        Self: 'a,
    {
        Box::pin(async move {
            let (connected, path, _) = self.resolve(object)?;
            metadata(&connected.client, path, object).await
        })
    }

    fn read<'s, 'o, 'a>(
        &'s self,
        object: &'o ObjectRef,
        range: Option<ByteRange>,
    ) -> BackendFuture<'a, ReadHandle>
    where
        's: 'a,
        'o: 'a,
        Self: 'a,
    {
        Box::pin(async move {
            let (connected, path, _) = self.resolve(object)?;
            // STAT provides a size hint. Missing type bits don't prevent trying
            // a read-only OPEN; the server decides whether the path can be opened.
            let attrs = stat_attributes(&connected.client, path, object).await?;
            if attrs.file_type().is_dir() {
                return Err(invalid_input("cannot read an SFTP directory as a file"));
            }
            // A full regular-file transfer can pipeline exact extents. Keep
            // range previews and unknown-size streams demand-driven.
            if let (None, Some(size), true) = (&range, attrs.size, attrs.file_type().is_file()) {
                let handle = connected
                    .client
                    .open_handle(path, Some(super::OpenFlags::READ))
                    .await
                    .map_err(|error| protocol_error(error, object, "open for read"))?;
                return Ok(Arc::new(handle).full_read(size));
            }
            let offset = range.as_ref().map_or(0, |range| range.offset);
            let length = range.as_ref().and_then(|range| range.length);
            let stream = connected
                .client
                .open_read(path, offset, length)
                .await
                .map_err(|error| protocol_error(error, object, "open for read"))?;
            Ok(ReadHandle {
                stream: Box::pin(stream),
                // The size is a snapshot, not a revision pin. The stream stops at the
                // requested length or the server's actual EOF, whichever comes first.
                content_length: match (attrs.size, length) {
                    (Some(size), requested) => {
                        let available = size.saturating_sub(offset);
                        Some(available.min(requested.unwrap_or(available)))
                    }
                    // A positive requested length bounds the stream; it does not prove
                    // that the server has that many bytes when STAT omits size.
                    (None, Some(0)) => Some(0),
                    (None, _) => None,
                },
                content_range: range,
            })
        })
    }

    fn object_ref_for_child(
        &self,
        parent: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        let (_, path, relative) = self.resolve(parent)?;
        self.child_ref(path, relative, name).map(Some)
    }

    fn object_ref_for_relative_path(
        &self,
        relative: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        if relative.is_empty() {
            return self.root_ref().map(Some);
        }
        if !relative.split('/').all(valid_name) {
            return Err(invalid_input("invalid SFTP relative path"));
        }
        let path = join_remote_path(&self.connected()?.root, relative);
        Ok(Some(self.make_ref(
            &path,
            relative,
            remote_parent(&path).map(StableId),
        )))
    }

    fn get_metadata<'s, 'o, 'a>(
        &'s self,
        object: &'o ObjectRef,
        _level: MetadataLevel,
    ) -> BackendFuture<'a, MetadataResult>
    where
        's: 'a,
        'o: 'a,
        Self: 'a,
    {
        self.stat(object)
    }

    fn get_stable_id<'s, 'o, 'a>(&'s self, object: &'o ObjectRef) -> BackendFuture<'a, StableId>
    where
        's: 'a,
        'o: 'a,
        Self: 'a,
    {
        Box::pin(ready(
            self.resolve(object).map(|_| object.key.stable_id.clone()),
        ))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: true,
            ..CapabilitySet::default()
        }
    }

    unsupported_operations! {
        fn write_object ['o] (_dst: &'o ObjectRef, _data: Vec<u8>, _on_conflict: ConflictResolution) -> OperationTicket;
        fn write_from_reader ['o] (_dst: &'o ObjectRef, _reader: Pin<Box<dyn AsyncRead + Send>>, _length: Option<u64>, _on_conflict: ConflictResolution) -> WriteOutcome;
        fn mkdir ['o, 'n] (_parent: &'o ObjectRef, _name: &'n str) -> ObjectRef;
        fn copy ['src, 'dst] (_src: &'src ObjectRef, _dst: &'dst ObjectRef, _options: CopyOptions) -> OperationTicket;
        fn move_object ['src, 'dst] (_src: &'src ObjectRef, _dst: &'dst ObjectRef, _options: MoveOptions) -> OperationTicket;
        fn delete ['o] (_object: &'o ObjectRef, _mode: DeleteMode) -> OperationTicket;
    }
}

async fn probe_directory(client: &SftpClient, path: &str) -> Result<(), SftpError> {
    client.open_dir(path).await?.close().await
}

async fn stat_attributes(
    client: &SftpClient,
    path: &str,
    object: &ObjectRef,
) -> Result<SftpMetadata, BackendError> {
    client
        .stat(path)
        .await
        .map_err(|error| protocol_error(error, object, "stat"))
}

async fn metadata(
    client: &SftpClient,
    path: &str,
    object: &ObjectRef,
) -> Result<MetadataResult, BackendError> {
    let attrs = stat_attributes(client, path, object).await?;
    let kind = attrs.file_type();
    let (is_dir, is_type_known) = if kind.is_other() {
        // OPENDIR success proves a directory; a per-object status failure does
        // not prove either a regular file or that it cannot be read.
        match client.open_dir(path).await {
            Ok(cursor) => {
                cursor.close().await.map_err(|error| {
                    protocol_error(error, object, "determine type by opening directory")
                })?;
                (true, false)
            }
            Err(error) => {
                check_untyped_status(error, object)?;
                (false, false)
            }
        }
    } else {
        (kind.is_dir(), true)
    };
    Ok(MetadataResult {
        level: MetadataLevel::L1,
        is_dir,
        is_type_known,
        size: if is_dir && is_type_known {
            None
        } else {
            attrs.size
        },
        mtime: attrs.modified().ok(),
        ctime: None,
        content_type: None,
        etag: None,
    })
}

#[derive(Default)]
struct CursorRegistry(Arc<Mutex<VecDeque<IdleCursor>>>);

struct IdleCursor {
    id: u64,
    path: String,
    cursor: SftpDirCursor,
    deadline: Instant,
    _expiry: AbortOnDrop,
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl CursorRegistry {
    fn insert(&self, path: &str, cursor: SftpDirCursor, deadline: Instant) -> ListCursor {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if idle.len() == MAX_IDLE_CURSORS {
            idle.pop_front();
        }
        // Hold the lock until registered. The timer cannot keep the adapter's registry alive.
        let registry = Arc::downgrade(&self.0);
        let expiry = tokio::spawn(async move {
            sleep_until(deadline).await;
            if let Some(registry) = registry.upgrade() {
                registry
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retain(|entry| entry.id != id);
            }
        });
        idle.push_back(IdleCursor {
            id,
            path: path.to_owned(),
            cursor,
            deadline,
            _expiry: AbortOnDrop(expiry.abort_handle()),
        });
        ListCursor(format!("sftp:{id}"))
    }

    fn take(&self, token: ListCursor, path: &str) -> Result<SftpDirCursor, BackendError> {
        let invalid = || invalid_input("invalid, expired or consumed SFTP list cursor");
        let id = token
            .0
            .strip_prefix("sftp:")
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        let mut idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let entry = idle
            .iter()
            .position(|entry| entry.id == id && entry.path == path)
            .and_then(|idx| idle.remove(idx))
            .ok_or_else(invalid)?;
        if Instant::now() >= entry.deadline {
            return Err(invalid());
        }
        Ok(entry.cursor)
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> BackendError {
    BackendError::Internal(Box::new(error))
}

fn invalid_input(message: &'static str) -> BackendError {
    internal(io::Error::new(io::ErrorKind::InvalidInput, message))
}

fn protocol_error(error: SftpError, object: &ObjectRef, operation: &'static str) -> BackendError {
    match error {
        SftpError::Status(ref status) => match status.status_code {
            SftpStatusCode::NoSuchFile => BackendError::NotFound {
                object: Box::new(object.clone()),
            },
            SftpStatusCode::PermissionDenied => BackendError::PermissionDenied {
                object: Box::new(object.clone()),
                operation,
            },
            SftpStatusCode::OpUnsupported => BackendError::Unsupported { operation },
            SftpStatusCode::NoConnection | SftpStatusCode::ConnectionLost => {
                BackendError::Network(NetworkErrorDetail {
                    message: error.to_string(),
                    is_timeout: false,
                })
            }
            _ => internal(error),
        },
        SftpError::Timeout | SftpError::IO(_) => BackendError::Network(NetworkErrorDetail {
            message: error.to_string(),
            is_timeout: matches!(error, SftpError::Timeout),
        }),
        _ => internal(error),
    }
}

#[cfg(test)]
mod tests;
