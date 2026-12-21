#[cfg(test)]
use super::staged_write::install_with_conflict_using;
#[cfg(windows)]
use super::staged_write::open_verified_staged_writer;
use super::staged_write::{conflict_for, install_with_conflict, WriteDestination};
#[cfg(test)]
use crate::common::rename_no_replace;
use crate::common::{
    create_file_for_write, open_file_for_read, write_range_to_file, write_stream_to_open_file,
};
use crate::localfs::capabilities::localfs_capabilities;
use crate::localfs::move_pin::{
    self, local_move_pin, native_file_id, pinned_context, reject_pinned_path_operation,
    require_move_source_pin, LocalMoveSourcePin,
};
use crate::localfs::reflink::{platform_may_support_reflink, try_reflink_copy};
use crate::localfs::stable_id::get_stable_id;
use async_trait::async_trait;
use iris_core_domain::backend_adapter::{BackendAdapter, RangeWriteSession};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::list::{EntryNameOnly, ListCursor, ListPage, ListedEntry};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use iris_platform_integration::copy::{
    ensure_distinct_files, platform_copy_blocking, stream_file_copy_blocking,
};
use iris_platform_integration::path::ensure_within;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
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

/// Local file system adapter, also used for network mounts such as NFS.
pub struct LocalFsAdapter {
    root: PathBuf,
    backend_id: BackendId,
    can_clone: bool,
    /// NFS mount: no trash, range writes, reflink or unverified no-replace mutations.
    network_mount: bool,
    ticket_counter: AtomicU64,
    list_cursors: Mutex<LocalListCursorRegistry>,
    /// Trusted root identity selected at construction (native volume:file_index
    /// where available). `pin_move_source` requires this identity and validates
    /// the retained root handle against it so a root replacement between
    /// adapter setup and pin fails closed. `None` when the root was
    /// missing/unreadable at setup; pinning then fails closed.
    pinned_root_id: Option<StableId>,
}

struct LocalListCursorState {
    read_dir: fs::ReadDir,
    parent_stable_id: StableId,
    pending_entry: Option<ListedEntry>,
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
            can_clone: platform_may_support_reflink(),
            network_mount: false,
            ticket_counter: AtomicU64::new(1),
            list_cursors: Mutex::new(LocalListCursorRegistry::default()),
            pinned_root_id,
        }
    }

    /// NFS mutations with Fail/Skip/Rename fail closed; server-side exclusion is unverified.
    pub fn nfs_mount(root: PathBuf, backend_id: BackendId) -> Self {
        Self {
            root,
            backend_id,
            can_clone: false,
            network_mount: true,
            ticket_counter: AtomicU64::new(1),
            list_cursors: Mutex::new(LocalListCursorRegistry::default()),
            pinned_root_id: None,
        }
    }

    /// Blocking: retain the selected local NTFS destination ancestry through
    /// the relay. Use the borrowed relay target with Fail semantics;
    /// the reservation neither opens the leaf nor guarantees its absence.
    #[cfg(windows)]
    pub fn reserve_move_destination(
        &self,
        relative: &Path,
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
                operation: "atomic non-overwrite mutation on NFS share",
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
        let read_dir = fs::read_dir(&dir_path)
            .await
            .map_err(|e| Self::object_error(dir, "list directory", e))?;

        Ok(LocalListCursorState {
            read_dir,
            parent_stable_id: dir.key.stable_id.clone(),
            pending_entry: None,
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

        if let Some(entry) = state.pending_entry.take() {
            entries.push(entry);
        }

        while entries.len() < LOCAL_LIST_PAGE_SIZE {
            let Some(entry) = self.next_list_entry(&mut state).await? else {
                return Ok((entries, None));
            };
            entries.push(entry);
        }

        state.pending_entry = self.next_list_entry(&mut state).await?;
        if state.pending_entry.is_some() {
            state.last_used = Instant::now();
            Ok((entries, Some(state)))
        } else {
            Ok((entries, None))
        }
    }

    async fn next_list_entry(
        &self,
        state: &mut LocalListCursorState,
    ) -> Result<Option<ListedEntry>, BackendError> {
        loop {
            let Some(entry) = state
                .read_dir
                .next_entry()
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
            else {
                return Ok(None);
            };

            if let Some(entry) = self
                .list_entry_from_dir_entry(entry, &state.parent_stable_id)
                .await
            {
                return Ok(Some(entry));
            }
        }
    }

    async fn list_entry_from_dir_entry(
        &self,
        entry: fs::DirEntry,
        parent_stable_id: &StableId,
    ) -> Option<ListedEntry> {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let display_path = path
            .strip_prefix(&self.root)
            .ok()?
            .to_string_lossy()
            .to_string();

        // Directory-entry keys are path-encoded so hardlinks and symlinks
        // with different names never collide. Listing stays name-only and
        // leaves native identity for `pin_move_source` to capture later.
        Some(local_name_entry(
            &self.backend_id,
            &path,
            display_path,
            parent_stable_id,
            name,
            entry.file_type().await,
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

#[async_trait]
impl BackendAdapter for LocalFsAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        if !self.root.exists() {
            return Err(BackendError::NotFound {
                object: Box::new(ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: self.backend_id.clone(),
                        stable_id: StableId("root".to_string()),
                    },
                    parent_stable_id: None,
                    display_path: self.root.to_string_lossy().to_string(),
                }),
            });
        }

        let root = self.root.to_string_lossy();
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: if self.network_mount {
                format!("NFS: {root}")
            } else {
                root.into_owned()
            },
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let state = match cursor {
            Some(cursor) => self.take_list_cursor_state(cursor).await?,
            None => self.initial_list_cursor_state(dir).await?,
        };
        let (entries, next_state) = self.collect_list_page(state).await?;
        let next_cursor = if let Some(next_state) = next_state {
            let mut registry = self.list_cursors.lock().await;
            Some(registry.insert(next_state, Instant::now()))
        } else {
            None
        };

        Ok(ListPage {
            entries,
            next_cursor,
        })
        .inspect(|page| {
            debug!(
                backend_id = %self.backend_id,
                path_hash = %iris_core_domain::observability::path_hash(&dir.display_path),
                entries = page.entries.len(),
                has_next = page.next_cursor.is_some(),
                "backend.localfs.list"
            );
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        /// Large reads batch sequential I/O from slow devices such as SD cards
        /// and keep reading ahead while the writer waits on the network.
        const READ_BUFFER_SIZE: usize = 1024 * 1024; // 1 MB

        if let Some(pin) = self.move_source_pin(object)? {
            debug!(
                backend_id = %self.backend_id,
                path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
                range_offset = range.as_ref().map(|range| range.offset),
                range_length = range.as_ref().and_then(|range| range.length),
                "backend.localfs.read_pinned"
            );
            // Each stream keeps an independent logical offset. Windows
            // `seek_read` updates the shared cursor, so all readers from this
            // pin use one lock to serialize its seek/read operations.
            let std_file = pin
                .try_clone_file()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            // Do not block the executor on handle metadata: query the size on
            // the blocking pool and keep the original handle for the reader.
            let size_probe = std_file
                .try_clone()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            let total_size = tokio::task::spawn_blocking(move || {
                size_probe
                    .metadata()
                    .map_err(|e| BackendError::Internal(Box::new(e)))
                    .map(|metadata| metadata.len())
            })
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
            let (offset, content_length) = match &range {
                Some(r) => (
                    r.offset,
                    r.length.unwrap_or(total_size.saturating_sub(r.offset)),
                ),
                None => (0, total_size),
            };
            let reader = move_pin::PinnedPositionalReader::new(
                std_file,
                offset,
                content_length,
                pin.read_cursor_lock(),
            );
            return Ok(ReadHandle {
                stream: Box::pin(reader),
                content_length: Some(content_length),
                content_range: range.clone(),
            });
        }
        let path = self.resolve(object)?;
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
            range_offset = range.as_ref().map(|range| range.offset),
            range_length = range.as_ref().and_then(|range| range.length),
            "backend.localfs.read"
        );
        let mut file = open_file_for_read(&path, range.is_none())
            .map_err(|e| Self::object_error(object, "open for read", e))?;

        let metadata = file
            .metadata()
            .await
            .map_err(|e| Self::object_error(object, "read metadata", e))?;
        let total_size = metadata.len();

        match &range {
            Some(r) => {
                file.seek(std::io::SeekFrom::Start(r.offset))
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;

                let content_length = r.length.unwrap_or(total_size.saturating_sub(r.offset));

                let limited = file.take(content_length);
                let buffered = tokio::io::BufReader::with_capacity(READ_BUFFER_SIZE, limited);

                Ok(ReadHandle {
                    stream: Box::pin(buffered),
                    content_length: Some(content_length),
                    content_range: Some(r.clone()),
                })
            }
            None => {
                let buffered = tokio::io::BufReader::with_capacity(READ_BUFFER_SIZE, file);
                Ok(ReadHandle {
                    stream: Box::pin(buffered),
                    content_length: Some(total_size),
                    content_range: None,
                })
            }
        }
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let len = data.len() as u64;
        self.write_from_reader(
            dst,
            Box::pin(std::io::Cursor::new(data)),
            Some(len),
            on_conflict,
        )
        .await
        .map(|outcome| outcome.ticket)
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        reject_pinned_path_operation(dst)?;
        let dst_path = self.resolve(dst)?;
        self.check_conflict_support(&on_conflict)?;
        Self::early_conflict(&dst_path, &dst.display_path, &on_conflict)?;
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            content_length = content_length,
            "backend.localfs.write_stream"
        );
        let open_dst = dst_path.clone();
        let open_mode = on_conflict.clone();
        let open_display = dst.display_path.clone();
        let stage_regular_overwrite = !self.network_mount;
        // Keep path creation and its owner on the same worker: a cancelled future must not
        // clean staging before a detached filesystem call has finished creating it.
        let (target, file) = tokio::task::spawn_blocking(move || {
            Self::early_conflict(&open_dst, &open_display, &open_mode)?;
            let target =
                WriteDestination::new_streamed(&open_dst, &open_mode, stage_regular_overwrite)?;
            if let Some(parent) = target.path().parent() {
                std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            #[cfg(windows)]
            let file = {
                if target.staging_dir.is_some() {
                    let expected = target.stage_identity.as_ref().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged write lacks bound stage identity",
                        )))
                    })?;
                    let staged = open_verified_staged_writer(target.path(), expected)?;
                    if let Some(len) = content_length {
                        if len > 0 {
                            staged
                                .set_len(len)
                                .map_err(|e| BackendError::Internal(Box::new(e)))?;
                        }
                    }
                    staged
                } else {
                    create_file_for_write(target.path(), content_length)
                        .map_err(|e| BackendError::Internal(Box::new(e)))?
                }
            };
            #[cfg(not(windows))]
            let file = create_file_for_write(target.path(), content_length)
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            Ok::<_, BackendError>((target, file))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        write_stream_to_open_file(file, reader, content_length).await?;
        tokio::task::spawn_blocking(move || target.install(&dst_path, &on_conflict))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(self.next_ticket(OperationKind::Copy).into())
    }

    fn range_staging_path(
        &self,
        dst: &ObjectRef,
        session_id: &str,
    ) -> Result<String, BackendError> {
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "invalid staging session id",
            ))));
        }
        let path = self.resolve(dst)?;
        let parent = path.parent().ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::other("destination has no parent")))
        })?;
        Ok(iris_platform_integration::staging::encode_path(
            &parent.join(format!(".iris-range-{session_id}")),
        ))
    }

    async fn open_range_write(
        &self,
        dst: &ObjectRef,
        final_size: u64,
        session_id: &str,
        binding: &str,
        file_identity: Option<&str>,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        reject_pinned_path_operation(dst)?;
        self.check_conflict_support(&ConflictResolution::Fail)?;
        let dst_path = self.resolve(dst)?;
        let dir = iris_platform_integration::staging::decode_path(
            &self.range_staging_path(dst, session_id)?,
        )
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let binding = binding.to_owned();
        let file_identity = file_identity.map(str::to_owned);
        let stage_path = dst_path.clone();
        // Reopening a stage touches the file system; keep it off the async workers
        // like every other staging operation in this adapter.
        let stage = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(dir.parent().expect("staging parent"))
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            use iris_platform_integration::staging::{InstalledStage, OwnedStage};
            match OwnedStage::reopen(&dir, &binding, final_size) {
                Ok(stage) => {
                    if let Some(recorded) = file_identity.as_deref() {
                        if stage
                            .file_identity()
                            .map_err(|e| BackendError::Internal(Box::new(e)))?
                            != recorded
                        {
                            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                                "range file identity mismatch",
                            ))));
                        }
                    }
                    Ok(PersistentRangeFile::Staged(stage))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(file_identity) = file_identity.as_deref() else {
                        return Err(BackendError::Internal(Box::new(error)));
                    };
                    InstalledStage::reopen(&dir, &binding, final_size, &stage_path, file_identity)
                        .map(PersistentRangeFile::Installed)
                        .map_err(|e| BackendError::Internal(Box::new(e)))
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(Box::new(PersistentLocalRangeWrite {
            stage: std::sync::Arc::new(stage),
            dst_path,
            final_size,
        }))
    }

    async fn begin_range_write(
        &self,
        dst: &ObjectRef,
        final_size: u64,
        on_conflict: ConflictResolution,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        reject_pinned_path_operation(dst)?;
        let dst_path = self.resolve(dst)?;
        self.check_conflict_support(&on_conflict)?;
        // Range sessions always stage, including overwrite, so their ownership contract holds.
        let staging = tokio::task::spawn_blocking(move || {
            let target = WriteDestination::new(&dst_path, &ConflictResolution::Fail)?;
            // On Windows `new_staged` exclusively precreates the empty payload
            // file so the private DACL exists before any payload bytes; reopen
            // the bound handle without creation and verify its identity before
            // any payload. Elsewhere the payload file is created here
            // with `create_new`, matching the long-standing Unix fast path.
            #[cfg(windows)]
            let file = {
                let expected = target.stage_identity.as_ref().ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged range lacks bound stage identity",
                    )))
                })?;
                open_verified_staged_writer(target.path(), expected)?
            };
            #[cfg(not(windows))]
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target.path())
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            file.set_len(final_size)
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            Ok::<_, BackendError>(LocalRangeWrite {
                target,
                dst_path,
                final_size,
                on_conflict,
            })
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(Box::new(staging))
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        reject_pinned_path_operation(parent)?;
        // A name is one directory entry, never a path: joining "../x" or "a/b"
        // would create outside the parent the caller resolved.
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "directory name must be a single path component",
            ))));
        }
        let parent_path = self.resolve(parent)?;
        let new_dir = parent_path.join(name);
        debug!(
            backend_id = %self.backend_id,
            parent_path_hash = %iris_core_domain::observability::path_hash(&parent.display_path),
            name_hash = %iris_core_domain::observability::path_hash(name),
            "backend.localfs.mkdir"
        );
        fs::create_dir(&new_dir)
            .await
            .map_err(|e| Self::object_error(parent, "create directory", e))?;

        self.make_object_ref(&new_dir, Some(parent.key.stable_id.clone()))
    }

    async fn set_mtime(
        &self,
        object: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        reject_pinned_path_operation(object)?;
        let path = self.resolve(object)?;
        tokio::task::spawn_blocking(move || {
            iris_platform_integration::file_times::preserve_modified_time(&path, mtime)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
        .map(|_| ())
        .map_err(|e| Self::object_error(object, "set modification time", e))
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let src_path = self.resolve(src)?;
        let dst_path = self.resolve(dst)?;
        debug!(
            backend_id = %self.backend_id,
            src_path_hash = %iris_core_domain::observability::path_hash(&src.display_path),
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "backend.localfs.copy"
        );

        self.check_conflict_support(&options.on_conflict)?;
        Self::early_conflict(&dst_path, &dst.display_path, &options.on_conflict)?;
        let can_clone = self.can_clone;
        let copy_display = dst.display_path.clone();
        // The worker owns staging until copying and installation finish, even if the caller
        // cancels its future. No detached copy can outlive cleanup and recreate its paths.
        tokio::task::spawn_blocking(move || {
            Self::early_conflict(&dst_path, &copy_display, &options.on_conflict)?;
            let target = WriteDestination::new(&dst_path, &options.on_conflict)?;
            #[cfg(windows)]
            if target.staging_dir.is_some() {
                let expected = target.stage_identity.as_ref().ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged copy lacks bound stage identity",
                    )))
                })?;
                ensure_distinct_files(&src_path, target.path())
                    .map_err(|error| BackendError::Internal(Box::new(error)))?;
                let mut staged = open_verified_staged_writer(target.path(), expected)?;
                let mut source = std::fs::File::open(&src_path)
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                std::io::copy(&mut source, &mut staged)
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                staged
                    .sync_all()
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                return target.install(&dst_path, &options.on_conflict);
            }
            ensure_distinct_files(&src_path, target.path())
                .map_err(|error| BackendError::Internal(Box::new(error)))?;
            let cloned = can_clone
                && try_reflink_copy(&src_path, target.path())
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
            if !cloned {
                match platform_copy_blocking(&src_path, target.path()) {
                    Ok(_) => {}
                    Err(error) if error.should_fallback_to_streaming() => {
                        stream_file_copy_blocking(&src_path, target.path())
                            .map_err(|error| BackendError::Internal(Box::new(error)))?;
                    }
                    Err(error) => return Err(BackendError::Internal(Box::new(error))),
                }
            }
            target.install(&dst_path, &options.on_conflict)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let src_path = self.resolve(src)?;
        let dst_path = self.resolve(dst)?;
        debug!(
            backend_id = %self.backend_id,
            src_path_hash = %iris_core_domain::observability::path_hash(&src.display_path),
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "backend.localfs.move"
        );

        self.check_conflict_support(&options.on_conflict)?;
        Self::early_conflict(&dst_path, &dst.display_path, &options.on_conflict)?;
        let move_display = dst.display_path.clone();
        tokio::task::spawn_blocking(move || {
            // Re-check on the worker so a creator between the async check and this
            // task still meets the atomic install below as the authority.
            Self::early_conflict(&dst_path, &move_display, &options.on_conflict)?;
            install_with_conflict(&src_path, &dst_path, &options.on_conflict)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;

        Ok(self.next_ticket(OperationKind::Move))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(object)?;
        let path = self.resolve(object)?;
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
            mode = ?mode,
            "backend.localfs.delete"
        );

        match mode {
            DeleteMode::Trash if self.network_mount => {
                return Err(BackendError::Unsupported {
                    operation: "trash on NFS share",
                });
            }
            DeleteMode::Trash => {
                let trash_path = path.clone();
                tokio::task::spawn_blocking(move || {
                    iris_platform_integration::trash::trash_file(&trash_path)
                })
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            DeleteMode::Permanent => {
                // `symlink_metadata`: a link (even a dangling one) is removed itself, never the
                // directory it points to.
                let metadata = fs::symlink_metadata(&path)
                    .await
                    .map_err(|e| Self::object_error(object, "read metadata", e))?;
                let result = if metadata.is_dir() {
                    fs::remove_dir_all(&path).await
                } else {
                    match fs::remove_file(&path).await {
                        // Windows removes directory links and junctions with `remove_dir`.
                        Err(error) if cfg!(windows) && metadata.file_type().is_symlink() => {
                            fs::remove_dir(&path).await.map_err(|_| error)
                        }
                        result => result,
                    }
                };
                result.map_err(|e| Self::object_error(object, "delete", e))?;
            }
        }

        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return self.pinned_metadata(object, pin, level).await;
        }
        let path = self.resolve(object)?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| Self::object_error(object, "read metadata", e))?;
        // Beyond L1 only the content type is guessed; EXIF and the like come from thumb-preview.
        Ok(metadata_result(&path, &metadata, level))
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(pin.stable_id.clone());
        }
        let path = self.resolve(object)?;
        get_stable_id(&path)
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "local move source belongs to a different backend",
            });
        }
        if self.network_mount {
            return Err(BackendError::Unsupported {
                operation: "pin immutable move source on NFS share",
            });
        }
        source.ensure_operable()?;
        // Bind the opaque native file id to the exact directory entry selected
        // by this ref. A hardlink shares a native id with another name, but a
        // path-key mismatch must never let the pin/delete target that other
        // link instead. Rebuild component-wise so a forward-slash display
        // path encodes to the same native key produced by listings.
        let entry_path = move_pin::join_validated_relative(
            &self.root,
            std::path::Path::new(&source.display_path),
        )
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let expected_entry_key =
            StableId(iris_platform_integration::staging::encode_path(&entry_path));
        if source.key.stable_id != expected_entry_key {
            return Err(BackendError::Unsupported {
                operation: "local move source entry key does not match its path",
            });
        }
        if let Some(pin) = local_move_pin(source) {
            // Idempotent re-pin: validate the live handle is still usable.
            require_move_source_pin(source, &self.backend_id)?;
            pin.try_clone_file()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            return Ok(source.clone());
        }
        let root = self.root.clone();
        let relative = std::path::PathBuf::from(&source.display_path);
        // The path key is the directory entry, never the file identity: use
        // the native identity from the listing context as the optional
        // expected identity when present, and capture the actual identity
        // from the final no-follow handle at pin time when it is absent.
        // A foreign nonempty context is never trusted as an identity.
        let expected: Option<StableId> = match native_file_id(source).cloned() {
            Some(id) => Some(id),
            None if source.context.is_none() => None,
            None => {
                return Err(BackendError::Unsupported {
                    operation: "pin immutable move source with foreign context",
                });
            }
        };
        let Some(expected_root) = self.pinned_root_id.clone() else {
            return Err(BackendError::Unsupported {
                operation: "pin immutable move source without trusted root identity",
            });
        };
        // Hold path creation and its owner on the same worker: a cancelled pin
        // future must not leak handles. `spawn_blocking` still runs to
        // completion after cancellation, and every acquired handle is closed by
        // Drop when the result is dropped.
        let expected_for_pin = expected.clone();
        let (ancestors, chain, file_handle, actual) = tokio::task::spawn_blocking(move || {
            move_pin::windows::pin_ntfs_regular_file_capture(
                &root,
                &relative,
                expected_for_pin.as_ref(),
                Some(&expected_root),
            )
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        // Regular-file enforcement already happened on the handle inside
        // `pin_ntfs_regular_file_capture` (reparse and directory bits,
        // component-wise final-path containment, optional expected-identity
        // comparison); no path-based re-check is done here. The pin owns
        // the handle-derived actual identity.
        let pin = move_pin::windows::create_pin(
            source.key.clone(),
            actual,
            ancestors,
            chain,
            file_handle,
        );
        Ok(pinned_context(source, pin))
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        require_move_source_pin(source, &self.backend_id)?;
        // Clone the Arc so the blocking worker owns the pin: cancellation of
        // this future cannot leave a detached task with a dangling borrow, and
        // Drop still closes the handle on every path.
        let owned = local_move_pin(source)
            .cloned()
            .ok_or(BackendError::Unsupported {
                operation: "local move source pin required",
            })?;
        tokio::task::spawn_blocking(move || move_pin::windows::mark_pinned_for_deletion(&owned))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(())
    }

    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let pin = require_move_source_pin(source, &self.backend_id)?;
        // Idempotent: closing an already-released pin is a no-op. The file,
        // the retained chain and the retained ancestors close immediately so
        // a blocked root/component/ancestor rename proceeds while the pinned
        // ref stays alive.
        pin.release_all();
        Ok(())
    }

    fn capabilities(&self) -> CapabilitySet {
        let capabilities = localfs_capabilities(self.can_clone);
        if self.network_mount {
            CapabilitySet {
                can_range_write: false,
                can_trash: false,
                ..capabilities
            }
        } else {
            capabilities
        }
    }
}

fn local_name_entry(
    backend_id: &BackendId,
    path: &Path,
    display_path: String,
    parent_stable_id: &StableId,
    name: String,
    file_type: std::io::Result<std::fs::FileType>,
) -> ListedEntry {
    let (is_dir, is_symlink, is_type_known, is_inaccessible) = match file_type {
        Ok(file_type) => (file_type.is_dir(), file_type.is_symlink(), true, false),
        Err(_) => (false, false, false, true),
    };
    let stable_id = StableId(iris_platform_integration::staging::encode_path(path));

    ListedEntry::NameOnly(EntryNameOnly {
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
    })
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

enum PersistentRangeFile {
    Staged(iris_platform_integration::staging::OwnedStage),
    Installed(iris_platform_integration::staging::InstalledStage),
}

impl PersistentRangeFile {
    fn open_data(&self) -> std::io::Result<std::fs::File> {
        match self {
            Self::Staged(stage) => stage.open_data(),
            Self::Installed(stage) => stage.open_data(),
        }
    }
}

struct PersistentLocalRangeWrite {
    stage: std::sync::Arc<PersistentRangeFile>,
    dst_path: PathBuf,
    final_size: u64,
}

#[async_trait]
impl RangeWriteSession for PersistentLocalRangeWrite {
    fn file_identity(&self) -> Result<Option<String>, BackendError> {
        match &*self.stage {
            PersistentRangeFile::Staged(stage) => stage.file_identity(),
            PersistentRangeFile::Installed(stage) => Ok(stage.file_identity().to_owned()),
        }
        .map(Some)
        .map_err(|e| BackendError::Internal(Box::new(e)))
    }

    fn is_installed(&self) -> bool {
        matches!(&*self.stage, PersistentRangeFile::Installed(_))
    }

    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        if self.is_installed() {
            return Err(BackendError::Unsupported {
                operation: "write installed range session",
            });
        }
        let stage = std::sync::Arc::clone(&self.stage);
        let final_size = self.final_size;
        // The task retains the lock even if the caller's future is dropped while
        // Tokio has filesystem work in flight. No new owner can race that work.
        tokio::spawn(async move {
            let open_stage = std::sync::Arc::clone(&stage);
            let file = tokio::task::spawn_blocking(move || open_stage.open_data())
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            write_range_to_file(file, reader, range, final_size).await?;
            tokio::task::spawn_blocking(move || stage.open_data().and_then(|file| file.sync_data()))
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
    }

    async fn read_range(&self, range: ByteRange) -> Result<Vec<u8>, BackendError> {
        let stage = std::sync::Arc::clone(&self.stage);
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let mut file = stage.open_data()?;
            file.seek(std::io::SeekFrom::Start(range.offset))?;
            let mut bytes = Vec::new();
            match range.length {
                Some(length) => {
                    let length = usize::try_from(length).map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "range length exceeds the address space",
                        )
                    })?;
                    bytes.resize(length, 0);
                    file.read_exact(&mut bytes)?;
                }
                // The range contract reads to the end when no length is given.
                None => {
                    file.read_to_end(&mut bytes)?;
                }
            }
            Ok::<_, std::io::Error>(bytes)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
        .map_err(|e| BackendError::Internal(Box::new(e)))
    }

    async fn complete(self: Box<Self>) -> Result<(), BackendError> {
        let stage = std::sync::Arc::try_unwrap(self.stage).map_err(|_| {
            BackendError::Internal(Box::new(std::io::Error::other(
                "staging IO is still active",
            )))
        })?;
        match stage {
            PersistentRangeFile::Staged(stage) => {
                stage
                    .validate()
                    .and_then(|()| stage.data.sync_all())
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                install_with_conflict(&stage.path(), &self.dst_path, &ConflictResolution::Fail)?;
                // Jobstore owns filesystem cleanup. Its durable identity survives
                // every cleanup boundary until both session and chunks are removed.
                Ok(())
            }
            PersistentRangeFile::Installed(stage) => stage
                .open_data()
                .map(|_| ())
                .map_err(|e| BackendError::Internal(Box::new(e))),
        }
    }
}

struct LocalRangeWrite {
    target: WriteDestination,
    dst_path: PathBuf,
    final_size: u64,
    on_conflict: ConflictResolution,
}

#[async_trait]
impl RangeWriteSession for LocalRangeWrite {
    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        // Open without creation while the owner is alive. Cancellation cannot leave a
        // detached path-creating operation that resurrects staging after its cleanup.
        // On Windows the bound staged handle is verified before any payload.
        #[cfg(windows)]
        let file = {
            let expected = self.target.stage_identity.as_ref().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staged range lacks bound stage identity",
                )))
            })?;
            open_verified_staged_writer(self.target.path(), expected)?
        };
        #[cfg(not(windows))]
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(self.target.path())
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        write_range_to_file(file, reader, range, self.final_size).await
    }

    async fn complete(self: Box<Self>) -> Result<(), BackendError> {
        tokio::task::spawn_blocking(move || self.target.install(&self.dst_path, &self.on_conflict))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?
    }
}

#[cfg(test)]
mod tests;
