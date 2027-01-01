#[cfg(target_os = "linux")]
mod gvfs_listing;
#[cfg(any(target_os = "macos", test))]
mod macos_listing;

#[cfg(test)]
use super::staged_write::install_with_conflict_using;
#[cfg(all(test, windows))]
use super::staged_write::open_verified_staged_writer;
use super::staged_write::{conflict_for, install_with_conflict, WriteDestination};
#[cfg(test)]
use crate::common::rename_no_replace;
use crate::common::{open_file_for_read, write_range_to_file, write_stream_to_open_file};
use crate::localfs::capabilities::localfs_capabilities;
use crate::localfs::move_pin::{
    self, local_move_pin, pinned_context, reject_pinned_path_operation, require_move_source_pin,
    LocalMoveSourcePin,
};
use crate::localfs::stable_id::get_stable_id;
use async_trait::async_trait;
use iris_core_domain::backend_adapter::{BackendAdapter, RangeWriteSession};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::list::{
    EntryNameOnly, EntryWithMeta, ListCursor, ListPage, ListedEntry,
};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use iris_platform_integration::copy::ensure_distinct_files;
use iris_platform_integration::path::ensure_within;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;
use tracing::debug;

const LOCAL_LIST_PAGE_SIZE: usize = 100;
const LOCAL_LIST_CURSOR_PREFIX: &str = "localfs:";
const MAX_ACTIVE_LIST_CURSORS: usize = 64;
const LIST_CURSOR_TTL: Duration = Duration::from_secs(30);

/// Metadata of a local file or directory; the content type is guessed from the name.
pub fn metadata_result(
    path: &Path,
    metadata: &std::fs::Metadata,
    level: MetadataLevel,
) -> MetadataResult {
    MetadataResult {
        level,
        is_dir: metadata.is_dir(),
        is_type_known: true,
        size: metadata.is_file().then_some(metadata.len()),
        mtime: metadata.modified().ok(),
        ctime: metadata.created().ok(),
        content_type: mime_guess::from_path(path)
            .first()
            .map(|mime| mime.to_string()),
        etag: None,
    }
}

/// Optional per-operation transport for a private sibling stage. Returning
/// false requires an untouched reader and an empty, rewound file.
#[async_trait]
pub trait StageTransport: Send + Sync {
    /// Windows retained Move verifies the installed file, not the stage.
    /// Only the identity-checked, single-use link is offered to the transport.
    #[cfg(windows)]
    async fn open_installed_link(
        &self,
        _path: &Path,
        _meta: &std::fs::Metadata,
    ) -> Option<ReadHandle> {
        None
    }

    async fn try_write(
        &self,
        path: &Path,
        stage: &mut fs::File,
        reader: Pin<&mut (dyn AsyncRead + Send)>,
        length: u64,
        readback: Option<&mut dyn iris_core_domain::types::read_handle::StageReadback>,
    ) -> std::io::Result<bool>;
}

pub const NFS_NO_REPLACE_UNAVAILABLE: &str = "atomic non-overwrite mutation on NFS share";

/// Local file system adapter, also used for network mounts such as NFS.
pub struct LocalFsAdapter {
    root: PathBuf,
    backend_id: BackendId,
    can_clone: bool,
    /// Network mount: no trash, range writes, reflink or unverified no-replace mutations.
    network_mount: bool,
    pub(super) transport: Option<Box<dyn StageTransport>>,
    #[cfg(windows)]
    pub(super) installed_share: Option<Box<std::sync::OnceLock<move_pin::windows::InstalledShare>>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    verification: Option<std::sync::Arc<super::verified_move::VerifiedMove>>,
    ticket_counter: AtomicU64,
    list_cursors: Mutex<LocalListCursorRegistry>,
    /// Trusted root identity selected at construction (native volume:file_index
    /// where available). `pin_move_source` requires this identity and validates
    /// the retained root handle against it so a root replacement between
    /// adapter setup and pin fails closed. `None` when the root was
    /// missing/unreadable at setup; pinning then fails closed.
    pinned_root_id: Option<StableId>,
}

mod backend;
mod range_write;
#[cfg(windows)]
mod windows_listing;

use range_write::*;

/// One directory entry read in a blocking batch, before it becomes a
/// `ListedEntry`.
struct RawListEntry {
    path: PathBuf,
    name: String,
    entry_type: RawEntryType,
    /// Size and times the directory read itself already returned, when it
    /// returns any (native bulk readers). `None` on every other path.
    bulk_attrs: Option<BulkAttrs>,
}

/// Level-L1 facts a bulk directory read carries with the entry name.
struct BulkAttrs {
    size: Option<u64>,
    mtime: SystemTime,
    ctime: Option<SystemTime>,
}

/// A directory entry's type as far as listing needs it.
#[derive(Clone, Copy)]
enum RawEntryType {
    Known { is_dir: bool, is_symlink: bool },
    Unknown,
}

impl From<std::io::Result<std::fs::FileType>> for RawEntryType {
    fn from(file_type: std::io::Result<std::fs::FileType>) -> Self {
        match file_type {
            Ok(file_type) => Self::Known {
                #[cfg(windows)]
                is_dir: {
                    use std::os::windows::fs::FileTypeExt;
                    file_type.is_dir() || file_type.is_symlink_dir()
                },
                #[cfg(not(windows))]
                is_dir: file_type.is_dir(),
                is_symlink: file_type.is_symlink(),
            },
            Err(_) => Self::Unknown,
        }
    }
}

#[cfg(windows)]
type DirectoryReader = windows_listing::DirectoryReader;
#[cfg(all(not(windows), not(target_os = "macos")))]
type DirectoryReader = std::fs::ReadDir;
#[cfg(target_os = "macos")]
type DirectoryReader = macos_listing::BulkDir;

struct LocalListCursorState {
    read_dir: Option<DirectoryReader>,
    parent_stable_id: StableId,
    ready: VecDeque<ListedEntry>,
    last_used: Instant,
}

struct LocalListCursorRegistry {
    next_id: u64,
    states: HashMap<u64, LocalListCursorState>,
}

impl Default for LocalListCursorRegistry {
    fn default() -> Self {
        Self {
            next_id: 1,
            states: HashMap::new(),
        }
    }
}

impl LocalListCursorRegistry {
    fn insert(&mut self, mut state: LocalListCursorState, now: Instant) -> ListCursor {
        self.evict_expired(now);
        while self.states.len() >= MAX_ACTIVE_LIST_CURSORS {
            let Some(oldest_id) = self
                .states
                .iter()
                .min_by_key(|(_, state)| state.last_used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.states.remove(&oldest_id);
        }

        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        state.last_used = now;
        self.states.insert(id, state);
        ListCursor(format!("{LOCAL_LIST_CURSOR_PREFIX}{id}"))
    }

    fn take(
        &mut self,
        cursor: &ListCursor,
        now: Instant,
    ) -> Result<LocalListCursorState, BackendError> {
        self.evict_expired(now);
        let id = parse_local_list_cursor(cursor)?;
        self.states.remove(&id).ok_or_else(|| {
            invalid_cursor_error(
                &cursor.0,
                "localfs list cursor is expired or already consumed",
            )
        })
    }

    fn evict_expired(&mut self, now: Instant) {
        self.states
            .retain(|_, state| now.saturating_duration_since(state.last_used) <= LIST_CURSOR_TTL);
    }
}

impl LocalFsAdapter {
    pub fn new(root: PathBuf, backend_id: BackendId) -> Self {
        // Trusted root identity: the native stable id of the root at selection
        // time. Missing/unreadable roots yield `None`; pinning then fails
        // closed instead of accepting a live root without binding.
        let pinned_root_id = get_stable_id(&root).ok();
        Self {
            root,
            backend_id,
            can_clone: cfg!(any(target_os = "linux", target_os = "macos")),
            network_mount: false,
            transport: None,
            #[cfg(windows)]
            installed_share: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            verification: None,
            ticket_counter: AtomicU64::new(1),
            list_cursors: Mutex::new(LocalListCursorRegistry::default()),
            pinned_root_id,
        }
    }

    /// Network mounts use conservative, non-cloning staged writes.
    pub fn network_mount(root: PathBuf, backend_id: BackendId) -> Self {
        Self {
            root,
            backend_id,
            can_clone: false,
            network_mount: true,
            transport: None,
            #[cfg(windows)]
            installed_share: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            verification: None,
            ticket_counter: AtomicU64::new(1),
            list_cursors: Mutex::new(LocalListCursorRegistry::default()),
            pinned_root_id: None,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_move_verification(
        mut self,
        verification: std::sync::Arc<super::verified_move::VerifiedMove>,
    ) -> Self {
        self.verification = Some(verification);
        self
    }

    pub fn with_stage_transport(mut self, transport: impl StageTransport + 'static) -> Self {
        self.transport = Some(Box::new(transport));
        self
    }

    /// Blocking: retain the selected local NTFS destination ancestry through
    /// the relay. Use the borrowed relay target with Fail semantics;
    /// the reservation neither opens the leaf nor guarantees its absence.
    #[cfg(windows)]
    pub fn reserve_move_destination(
        &self,
        relative: &Path,
    ) -> Result<move_pin::windows::MoveDestinationReservation, BackendError> {
        self.reserve_destination(relative, false)
    }

    #[cfg(windows)]
    pub fn reserve_share_destination(
        &self,
        relative: &Path,
    ) -> Result<move_pin::windows::MoveDestinationReservation, BackendError> {
        self.reserve_destination(relative, true)
    }

    #[cfg(windows)]
    fn reserve_destination(
        &self,
        relative: &Path,
        share: bool,
    ) -> Result<move_pin::windows::MoveDestinationReservation, BackendError> {
        let expected = self
            .pinned_root_id
            .as_ref()
            .filter(|_| !self.network_mount)
            .ok_or(BackendError::Unsupported {
                operation: "reserve move destination without trusted local root",
            })?;
        move_pin::windows::reserve_move_destination(
            &self.root,
            relative,
            expected,
            &self.backend_id,
            share,
        )
    }

    /// Classifies a filesystem error for `object`: a missing path or a denied
    /// one reaches the UI as itself instead of as an internal failure.
    fn object_error(
        object: &ObjectRef,
        operation: &'static str,
        error: std::io::Error,
    ) -> BackendError {
        match error.kind() {
            std::io::ErrorKind::NotFound => BackendError::NotFound {
                object: Box::new(object.clone()),
            },
            std::io::ErrorKind::PermissionDenied => BackendError::PermissionDenied {
                object: Box::new(object.clone()),
                operation,
            },
            _ => BackendError::Internal(Box::new(error)),
        }
    }

    fn resolve(&self, object: &ObjectRef) -> Result<PathBuf, BackendError> {
        object.ensure_operable()?;
        let relative = Path::new(&object.display_path);
        ensure_within(&self.root, relative).map_err(|e| BackendError::Internal(Box::new(e)))
    }

    fn check_conflict_support(&self, resolution: &ConflictResolution) -> Result<(), BackendError> {
        // A local rename flag does not establish server-side exclusion on arbitrary NFS.
        // Until that protocol guarantee is verified, reject rather than emulate replacement.
        if self.network_mount && !matches!(resolution, ConflictResolution::Overwrite) {
            return Err(BackendError::Unsupported {
                operation: NFS_NO_REPLACE_UNAVAILABLE,
            });
        }
        Ok(())
    }

    fn early_conflict(
        dst_path: &Path,
        display_path: &str,
        resolution: &ConflictResolution,
    ) -> Result<(), BackendError> {
        Self::early_conflict_using(dst_path, display_path, resolution, |path| {
            std::fs::symlink_metadata(path)
        })
    }

    fn early_conflict_using(
        dst_path: &Path,
        display_path: &str,
        resolution: &ConflictResolution,
        inspect: impl FnOnce(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> Result<(), BackendError> {
        if !matches!(
            resolution,
            ConflictResolution::Fail | ConflictResolution::Skip
        ) {
            return Ok(());
        }
        // Inexpensive pre-check so existing Fail/Skip targets never stage payloads.
        // Uses symlink_metadata so directories and dangling links count as occupied.
        // The final no-replace install remains the authority and closes races.
        match inspect(dst_path) {
            Ok(_) => Err(conflict_for(display_path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            // An uncertain existence check must not consume or stage the payload.
            Err(error) => Err(BackendError::Internal(Box::new(error))),
        }
    }

    fn next_ticket(&self, kind: OperationKind) -> OperationTicket {
        let id = self.ticket_counter.fetch_add(1, Ordering::Relaxed);
        OperationTicket {
            id: TicketId(id),
            kind,
        }
    }

    pub(super) fn make_object_ref(
        &self,
        path: &Path,
        parent_stable_id: Option<StableId>,
    ) -> Result<ObjectRef, BackendError> {
        let display_path = path
            .strip_prefix(&self.root)
            .map_err(|e| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "path '{}' is outside root '{}': {}",
                        path.display(),
                        self.root.display(),
                        e
                    ),
                )))
            })?
            .to_string_lossy()
            .to_string();
        // Directory-entry key: path-encoded so each listed name is distinct.
        // Listings carry no native identity; `pin_move_source` captures the
        // identity from the pinned handle at pin time and mkdir targets never
        // pin.
        let stable_id = StableId(iris_platform_integration::staging::encode_path(path));
        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: path.to_str().is_none(),
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id,
            },
            parent_stable_id,
            display_path,
        })
    }

    async fn initial_list_cursor_state(
        &self,
        dir: &ObjectRef,
    ) -> Result<LocalListCursorState, BackendError> {
        let dir_path = self.resolve(dir)?;
        let read_dir = tokio::task::spawn_blocking(move || open_directory(dir_path))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?
            .map_err(|e| Self::object_error(dir, "list directory", e))?;

        Ok(LocalListCursorState {
            read_dir: Some(read_dir),
            parent_stable_id: dir.key.stable_id.clone(),
            ready: VecDeque::new(),
            last_used: Instant::now(),
        })
    }

    async fn take_list_cursor_state(
        &self,
        cursor: ListCursor,
    ) -> Result<LocalListCursorState, BackendError> {
        let mut registry = self.list_cursors.lock().await;
        registry.take(&cursor, Instant::now())
    }

    async fn collect_list_page(
        &self,
        mut state: LocalListCursorState,
    ) -> Result<(Vec<ListedEntry>, Option<LocalListCursorState>), BackendError> {
        let mut entries = Vec::with_capacity(LOCAL_LIST_PAGE_SIZE);

        while entries.len() < LOCAL_LIST_PAGE_SIZE {
            if state.ready.is_empty() {
                self.fill_list_batch(&mut state, LOCAL_LIST_PAGE_SIZE - entries.len())
                    .await?;
                if state.ready.is_empty() {
                    return Ok((entries, None));
                }
            }
            if let Some(entry) = state.ready.pop_front() {
                entries.push(entry);
            }
        }

        // One entry is read ahead so a full page knows whether a next page
        // exists.
        if state.ready.is_empty() {
            self.fill_list_batch(&mut state, 1).await?;
        }
        if state.ready.is_empty() {
            Ok((entries, None))
        } else {
            state.last_used = Instant::now();
            Ok((entries, Some(state)))
        }
    }

    /// Reads up to `want` directory entries in one blocking task.
    ///
    /// Entry types come from the same directory read where the platform
    /// provides them, so a page costs one blocking round trip instead of two
    /// per entry.
    async fn fill_list_batch(
        &self,
        state: &mut LocalListCursorState,
        want: usize,
    ) -> Result<(), BackendError> {
        let Some(read_dir) = state.read_dir.take() else {
            return Ok(());
        };
        let (read_dir, raw, error) = next_batch(read_dir, want)
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        state.read_dir = Some(read_dir);
        if let Some(error) = error {
            return Err(BackendError::Internal(Box::new(error)));
        }
        for entry in raw {
            if let Some(entry) = self.list_entry_from_raw(entry, &state.parent_stable_id) {
                state.ready.push_back(entry);
            }
        }
        Ok(())
    }

    fn list_entry_from_raw(
        &self,
        entry: RawListEntry,
        parent_stable_id: &StableId,
    ) -> Option<ListedEntry> {
        let display_path = entry
            .path
            .strip_prefix(&self.root)
            .ok()?
            .to_string_lossy()
            .to_string();

        // Directory-entry keys are path-encoded so hardlinks and symlinks
        // with different names never collide. Listing stays name-only and
        // leaves native identity for `pin_move_source` to capture later.
        Some(local_name_entry(
            &self.backend_id,
            &entry.path,
            display_path,
            parent_stable_id,
            entry.name,
            entry.entry_type,
            entry.bulk_attrs,
        ))
    }
    /// The immutable move pin attached to `object`, provided it belongs to
    /// this adapter and to exactly this object. A misplaced pin is refused,
    /// never followed to a different file.
    fn move_source_pin<'a>(
        &self,
        object: &'a ObjectRef,
    ) -> Result<Option<&'a std::sync::Arc<LocalMoveSourcePin>>, BackendError> {
        let Some(pin) = local_move_pin(object) else {
            return Ok(None);
        };
        if pin.key != object.key || pin.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "local move source pin belongs to a different object",
            });
        }
        Ok(Some(pin))
    }

    /// Metadata of the pinned file itself, reported under the object's path.
    async fn pinned_metadata(
        &self,
        object: &ObjectRef,
        pin: &LocalMoveSourcePin,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let path = PathBuf::from(&object.display_path);
        let pin_file = pin
            .try_clone_file()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let metadata = tokio::task::spawn_blocking(move || {
            pin_file
                .metadata()
                .map_err(|e| BackendError::Internal(Box::new(e)))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(metadata_result(&path, &metadata, level))
    }
}

async fn next_batch(
    mut reader: DirectoryReader,
    want: usize,
) -> std::io::Result<(DirectoryReader, Vec<RawListEntry>, Option<std::io::Error>)> {
    Ok(tokio::task::spawn_blocking(move || {
        let mut raw = Vec::with_capacity(want);
        let error = read_directory_batch(&mut reader, want, &mut raw);
        (reader, raw, error)
    })
    .await?)
}

/// Native browsing uses absolute display paths, not adapter-relative ones.
/// Keep the cursor in the stream so dropping a pane load stops after at most
/// one in-flight batch and never leaves a cursor in the adapter registry.
pub async fn local_directory_entries(
    path: PathBuf,
    backend: BackendId,
    parent: StableId,
) -> std::io::Result<futures_util::stream::BoxStream<'static, std::io::Result<ListedEntry>>> {
    #[cfg(target_os = "linux")]
    if let Some(entries) =
        gvfs_listing::try_directory_entries(path.clone(), backend.clone(), parent.clone()).await
    {
        return Ok(entries);
    }

    read_directory_entries(path, backend, parent).await
}

async fn read_directory_entries(
    path: PathBuf,
    backend: BackendId,
    parent: StableId,
) -> std::io::Result<futures_util::stream::BoxStream<'static, std::io::Result<ListedEntry>>> {
    use futures_util::{stream, StreamExt, TryStreamExt};
    let reader = tokio::task::spawn_blocking(move || open_directory(path)).await??;
    let batches = stream::try_unfold(Some(reader), |reader| async move {
        let Some(reader) = reader else {
            return Ok::<_, std::io::Error>(None);
        };
        let (reader, raw, error) = next_batch(reader, LOCAL_LIST_PAGE_SIZE).await?;
        let more = raw.len() == LOCAL_LIST_PAGE_SIZE && error.is_none();
        let rows = raw.into_iter().map(Ok).chain(error.map(Err));
        Ok(Some((stream::iter(rows), more.then_some(reader))))
    });
    Ok(batches
        .try_flatten()
        .map_ok(move |entry| {
            local_name_entry(
                &backend,
                &entry.path,
                entry.path.to_string_lossy().into_owned(),
                &parent,
                entry.name,
                entry.entry_type,
                entry.bulk_attrs,
            )
        })
        .boxed())
}

fn local_name_entry(
    backend_id: &BackendId,
    path: &Path,
    display_path: String,
    parent_stable_id: &StableId,
    name: String,
    entry_type: RawEntryType,
    bulk_attrs: Option<BulkAttrs>,
) -> ListedEntry {
    let (is_dir, is_symlink, is_type_known, is_inaccessible) = match entry_type {
        RawEntryType::Known { is_dir, is_symlink } => (is_dir, is_symlink, true, false),
        RawEntryType::Unknown => (false, false, false, true),
    };
    let stable_id = StableId(iris_platform_integration::staging::encode_path(path));
    let name_only = EntryNameOnly {
        object_ref: ObjectRef {
            context: None,
            local_path_is_lossy: path.to_str().is_none(),
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id,
            },
            parent_stable_id: Some(parent_stable_id.clone()),
            display_path,
        },
        name,
        is_dir,
        is_symlink,
        is_type_known,
        is_inaccessible,
    };
    // Bulk facts describe the entry itself, while hydration's stat follows
    // symlinks. A symlink therefore never becomes level L1 from bulk
    // facts: it stays pending for the stat fallback, unchanged.
    match bulk_attrs {
        Some(BulkAttrs { size, mtime, ctime }) if is_type_known && !is_symlink => {
            ListedEntry::WithMeta(EntryWithMeta {
                name: name_only,
                size,
                mtime: Some(mtime),
                ctime,
            })
        }
        _ => ListedEntry::NameOnly(name_only),
    }
}

#[cfg(windows)]
fn open_directory(path: PathBuf) -> std::io::Result<DirectoryReader> {
    windows_listing::open(path)
}
#[cfg(all(not(windows), not(target_os = "macos")))]
fn open_directory(path: PathBuf) -> std::io::Result<DirectoryReader> {
    std::fs::read_dir(path)
}
#[cfg(target_os = "macos")]
fn open_directory(path: PathBuf) -> std::io::Result<DirectoryReader> {
    macos_listing::BulkDir::open(path)
}
#[cfg(windows)]
fn read_directory_batch(
    read_dir: &mut DirectoryReader,
    want: usize,
    raw: &mut Vec<RawListEntry>,
) -> Option<std::io::Error> {
    read_dir.read_batch(want, raw)
}
#[cfg(all(not(windows), not(target_os = "macos")))]
fn read_directory_batch(
    read_dir: &mut DirectoryReader,
    want: usize,
    raw: &mut Vec<RawListEntry>,
) -> Option<std::io::Error> {
    read_standard_batch(read_dir, want, raw)
}

#[cfg(not(target_os = "macos"))]
fn read_standard_batch(
    read_dir: &mut std::fs::ReadDir,
    want: usize,
    raw: &mut Vec<RawListEntry>,
) -> Option<std::io::Error> {
    for _ in 0..want {
        match read_dir.next() {
            Some(Ok(entry)) => {
                #[cfg(windows)]
                let bulk_attrs = entry.metadata().ok().and_then(|meta| {
                    Some(BulkAttrs {
                        size: meta.is_file().then_some(meta.len()),
                        mtime: meta.modified().ok()?,
                        ctime: meta.created().ok(),
                    })
                });
                #[cfg(not(windows))]
                let bulk_attrs = None;
                raw.push(RawListEntry {
                    path: entry.path(),
                    name: entry.file_name().to_string_lossy().into_owned(),
                    entry_type: entry.file_type().into(),
                    bulk_attrs,
                });
            }
            Some(Err(error)) => return Some(error),
            None => break,
        }
    }
    None
}
#[cfg(target_os = "macos")]
fn read_directory_batch(
    read_dir: &mut DirectoryReader,
    want: usize,
    raw: &mut Vec<RawListEntry>,
) -> Option<std::io::Error> {
    read_dir.read_batch(want, raw)
}

fn parse_local_list_cursor(cursor: &ListCursor) -> Result<u64, BackendError> {
    let id = cursor
        .0
        .strip_prefix(LOCAL_LIST_CURSOR_PREFIX)
        .ok_or_else(|| invalid_cursor_error(&cursor.0, "missing localfs cursor prefix"))?;
    id.parse::<u64>()
        .map_err(|_| invalid_cursor_error(&cursor.0, "cursor id is not numeric"))
}

fn invalid_cursor_error(cursor: &str, reason: &str) -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("invalid list cursor '{cursor}': {reason}"),
    )))
}

#[cfg(test)]
mod tests;
