use crate::common::{
    create_file_for_write, open_file_for_read, rename_no_replace, write_range_to_file,
    write_stream_to_open_file,
};
use crate::localfs::capabilities::localfs_capabilities;
use crate::localfs::move_pin::{
    self, local_move_pin, native_file_id, pinned_context, reject_pinned_path_operation,
    require_move_source_pin,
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
use iris_platform_integration::path::{ensure_within, numbered_sibling_path};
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
            .map_err(|e| BackendError::Internal(Box::new(e)))?;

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

        let display_path = match path.strip_prefix(&self.root) {
            Ok(rel) => rel.to_string_lossy().to_string(),
            Err(_) => return None,
        };

        // Resolve the file type first so inaccessible entries can be reported
        // without a native identity.
        let file_type = match entry.file_type().await {
            Ok(file_type) => file_type,
            Err(_) => {
                let stable_id = StableId(iris_platform_integration::staging::encode_path(&path));
                return Some(ListedEntry::NameOnly(EntryNameOnly {
                    object_ref: ObjectRef {
                        context: None,
                        local_path_is_lossy: path.to_str().is_none(),
                        key: ObjectKey {
                            backend_id: self.backend_id.clone(),
                            stable_id,
                        },
                        parent_stable_id: Some(parent_stable_id.clone()),
                        display_path,
                    },
                    name,
                    is_dir: false,
                    is_type_known: true,
                    is_symlink: false,
                    is_inaccessible: true,
                }));
            }
        };

        // Directory-entry key: path-encoded so hardlinks and symlinks with
        // different names never collide. This name-only fast path never
        // acquires optional native identity; regular files stay typed and
        // accessible with no context, and `pin_move_source` captures the
        // native identity from the pinned handle at pin time.
        let stable_id = StableId(iris_platform_integration::staging::encode_path(&path));
        let is_symlink = file_type.is_symlink();
        Some(ListedEntry::NameOnly(EntryNameOnly {
            object_ref: ObjectRef {
                context: None,
                local_path_is_lossy: path.to_str().is_none(),
                key: ObjectKey {
                    backend_id: self.backend_id.clone(),
                    stable_id,
                },
                parent_stable_id: Some(parent_stable_id.clone()),
                display_path,
            },
            name,
            is_dir: file_type.is_dir(),
            is_type_known: true,
            is_symlink,
            is_inaccessible: false,
        }))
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
        if let Some(pin) = local_move_pin(object) {
            if pin.key != object.key || pin.key.backend_id != self.backend_id {
                return Err(BackendError::Unsupported {
                    operation: "local move source pin belongs to a different object",
                });
            }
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
            return Ok(metadata_result(&path, &metadata, MetadataLevel::L1));
        }
        let path = self.resolve(object)?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        Ok(metadata_result(&path, &metadata, MetadataLevel::L1))
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        /// Large reads batch sequential I/O from slow devices such as SD cards
        /// and keep reading ahead while the writer waits on the network.
        const READ_BUFFER_SIZE: usize = 1024 * 1024; // 1 MB

        if let Some(pin) = local_move_pin(object) {
            if pin.key != object.key || pin.key.backend_id != self.backend_id {
                return Err(BackendError::Unsupported {
                    operation: "local move source pin belongs to a different object",
                });
            }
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
        let mut file = open_file_for_read(&path, range.is_none())?;

        let metadata = file
            .metadata()
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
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
        std::fs::create_dir_all(dir.parent().expect("staging parent"))
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        use iris_platform_integration::staging::{InstalledStage, OwnedStage};
        let stage = match OwnedStage::reopen(&dir, binding, final_size) {
            Ok(stage) => {
                if let Some(recorded) = file_identity {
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
                PersistentRangeFile::Staged(stage)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(file_identity) = file_identity else {
                    return Err(BackendError::Internal(Box::new(error)));
                };
                PersistentRangeFile::Installed(
                    InstalledStage::reopen(&dir, binding, final_size, &dst_path, file_identity)
                        .map_err(|e| BackendError::Internal(Box::new(e)))?,
                )
            }
            Err(error) => return Err(BackendError::Internal(Box::new(error))),
        };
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
            .map_err(|e| BackendError::Internal(Box::new(e)))?;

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
        .map_err(|e| BackendError::Internal(Box::new(e)))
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
                target.install(&dst_path, &options.on_conflict)
            } else {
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
            }
            #[cfg(not(windows))]
            {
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
            }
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
                iris_platform_integration::trash::trash_file(&path)
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            DeleteMode::Permanent => {
                // `symlink_metadata`: a link (even a dangling one) is removed itself, never the
                // directory it points to.
                let metadata = fs::symlink_metadata(&path)
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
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
                result.map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
        }

        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if let Some(pin) = local_move_pin(object) {
            if pin.key != object.key || pin.key.backend_id != self.backend_id {
                return Err(BackendError::Unsupported {
                    operation: "local move source pin belongs to a different object",
                });
            }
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
            return Ok(metadata_result(&path, &metadata, level));
        }
        let path = self.resolve(object)?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        // Beyond L1 only the content type is guessed; EXIF and the like come from thumb-preview.
        Ok(metadata_result(&path, &metadata, level))
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if let Some(pin) = local_move_pin(object) {
            if pin.key != object.key || pin.key.backend_id != self.backend_id {
                return Err(BackendError::Unsupported {
                    operation: "local move source pin belongs to a different object",
                });
            }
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
            let file = stage
                .open_data()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            write_range_to_file(file, reader, range, final_size).await?;
            stage
                .open_data()
                .and_then(|file| file.sync_data())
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
            let mut bytes = vec![0; range.length.unwrap_or(0) as usize];
            file.read_exact(&mut bytes)?;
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

/// Staged writes own an exclusively created sibling directory and commit only after the stream completes.
/// Streamed regular-file overwrites stage; copy and existing-symlink overwrite paths remain direct.
/// Drop removes owned staging on errors and cancelled futures.
///
/// Existing regular files are updated in place so their mode, ACLs, xattrs and
/// other file-object metadata survive. On Windows, absent destinations are
/// finalized after the stream through a handle-relative sentinel (`NtCreateFile`
/// with `RootDirectory` bound to the verified destination-parent handle) and a
/// handle-bound no-replace rename anchored to the same handle, then the
/// direct-parent reference DACL is applied to the same installed handle with
/// DELETE sharing denied;
/// elsewhere absent destinations keep the no-replace rename fast path with no
/// second copy. The precreated staged identity and parent identity are bound
/// at creation, the writer handle is verified before any payload, and the
/// final handle is verified again before broadening its DACL. A concurrent
/// regular-file creator is updated in place, while links and non-regular
/// entries fail closed. On Unix the staging directory has mode 0o700; on
/// Windows it is created atomically with a protected owner-only DACL
/// (`CreateDirectoryW` plus explicit `SECURITY_ATTRIBUTES` carrying an
/// owner-rights ACE with object/container inheritance), so children inherit a
/// private DACL before any payload path exists and the staged file stays
/// owner-only for the whole stream. macOS ACL privacy is separate unverified
/// work and is not claimed here.
struct WriteDestination {
    path: PathBuf,
    staging_dir: Option<PathBuf>,
    overwrite_identity: Option<StableId>,
    #[cfg(windows)]
    stage_identity: Option<StableId>,
    #[cfg(windows)]
    parent_identity: Option<StableId>,
}

impl WriteDestination {
    fn new(dst: &Path, resolution: &ConflictResolution) -> Result<Self, BackendError> {
        if matches!(resolution, ConflictResolution::Overwrite) {
            return Ok(Self {
                path: dst.to_path_buf(),
                staging_dir: None,
                overwrite_identity: None,
                #[cfg(windows)]
                stage_identity: None,
                #[cfg(windows)]
                parent_identity: None,
            });
        }
        Self::new_staged(dst)
    }

    fn new_streamed(
        dst: &Path,
        resolution: &ConflictResolution,
        stage_regular_overwrite: bool,
    ) -> Result<Self, BackendError> {
        // Unsupported targets keep the previous direct-overwrite behavior:
        // no identity capture and no staging, so existing writes keep working.
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let _ = stage_regular_overwrite;
            return Self::new(dst, resolution);
        }
        if !stage_regular_overwrite || !matches!(resolution, ConflictResolution::Overwrite) {
            return Self::new(dst, resolution);
        }
        match std::fs::symlink_metadata(dst) {
            Ok(metadata) if metadata.file_type().is_file() => {
                let identity = capture_regular_identity(dst)?;
                Self::new_staged_inner(dst, Some(identity))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::new_staged_inner(dst, None)
            }
            Ok(_) => Self::new(dst, resolution),
            Err(error) => Err(BackendError::Internal(Box::new(error))),
        }
    }

    fn new_staged(dst: &Path) -> Result<Self, BackendError> {
        Self::new_staged_inner(dst, None)
    }

    fn new_staged_inner(
        dst: &Path,
        overwrite_identity: Option<StableId>,
    ) -> Result<Self, BackendError> {
        let parent = dst.parent().ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::other("destination has no parent")))
        })?;
        // Ensure the destination parent exists before capturing its identity
        // so valid writes to a missing parent do not fail closed here; the
        // reservation below re-ensures it idempotently before creating staging.
        std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
        #[cfg(windows)]
        let expected_parent = crate::localfs::stable_id::get_stable_id(parent)
            .map_err(|e| {
                std::io::Error::other(format!("staging parent identity unavailable: {e:?}"))
            })
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let reserve = || -> Result<Self, BackendError> {
            std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
            static NEXT_WRITE_ID: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT_WRITE_ID.fetch_add(1, Ordering::Relaxed);
                let dir = parent.join(format!(".iris-write-{}-{id}", std::process::id()));
                #[cfg(unix)]
                let dir_created = {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&dir)
                };
                #[cfg(windows)]
                let dir_created = crate::common::create_private_staging_dir(&dir);
                #[cfg(not(any(unix, windows)))]
                let dir_created = std::fs::create_dir(&dir);
                match dir_created {
                    Ok(()) => {
                        // Windows precreates the empty payload so the private
                        // DACL exists before any payload bytes are staged;
                        // exclusive creation fails closed on a planted entry and
                        // the caller retries with a fresh id. Unix keeps the
                        // long-standing fast path: only the 0o700 directory is
                        // created here and the payload file is created by the
                        // writer (`create_new` for ranges, truncate-create for
                        // streams), so no extra file is precreated there.
                        #[cfg(windows)]
                        {
                            let staged_path = dir.join("data");
                            match std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&staged_path)
                            {
                                Ok(file) => {
                                    use std::os::windows::io::AsHandle as _StageHandleExt;
                                    let staged_id =
                                        match crate::localfs::stable_id::get_stable_id_from_handle(
                                            file.as_handle(),
                                        ) {
                                            Ok(staged_id) => staged_id,
                                            Err(error) => {
                                                drop(file);
                                                let _ = std::fs::remove_file(&staged_path);
                                                let _ = std::fs::remove_dir(&dir);
                                                return Err(error);
                                            }
                                        };
                                    drop(file);
                                    return Ok(Self {
                                        path: staged_path,
                                        staging_dir: Some(dir),
                                        overwrite_identity: overwrite_identity.clone(),
                                        stage_identity: Some(staged_id),
                                        parent_identity: Some(expected_parent.clone()),
                                    });
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                                    let _ = std::fs::remove_dir(&dir);
                                    continue;
                                }
                                Err(error) => {
                                    let _ = std::fs::remove_file(dir.join("data"));
                                    let _ = std::fs::remove_dir(&dir);
                                    return Err(BackendError::Internal(Box::new(error)));
                                }
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            return Ok(Self {
                                path: dir.join("data"),
                                staging_dir: Some(dir),
                                overwrite_identity: overwrite_identity.clone(),
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(BackendError::Internal(Box::new(e))),
                }
            }
        };
        reserve()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn install(self, dst: &Path, resolution: &ConflictResolution) -> Result<(), BackendError> {
        if self.staging_dir.is_some() {
            if matches!(resolution, ConflictResolution::Overwrite) {
                #[cfg(windows)]
                {
                    let expected_stage = self.stage_identity.as_ref().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged overwrite lacks bound stage identity",
                        )))
                    })?;
                    let expected_parent = self.parent_identity.as_ref().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged overwrite lacks bound parent identity",
                        )))
                    })?;
                    commit_staged_overwrite(
                        &self.path,
                        dst,
                        self.overwrite_identity.as_ref(),
                        Some(expected_stage),
                        Some(expected_parent),
                    )?;
                }
                #[cfg(not(windows))]
                {
                    commit_staged_overwrite(&self.path, dst, self.overwrite_identity.as_ref())?;
                }
            } else {
                #[cfg(windows)]
                {
                    let expected_stage = self.stage_identity.as_ref().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged install lacks bound stage identity",
                        )))
                    })?;
                    let expected_parent = self.parent_identity.as_ref().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged install lacks bound parent identity",
                        )))
                    })?;
                    install_staged_with_conflict(
                        &self.path,
                        dst,
                        resolution,
                        expected_stage,
                        expected_parent,
                    )?;
                }
                #[cfg(not(windows))]
                {
                    install_staged_with_conflict(&self.path, dst, resolution)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn open_verified_staged_writer(
    path: &Path,
    expected: &StableId,
) -> Result<std::fs::File, BackendError> {
    use std::os::windows::fs::{
        MetadataExt as _VerifiedMetaExt, OpenOptionsExt as _VerifiedOpenExt,
    };
    use std::os::windows::io::AsHandle as _VerifiedHandleExt;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    };
    // FILE_SHARE_DELETE lets Drop remove the staging file while this writer
    // handle is still open during task cancellation. Linux unlinks open files;
    // without DELETE sharing Windows would leak the staging directory.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .access_mode(GENERIC_WRITE | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = file
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    let attrs = metadata.file_attributes();
    if !metadata.is_file()
        || (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
    {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged file is not a regular non-reparse file: {}",
                path.display()
            ),
        ))));
    }
    let actual = crate::localfs::stable_id::get_stable_id_from_handle(file.as_handle())?;
    if actual != *expected {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("staged file identity changed: {}", path.display()),
        ))));
    }
    // Fail closed on the exact handle before any payload: the staged file must
    // carry the single inherited OWNER RIGHTS allow ACE. The check runs through
    // the audited Windows security boundary against the open handle, never a
    // pathname, so a swapped or broadened DACL cannot reach the stream.
    crate::common::windows_security_operation(
        crate::common::WindowsSecurityOperation::VerifyStagedWriterDacl {
            handle: file.as_handle(),
        },
    )
    .map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(file)
}

impl Drop for WriteDestination {
    fn drop(&mut self) {
        if let Some(dir) = &self.staging_dir {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Commit an overwrite after the stream completes without replacing regular-file metadata.
/// Existing files are updated in place; on Windows absent destinations are
/// finalized through a handle-relative sentinel and handle-bound rename anchored
/// to the verified parent, then the reference DACL is applied to the same
/// installed handle, while
/// elsewhere they use the no-replace rename fast path directly. If a
/// concurrent regular-file creator wins, update that file in place; links and
/// non-regular entries are rejected. The final in-place write is not atomic,
/// but cancellation during streaming leaves the existing destination untouched.
#[cfg(not(windows))]
fn commit_staged_overwrite(
    src: &Path,
    dst: &Path,
    expected: Option<&StableId>,
) -> Result<(), BackendError> {
    if let Some(expected_id) = expected {
        // Identity-bound overwrite selected against an existing regular file:
        // reopen no-follow, compare identity on that same handle, and only
        // then update the verified object in place. A disappeared or replaced
        // target fails closed without creating a parent-DACL file or touching
        // the racer.
        return copy_staged_into_verified(src, dst, expected_id);
    }
    match std::fs::symlink_metadata(dst) {
        Ok(_) => copy_staged_into_place(src, dst),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let install = rename_no_replace(src, dst);
            match install {
                Ok(()) => Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(dst) =>
                {
                    // Never replace a racer with the stage file's inherited metadata.
                    copy_staged_into_place(src, dst)
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        }
        Err(error) => Err(BackendError::Internal(Box::new(error))),
    }
}

#[cfg(windows)]
fn commit_staged_overwrite(
    src: &Path,
    dst: &Path,
    expected: Option<&StableId>,
    expected_stage: Option<&StableId>,
    expected_parent: Option<&StableId>,
) -> Result<(), BackendError> {
    if let Some(expected_id) = expected {
        // Identity-bound overwrite selected against an existing regular file:
        // reopen no-follow, compare identity on that same handle, and only
        // then update the verified object in place. A disappeared or replaced
        // target fails closed without creating a parent-DACL file or touching
        // the racer.
        return copy_staged_into_verified(src, dst, expected_id);
    }
    let (stage_id, parent_id) = match (expected_stage, expected_parent) {
        (Some(stage), Some(parent)) => (stage, parent),
        _ => {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "staged finalization requires bound stage and parent identity",
            ))));
        }
    };
    match std::fs::symlink_metadata(dst) {
        Ok(_) => copy_staged_into_place(src, dst),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let install = crate::common::finalize_staged_absent(
                src,
                dst,
                &stage_id.to_string(),
                &parent_id.to_string(),
            );
            match install {
                Ok(()) => Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(dst) =>
                {
                    // Never replace a racer with the stage file's inherited metadata.
                    copy_staged_into_place(src, dst)
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        }
        Err(error) => Err(BackendError::Internal(Box::new(error))),
    }
}

/// Staged-install variant of conflict handling for `WriteDestination` only.
/// On Windows absent candidates are finalized through a handle-relative sentinel
/// and handle-bound rename anchored to the verified parent, then the reference
/// DACL is applied to the same installed handle; elsewhere this keeps the
/// no-replace rename fast path
/// with no second copy. Existing entries keep conflict/skip/rename behavior
/// with no-replace races as the authority.
/// `install_with_conflict` itself is unchanged for identity-bound Move sources.
#[cfg(not(windows))]
fn install_staged_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
) -> Result<(), BackendError> {
    install_with_conflict(src, dst, resolution)
}

#[cfg(windows)]
fn install_staged_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
    expected_stage: &StableId,
    expected_parent: &StableId,
) -> Result<(), BackendError> {
    if matches!(resolution, ConflictResolution::Overwrite) {
        return commit_staged_overwrite(
            src,
            dst,
            None,
            Some(expected_stage),
            Some(expected_parent),
        );
    }
    let mut candidate = dst.to_path_buf();
    let mut suffixes = 1u64..=u64::MAX;
    loop {
        match std::fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match crate::common::finalize_staged_absent(
                    src,
                    &candidate,
                    &expected_stage.to_string(),
                    &expected_parent.to_string(),
                ) {
                    Ok(()) => return Ok(()),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::AlreadyExists
                            || is_occupied(&candidate) =>
                    {
                        // A racer won between the absent check and the no-replace
                        // rename; fall through to occupied handling below.
                    }
                    Err(error) => return Err(BackendError::Internal(Box::new(error))),
                }
            }
            Err(error) => return Err(BackendError::Internal(Box::new(error))),
            Ok(_) => {}
        }
        // Occupied: files, directories and dangling links all classify as taken.
        if matches!(resolution, ConflictResolution::Rename) {
            let index = suffixes.next().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::other(
                    "sibling name suffixes exhausted",
                )))
            })?;
            candidate = numbered_sibling_path(dst, index);
        } else {
            return Err(conflict_for(&candidate.to_string_lossy()));
        }
    }
}

/// Capture the stable identity of an existing regular destination through a
/// no-follow handle at selection time. The identity is read from the opened
/// handle itself, never from a second path lookup, so a link swap between the
/// metadata probe and the open cannot bind the wrong object.
fn capture_regular_identity(dst: &Path) -> Result<StableId, BackendError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(dst)
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let metadata = file
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let attrs = metadata.file_attributes();
        if !metadata.is_file()
            || (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "staged overwrite destination is not a regular file: {}",
                    dst.display()
                ),
            ))));
        }
        crate::localfs::stable_id::get_stable_id_from_handle(file.as_handle())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const NOFOLLOW: i32 = 0o400000;
        #[cfg(target_os = "macos")]
        const NOFOLLOW: i32 = 0x100;
        #[cfg(target_os = "linux")]
        const NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const NONBLOCK: i32 = 0x0004;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW | NONBLOCK)
            .open(dst)
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let metadata = file
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        if !metadata.is_file() {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "staged overwrite destination is not a regular file: {}",
                    dst.display()
                ),
            ))));
        }
        crate::localfs::stable_id::get_stable_id_from_metadata(dst, &metadata)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = dst;
        Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "staged overwrite safety is unavailable on this platform",
        ))))
    }
}

/// Read the stable identity from an already-opened destination handle. The
/// handle was opened no-follow, so this describes the exact object that will
/// be truncated, not whatever path currently resolves to.
fn stable_id_from_opened_target(
    dst: &Path,
    target: &std::fs::File,
) -> Result<StableId, BackendError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let _ = dst;
        crate::localfs::stable_id::get_stable_id_from_handle(target.as_handle())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let metadata = target
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        crate::localfs::stable_id::get_stable_id_from_metadata(dst, &metadata)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (dst, target);
        Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "staged overwrite safety is unavailable on this platform",
        ))))
    }
}

/// Copy staged bytes into the exact destination object selected at staging
/// time. The destination is reopened no-follow and its handle identity is
/// compared on that same handle before any truncation. Disappearance or a
/// changed identity fails closed without creating a new file or modifying the
/// replacement.
fn copy_staged_into_verified(
    src: &Path,
    dst: &Path,
    expected: &StableId,
) -> Result<(), BackendError> {
    let mut staged = std::fs::File::open(src).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let mut target =
        open_destination_nofollow(dst).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = target
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    #[cfg(windows)]
    let is_regular = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.is_file()
            && metadata.file_attributes()
                & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)
                == 0
    };
    #[cfg(not(windows))]
    let is_regular = metadata.is_file();
    if !is_regular {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination is not a regular file: {}",
                dst.display()
            ),
        ))));
    }
    let actual = stable_id_from_opened_target(dst, &target)?;
    if actual != *expected {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination identity changed: {}",
                dst.display()
            ),
        ))));
    }
    target
        .set_len(0)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    std::io::copy(&mut staged, &mut target).map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(())
}

/// Copy staged bytes into the existing destination file object.
///
/// Open the existing destination without following a newly substituted link,
/// validate the opened handle as a regular file, and only then truncate and copy.
/// Staging keeps the target file's mode, ACLs, xattrs and other security
/// metadata attached to its file object; it does not make the final in-place
/// commit atomic, so an I/O error during commit can leave partial new contents.
fn copy_staged_into_place(src: &Path, dst: &Path) -> Result<(), BackendError> {
    let mut staged = std::fs::File::open(src).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let mut target =
        open_destination_nofollow(dst).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = target
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    #[cfg(windows)]
    let is_regular = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    };
    #[cfg(not(windows))]
    let is_regular = metadata.is_file();
    if !is_regular {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination is not a regular file: {}",
                dst.display()
            ),
        ))));
    }
    target
        .set_len(0)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    std::io::copy(&mut staged, &mut target).map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_destination_nofollow(dst: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "linux")]
    const NOFOLLOW: i32 = 0o400000;
    #[cfg(target_os = "macos")]
    const NOFOLLOW: i32 = 0x100;
    #[cfg(target_os = "linux")]
    const NONBLOCK: i32 = 0o4000;
    #[cfg(target_os = "macos")]
    const NONBLOCK: i32 = 0x0004;
    // O_NONBLOCK prevents an adversarial FIFO replacement from hanging this
    // synchronous commit; it has no effect on regular-file I/O.
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(dst)
}

#[cfg(windows)]
fn open_destination_nofollow(dst: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dst)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_destination_nofollow(_dst: &Path) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "staged overwrite safety is unavailable on this platform",
    ))
}

fn install_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
) -> Result<(), BackendError> {
    install_with_conflict_using(src, dst, resolution, rename_no_replace)
}

fn conflict_for(display_path: &str) -> BackendError {
    BackendError::Conflict {
        object: Box::new(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("local".to_string()),
                stable_id: StableId("unknown".to_string()),
            },
            parent_stable_id: None,
            display_path: display_path.to_string(),
        }),
    }
}

fn is_occupied(path: &Path) -> bool {
    // symlink_metadata treats files, directories and dangling links as taken.
    std::fs::symlink_metadata(path).is_ok()
}

fn install_with_conflict_using(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), BackendError> {
    if matches!(resolution, ConflictResolution::Overwrite) {
        return std::fs::rename(src, dst).map_err(|e| BackendError::Internal(Box::new(e)));
    }
    let mut candidate = dst.to_path_buf();
    let mut suffixes = 1u64..=u64::MAX;
    loop {
        match rename(src, &candidate) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Normalize every destination-type collision: files, directories and
                // dangling links must classify as Conflict (or retry for Rename).
                // Some filesystems report directory collisions without AlreadyExists,
                // so an existing entry always means occupied here.
                let occupied =
                    e.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(&candidate);
                if !occupied {
                    return Err(BackendError::Internal(Box::new(e)));
                }
                if matches!(resolution, ConflictResolution::Rename) {
                    let index = suffixes.next().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::other(
                            "sibling name suffixes exhausted",
                        )))
                    })?;
                    candidate = numbered_sibling_path(dst, index);
                } else {
                    return Err(conflict_for(&candidate.to_string_lossy()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn root_ref(backend_id: &BackendId) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("root".to_string()),
            },
            parent_stable_id: None,
            display_path: String::new(),
        }
    }

    fn file_ref(backend_id: &BackendId, name: &str) -> ObjectRef {
        ObjectRef {
            display_path: name.into(),
            ..root_ref(backend_id)
        }
    }

    #[cfg(all(any(unix, windows), not(target_os = "macos")))]
    async fn native_name_fixture() -> (TempDir, LocalFsAdapter, ObjectRef, PathBuf, PathBuf) {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec())
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[
                110, 97, 116, 105, 118, 101, 45, 0xd800, 46, 116, 120, 116,
            ])
        };
        let root = TempDir::new().unwrap();
        let native = root.path().join(name);
        let alias = root.path().join("native-\u{fffd}.txt");
        std::fs::write(&native, b"A").unwrap();
        std::fs::write(&alias, b"replacement sibling B").unwrap();
        let id = BackendId("native-names".into());
        let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
        let entries = adapter
            .list_names(&root_ref(&id), None)
            .await
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name().name, entries[1].name().name);
        assert_ne!(
            entries[0].name().object_ref.key,
            entries[1].name().object_ref.key
        );
        let object = entries
            .iter()
            .find(|entry| entry.name().object_ref.local_path_is_lossy)
            .unwrap()
            .name()
            .object_ref
            .clone();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.name().object_ref.local_path_is_lossy)
                .count(),
            1
        );
        (root, adapter, object, native, alias)
    }

    #[cfg(any(unix, windows))]
    fn assert_native_refusal<T>(result: Result<T, BackendError>) {
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "local path cannot be represented losslessly as Unicode"
            })
        ));
    }

    /// The fail-closed contract must hold even on filesystems (such as macOS APFS)
    /// that never produce a lossy native name during listing: a lossy ObjectRef can
    /// still arrive from a cache or foreign backend and must be refused.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn lossy_object_ref_is_refused_without_a_native_name() {
        let root = TempDir::new().unwrap();
        let id = BackendId("lossy-ref".into());
        let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
        let alias = root.path().join("native-\u{fffd}.txt");
        std::fs::write(&alias, b"replacement sibling B").unwrap();
        let object = ObjectRef {
            context: None,
            local_path_is_lossy: true,
            ..file_ref(&id, "native-\u{fffd}.txt")
        };

        assert_native_refusal(adapter.read(&object, None).await);
        assert_native_refusal(adapter.stat(&object).await);
        let copy_dst = file_ref(&id, "copy.txt");
        assert_native_refusal(
            adapter
                .copy(
                    &object,
                    &copy_dst,
                    CopyOptions {
                        on_conflict: ConflictResolution::Fail,
                    },
                )
                .await,
        );
        let rename_dst = file_ref(&id, "renamed.txt");
        assert_native_refusal(
            adapter
                .move_object(
                    &object,
                    &rename_dst,
                    MoveOptions {
                        on_conflict: ConflictResolution::Fail,
                    },
                )
                .await,
        );
        assert_native_refusal(adapter.delete(&object, DeleteMode::Permanent).await);

        assert_eq!(std::fs::read(&alias).unwrap(), b"replacement sibling B");
        assert!(!root.path().join("copy.txt").exists());
        assert!(!root.path().join("renamed.txt").exists());
    }

    #[cfg(all(any(unix, windows), not(target_os = "macos")))]
    #[tokio::test]
    async fn native_name_read_and_metadata_refuse_lossy_alias() {
        let (_root, adapter, object, native, alias) = native_name_fixture().await;
        assert_native_refusal(adapter.read(&object, None).await);
        assert_native_refusal(adapter.stat(&object).await);
        assert_eq!(std::fs::read(native).unwrap(), b"A");
        assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
    }

    #[cfg(all(any(unix, windows), not(target_os = "macos")))]
    #[tokio::test]
    async fn native_name_copy_refuses_lossy_alias() {
        let (root, adapter, object, native, alias) = native_name_fixture().await;
        let dst = file_ref(&object.key.backend_id, "copy.txt");
        assert_native_refusal(
            adapter
                .copy(
                    &object,
                    &dst,
                    CopyOptions {
                        on_conflict: ConflictResolution::Fail,
                    },
                )
                .await,
        );
        assert!(!root.path().join("copy.txt").exists());
        assert_eq!(std::fs::read(native).unwrap(), b"A");
        assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
    }

    #[cfg(all(any(unix, windows), not(target_os = "macos")))]
    #[tokio::test]
    async fn native_name_rename_refuses_lossy_alias() {
        let (root, adapter, object, native, alias) = native_name_fixture().await;
        let dst = file_ref(&object.key.backend_id, "renamed.txt");
        assert_native_refusal(
            adapter
                .move_object(
                    &object,
                    &dst,
                    MoveOptions {
                        on_conflict: ConflictResolution::Fail,
                    },
                )
                .await,
        );
        assert!(!root.path().join("renamed.txt").exists());
        assert_eq!(std::fs::read(native).unwrap(), b"A");
        assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
    }

    #[cfg(all(any(unix, windows), not(target_os = "macos")))]
    #[tokio::test]
    async fn native_name_delete_refuses_lossy_alias() {
        let (_root, adapter, object, native, alias) = native_name_fixture().await;
        assert_native_refusal(adapter.delete(&object, DeleteMode::Permanent).await);
        assert_eq!(std::fs::read(native).unwrap(), b"A");
        assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
    }

    #[tokio::test]
    async fn unicode_name_operations_round_trip() {
        let root = TempDir::new().unwrap();
        let id = BackendId("unicode".into());
        let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
        std::fs::write(root.path().join("日本語.txt"), b"unicode content").unwrap();
        let entries = adapter
            .list_names(&root_ref(&id), None)
            .await
            .unwrap()
            .entries;
        let source = &entries[0].name().object_ref;
        assert!(!source.local_path_is_lossy);
        assert_eq!(entries[0].name().name, "日本語.txt");
        let mut read = adapter.read(source, None).await.unwrap();
        let mut content = Vec::new();
        read.stream.read_to_end(&mut content).await.unwrap();
        assert_eq!(content, b"unicode content");
        assert_eq!(
            adapter.stat(source).await.unwrap().size,
            Some(content.len() as u64)
        );
        let dst = file_ref(&id, "複製.txt");
        adapter
            .copy(
                source,
                &dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("複製.txt")).unwrap(),
            content
        );
        let renamed = file_ref(&id, "改名.txt");
        adapter
            .move_object(
                source,
                &renamed,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await
            .unwrap();
        assert!(!root.path().join("日本語.txt").exists());
        assert_eq!(
            std::fs::read(root.path().join("改名.txt")).unwrap(),
            content
        );
        adapter
            .delete(&renamed, DeleteMode::Permanent)
            .await
            .unwrap();
        assert!(!root.path().join("改名.txt").exists());
    }

    #[tokio::test]
    async fn persistent_range_installed_recovery_is_read_only_and_rechecks_identity() {
        use iris_platform_integration::staging::{decode_path, remove, OwnedStage};
        let root = TempDir::new().unwrap();
        let id = BackendId("range-recovery".into());
        let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
        let dst = file_ref(&id, "final");
        let dir = decode_path(&adapter.range_staging_path(&dst, "a-1").unwrap()).unwrap();
        let stage = OwnedStage::create(&dir, "binding", 4).unwrap();
        let identity = stage.file_identity().unwrap();
        drop(stage);
        assert!(adapter
            .open_range_write(&dst, 4, "a-1", "binding", Some("[0,0]"))
            .await
            .is_err());
        // Nullable legacy proof can be established only by normal stage validation.
        let session = adapter
            .open_range_write(&dst, 4, "a-1", "binding", None)
            .await
            .unwrap();
        assert_eq!(
            session.file_identity().unwrap().as_deref(),
            Some(identity.as_str())
        );
        session
            .write_range(
                Box::pin(std::io::Cursor::new(b"data".to_vec())),
                ByteRange {
                    offset: 0,
                    length: Some(4),
                },
            )
            .await
            .unwrap();
        drop(session);
        std::fs::rename(dir.join("data"), root.path().join("final")).unwrap();
        assert!(adapter
            .open_range_write(&dst, 4, "a-1", "binding", None)
            .await
            .is_err());
        assert!(adapter
            .open_range_write(&dst, 4, "a-1", "binding", Some("[0,0]"))
            .await
            .is_err());
        let session = adapter
            .open_range_write(&dst, 4, "a-1", "binding", Some(&identity))
            .await
            .unwrap();
        assert!(session.is_installed());
        let range = ByteRange {
            offset: 0,
            length: Some(4),
        };
        assert_eq!(session.read_range(range.clone()).await.unwrap(), b"data");
        assert!(session
            .write_range(Box::pin(std::io::Cursor::new(b"oops".to_vec())), range)
            .await
            .is_err());
        // Replace after verified reads: completion must reopen and compare identity.
        std::fs::rename(root.path().join("final"), root.path().join("original")).unwrap();
        std::fs::write(root.path().join("final"), b"data").unwrap();
        assert!(session.complete().await.is_err());
        assert_eq!(std::fs::read(root.path().join("final")).unwrap(), b"data");
        remove(&dir, "binding", 4).unwrap();
    }

    #[tokio::test]
    async fn range_staging_preserves_existing_and_concurrent_destinations() {
        const CHUNK: u64 = 8 * 1024 * 1024;
        struct WaitingReader(std::sync::Arc<tokio::sync::Notify>);
        impl AsyncRead for WaitingReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                self.0.notify_one();
                std::task::Poll::Pending
            }
        }
        for total_len in [CHUNK * 2, CHUNK * 2 + 1] {
            for outcome in ["reject", "read-failure", "cancel", "concurrent"] {
                let temp = TempDir::new().unwrap();
                let id = BackendId("range-staging".into());
                let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
                let dst = file_ref(&id, "final");
                let final_path = temp.path().join("final");
                let original = vec![0xa5; total_len as usize + 37];
                if outcome != "concurrent" {
                    std::fs::write(&final_path, &original).unwrap();
                }
                let staging = adapter
                    .begin_range_write(&dst, total_len, ConflictResolution::Fail)
                    .await
                    .unwrap();
                staging
                    .write_range(
                        Box::pin(std::io::Cursor::new(vec![7; CHUNK as usize])),
                        ByteRange {
                            offset: 0,
                            length: Some(CHUNK),
                        },
                    )
                    .await
                    .unwrap();
                if outcome == "concurrent" {
                    assert!(
                        !final_path.exists(),
                        "ranges must not create the public name"
                    );
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&final_path)
                        .unwrap();
                    std::fs::write(&final_path, &original).unwrap();
                }
                match outcome {
                    "read-failure" => {
                        let result = staging
                            .write_range(
                                Box::pin(std::io::Cursor::new(vec![9])),
                                ByteRange {
                                    offset: CHUNK,
                                    length: Some(total_len - CHUNK),
                                },
                            )
                            .await;
                        assert!(result.is_err());
                        drop(staging);
                    }
                    "cancel" => {
                        let started = std::sync::Arc::new(tokio::sync::Notify::new());
                        let reader = WaitingReader(started.clone());
                        {
                            let writing = staging.write_range(
                                Box::pin(reader),
                                ByteRange {
                                    offset: CHUNK,
                                    length: Some(total_len - CHUNK),
                                },
                            );
                            tokio::pin!(writing);
                            tokio::select! {
                                result = &mut writing => panic!("pending read completed: {result:?}"),
                                () = started.notified() => {}
                            }
                        } // Drop the in-progress write, then its staging owner.
                        drop(staging);
                    }
                    _ => {
                        staging
                            .write_range(
                                Box::pin(std::io::Cursor::new(vec![
                                    8;
                                    (total_len - CHUNK) as usize
                                ])),
                                ByteRange {
                                    offset: CHUNK,
                                    length: Some(total_len - CHUNK),
                                },
                            )
                            .await
                            .unwrap();
                        assert!(matches!(
                            staging.complete().await,
                            Err(BackendError::Conflict { .. })
                        ));
                    }
                }
                assert_eq!(std::fs::read(&final_path).unwrap(), original, "{outcome}");
                assert_eq!(
                    std::fs::read_dir(temp.path()).unwrap().count(),
                    1,
                    "staging cleanup: {outcome}"
                );
            }
        }
    }

    #[tokio::test]
    async fn same_file_copies_preserve_bytes_and_conflict_semantics() {
        for can_clone in [false, true] {
            for hard_link in [false, true] {
                for mode in [
                    ConflictResolution::Overwrite,
                    ConflictResolution::Fail,
                    ConflictResolution::Skip,
                    ConflictResolution::Rename,
                ] {
                    let temp = TempDir::new().expect("tempdir");
                    let backend_id = BackendId("same-file-test".into());
                    let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                    adapter.can_clone = can_clone; // false forces the non-reflink path.
                    let src = file_ref(&backend_id, "src.txt");
                    let dst =
                        file_ref(&backend_id, if hard_link { "alias.txt" } else { "src.txt" });
                    std::fs::write(temp.path().join("src.txt"), b"keep original").unwrap();
                    if hard_link {
                        std::fs::hard_link(
                            temp.path().join("src.txt"),
                            temp.path().join("alias.txt"),
                        )
                        .unwrap();
                    }
                    let result = adapter
                        .copy(
                            &src,
                            &dst,
                            CopyOptions {
                                on_conflict: mode.clone(),
                            },
                        )
                        .await;
                    match mode {
                        ConflictResolution::Overwrite => {
                            assert!(matches!(result, Err(BackendError::Internal(_))))
                        }
                        ConflictResolution::Fail | ConflictResolution::Skip => {
                            assert!(matches!(result, Err(BackendError::Conflict { .. })))
                        }
                        ConflictResolution::Rename => {
                            result.expect("rename copies to a distinct file");
                            let renamed = if hard_link {
                                "alias (1).txt"
                            } else {
                                "src (1).txt"
                            };
                            assert_eq!(
                                std::fs::read(temp.path().join(renamed)).unwrap(),
                                b"keep original"
                            );
                        }
                    }
                    assert_eq!(
                        std::fs::read(temp.path().join("src.txt")).unwrap(),
                        b"keep original"
                    );
                    assert_eq!(
                        std::fs::read(temp.path().join(&dst.display_path)).unwrap(),
                        b"keep original"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn existing_entries_obey_conflicts_for_every_mutation() {
        for dangling in [false, true] {
            if dangling && !cfg!(unix) {
                continue;
            }
            for mode in [
                ConflictResolution::Fail,
                ConflictResolution::Skip,
                ConflictResolution::Rename,
                ConflictResolution::Overwrite,
            ] {
                // Overwrite's historical symlink-following behavior for writes is unchanged.
                if dangling && matches!(mode, ConflictResolution::Overwrite) {
                    continue;
                }
                for operation in ["write", "stream", "clone-copy", "byte-copy", "move"] {
                    let temp = TempDir::new().expect("tempdir");
                    let backend_id = BackendId("conflict-test".into());
                    let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                    adapter.can_clone = operation == "clone-copy";
                    let src = file_ref(&backend_id, "src.txt");
                    let dst = file_ref(&backend_id, "dst.txt");
                    std::fs::write(temp.path().join("src.txt"), b"ours").expect("source");
                    let dst_path = temp.path().join("dst.txt");
                    if dangling {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink("missing", &dst_path).expect("dangling link");
                    } else {
                        std::fs::write(&dst_path, b"theirs").expect("destination");
                    }
                    let result = match operation {
                        "write" => {
                            adapter
                                .write_object(&dst, b"ours".to_vec(), mode.clone())
                                .await
                        }
                        "stream" => adapter
                            .write_from_reader(
                                &dst,
                                Box::pin(std::io::Cursor::new(b"ours")),
                                Some(4),
                                mode.clone(),
                            )
                            .await
                            .map(|outcome| outcome.ticket),
                        "move" => {
                            adapter
                                .move_object(
                                    &src,
                                    &dst,
                                    MoveOptions {
                                        on_conflict: mode.clone(),
                                    },
                                )
                                .await
                        }
                        _ => {
                            adapter
                                .copy(
                                    &src,
                                    &dst,
                                    CopyOptions {
                                        on_conflict: mode.clone(),
                                    },
                                )
                                .await
                        }
                    };
                    let renamed = matches!(mode, ConflictResolution::Rename);
                    let overwritten = matches!(mode, ConflictResolution::Overwrite);
                    if renamed || overwritten {
                        result.expect("successful mutation");
                        let output = if renamed {
                            temp.path().join("dst (1).txt")
                        } else {
                            dst_path.clone()
                        };
                        assert_eq!(std::fs::read(output).expect("output"), b"ours");
                    } else {
                        assert!(
                            matches!(result, Err(BackendError::Conflict { .. })),
                            "{operation} {mode:?}: {result:?}"
                        );
                    }
                    if !overwritten {
                        if dangling {
                            assert_eq!(
                                std::fs::read_link(&dst_path).expect("link survives"),
                                Path::new("missing")
                            );
                            assert!(!temp.path().join("missing").exists());
                        } else {
                            assert_eq!(std::fs::read(&dst_path).expect("destination"), b"theirs");
                        }
                    }
                    assert_eq!(
                        temp.path().join("src.txt").exists(),
                        operation != "move" || !(renamed || overwritten)
                    );
                    assert!(std::fs::read_dir(temp.path())
                        .expect("list")
                        .all(|entry| !entry
                            .expect("entry")
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".iris-")));
                }
            }
        }
    }

    #[tokio::test]
    async fn directory_entries_obey_conflicts_for_every_mutation() {
        for mode in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
            ConflictResolution::Overwrite,
        ] {
            for operation in ["write", "stream", "clone-copy", "byte-copy", "move"] {
                let temp = TempDir::new().expect("tempdir");
                let backend_id = BackendId("dir-conflict-test".into());
                let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                adapter.can_clone = operation == "clone-copy";
                let src = file_ref(&backend_id, "src.txt");
                let dst = file_ref(&backend_id, "dst.txt");
                std::fs::write(temp.path().join("src.txt"), b"ours").expect("source");
                let dst_path = temp.path().join("dst.txt");
                std::fs::create_dir(&dst_path).expect("directory destination");
                let result = match operation {
                    "write" => {
                        adapter
                            .write_object(&dst, b"ours".to_vec(), mode.clone())
                            .await
                    }
                    "stream" => adapter
                        .write_from_reader(
                            &dst,
                            Box::pin(std::io::Cursor::new(b"ours")),
                            Some(4),
                            mode.clone(),
                        )
                        .await
                        .map(|outcome| outcome.ticket),
                    "move" => {
                        adapter
                            .move_object(
                                &src,
                                &dst,
                                MoveOptions {
                                    on_conflict: mode.clone(),
                                },
                            )
                            .await
                    }
                    _ => {
                        adapter
                            .copy(
                                &src,
                                &dst,
                                CopyOptions {
                                    on_conflict: mode.clone(),
                                },
                            )
                            .await
                    }
                };
                if matches!(mode, ConflictResolution::Rename) {
                    result.expect("rename retries past directory");
                    assert!(dst_path.is_dir(), "directory destination survives");
                    assert_eq!(
                        std::fs::read(temp.path().join("dst (1).txt")).expect("renamed output"),
                        b"ours"
                    );
                } else if matches!(mode, ConflictResolution::Overwrite) {
                    assert!(
                        matches!(result, Err(BackendError::Internal(_))),
                        "{operation} overwrite onto directory must not replace it: {result:?}"
                    );
                    assert!(
                        dst_path.is_dir(),
                        "directory destination survives overwrite attempt"
                    );
                } else {
                    assert!(
                        matches!(result, Err(BackendError::Conflict { .. })),
                        "{operation} {mode:?} directory must conflict: {result:?}"
                    );
                    assert!(dst_path.is_dir(), "directory destination survives");
                }
                // A renamed move consumes the source; failed and overwrite-attempted
                // moves keep it.
                let renamed = matches!(mode, ConflictResolution::Rename);
                assert_eq!(
                    temp.path().join("src.txt").exists(),
                    operation != "move" || !renamed,
                    "source lifetime for directory collision"
                );
                assert!(std::fs::read_dir(temp.path())
                    .expect("list")
                    .all(|entry| !entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".iris-")));
            }
        }
    }

    #[tokio::test]
    async fn existing_fail_skip_short_circuits_without_staging_payload() {
        use std::task::{Context, Poll};
        struct CountingReader {
            polls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl tokio::io::AsyncRead for CountingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                buf.put_slice(b"ours");
                Poll::Ready(Ok(()))
            }
        }
        for is_dir in [false, true] {
            for dangling in [false, true] {
                if dangling && (is_dir || !cfg!(unix)) {
                    continue;
                }
                for mode in [ConflictResolution::Fail, ConflictResolution::Skip] {
                    let temp = TempDir::new().expect("tempdir");
                    let backend_id = BackendId("short-circuit-test".into());
                    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                    let dst = file_ref(&backend_id, "dst.txt");
                    let dst_path = temp.path().join("dst.txt");
                    if dangling {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink("missing", &dst_path).expect("dangling link");
                    } else if is_dir {
                        std::fs::create_dir(&dst_path).expect("directory");
                    } else {
                        std::fs::write(&dst_path, b"theirs").expect("destination");
                    }
                    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let reader = CountingReader {
                        polls: std::sync::Arc::clone(&polls),
                    };
                    let result = adapter
                        .write_from_reader(&dst, Box::pin(reader), Some(4), mode.clone())
                        .await;
                    assert!(
                        matches!(result, Err(BackendError::Conflict { .. })),
                        "existing target must conflict without staging: {result:?}"
                    );
                    assert_eq!(
                        polls.load(std::sync::atomic::Ordering::SeqCst),
                        0,
                        "payload must not be read when the target already exists"
                    );
                    if dangling {
                        #[cfg(unix)]
                        assert_eq!(
                            std::fs::read_link(&dst_path).expect("link survives"),
                            Path::new("missing")
                        );
                    } else if is_dir {
                        assert!(dst_path.is_dir());
                    } else {
                        assert_eq!(std::fs::read(&dst_path).expect("destination"), b"theirs");
                    }
                    assert!(std::fs::read_dir(temp.path())
                        .expect("list")
                        .all(|entry| !entry
                            .expect("entry")
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".iris-")));
                }
            }
        }
    }

    #[test]
    fn early_fail_skip_conflicts_fail_closed_on_metadata_errors() {
        let temp = TempDir::new().expect("tempdir");
        let dst = temp.path().join("destination");
        for mode in [ConflictResolution::Fail, ConflictResolution::Skip] {
            let result = LocalFsAdapter::early_conflict_using(&dst, "destination", &mode, |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected metadata failure",
                ))
            });
            assert!(matches!(result, Err(BackendError::Internal(_))));
        }
        assert!(std::fs::read_dir(temp.path())
            .expect("list")
            .next()
            .is_none());
    }

    #[test]
    fn install_handles_creators_after_selection_and_fails_closed() {
        for mode in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
        ] {
            let temp = TempDir::new().expect("tempdir");
            let src = temp.path().join("src.txt");
            let dst = temp.path().join("dst.txt");
            std::fs::write(&src, b"ours").expect("source");
            let mut attempts = 0;
            let result = install_with_conflict_using(&src, &dst, &mode, |src, selected| {
                attempts += 1;
                // Create the original and then the first suffix only AFTER each was selected.
                if attempts <= 2 {
                    std::fs::write(selected, b"racer")?;
                }
                rename_no_replace(src, selected)
            });
            assert_eq!(std::fs::read(&dst).expect("racer survives"), b"racer");
            if matches!(mode, ConflictResolution::Rename) {
                result.expect("retried rename");
                assert_eq!(attempts, 3);
                assert_eq!(
                    std::fs::read(temp.path().join("dst (1).txt")).expect("first racer"),
                    b"racer"
                );
                assert_eq!(
                    std::fs::read(temp.path().join("dst (2).txt")).expect("ours"),
                    b"ours"
                );
            } else {
                assert!(matches!(result, Err(BackendError::Conflict { .. })));
                assert_eq!(attempts, 1);
                assert_eq!(std::fs::read(&src).expect("source survives"), b"ours");
            }
        }
        let temp = TempDir::new().expect("tempdir");
        let src = temp.path().join("source");
        let dst = temp.path().join("destination");
        std::fs::write(&src, b"keep").expect("source");
        let result =
            install_with_conflict_using(&src, &dst, &ConflictResolution::Rename, |_, _| {
                Err(std::io::ErrorKind::Unsupported.into())
            });
        assert!(matches!(result, Err(BackendError::Internal(_))));
        assert!(src.exists());
        assert!(!dst.exists());
    }

    #[tokio::test]
    async fn streamed_write_conflicts_with_a_creator_during_read_and_cleans_failed_data() {
        struct CreatingReader {
            destination: PathBuf,
            read: bool,
        }
        impl AsyncRead for CreatingReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if !self.read {
                    std::fs::write(&self.destination, b"racer")?;
                    buffer.put_slice(b"ours");
                    self.read = true;
                }
                std::task::Poll::Ready(Ok(()))
            }
        }
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("stream-race-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let dst = file_ref(&backend_id, "dst.txt");
        let reader = CreatingReader {
            destination: temp.path().join("dst.txt"),
            read: false,
        };
        let result = adapter
            .write_from_reader(&dst, Box::pin(reader), Some(4), ConflictResolution::Fail)
            .await;
        assert!(matches!(result, Err(BackendError::Conflict { .. })));
        assert_eq!(
            std::fs::read(temp.path().join("dst.txt")).expect("racer"),
            b"racer"
        );
        let short = file_ref(&backend_id, "short.txt");
        assert!(adapter
            .write_from_reader(
                &short,
                Box::pin(std::io::Cursor::new(b"short")),
                Some(100),
                ConflictResolution::Rename
            )
            .await
            .is_err());
        assert!(!temp.path().join("short.txt").exists());
        assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 1);
    }

    #[tokio::test]
    async fn cancelled_streamed_write_removes_partial_staging() {
        const PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
        struct PartialThenWaitingReader {
            started: std::sync::Arc<tokio::sync::Notify>,
            remaining: usize,
            signaled_wait: bool,
        }
        impl AsyncRead for PartialThenWaitingReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let this = self.as_mut().get_mut();
                if this.remaining > 0 {
                    let count = this.remaining.min(buffer.remaining());
                    for byte in buffer.initialize_unfilled_to(count) {
                        *byte = b'x';
                    }
                    buffer.advance(count);
                    this.remaining -= count;
                    return std::task::Poll::Ready(Ok(()));
                }
                if !this.signaled_wait {
                    this.signaled_wait = true;
                    this.started.notify_one();
                }
                std::task::Poll::Pending
            }
        }

        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("stream-cancel-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let reader = PartialThenWaitingReader {
            started: std::sync::Arc::clone(&started),
            remaining: PAYLOAD_BYTES,
            signaled_wait: false,
        };
        let task = tokio::spawn(async move {
            adapter
                .write_from_reader(
                    &destination,
                    Box::pin(reader),
                    None,
                    ConflictResolution::Fail,
                )
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("stream should reach a pending read after flushing partial data");
        assert!(!destination_path.exists());
        let entries = std::fs::read_dir(temp.path())
            .expect("list staging")
            .collect::<Result<Vec<_>, _>>()
            .expect("staging entries");
        assert_eq!(entries.len(), 1, "the in-flight write owns one staging dir");
        assert!(entries[0]
            .file_name()
            .to_string_lossy()
            .starts_with(".iris-write-"));
        let staged_data = entries[0].path().join("data");
        assert!(staged_data.is_file());
        assert!(
            std::fs::metadata(&staged_data)
                .expect("staged data metadata")
                .len()
                > 0,
            "the reader must flush payload bytes to staging before cancellation"
        );

        task.abort();
        assert!(task.await.expect_err("aborted write task").is_cancelled());
        assert!(
            !destination_path.exists(),
            "canceled write must not install destination"
        );
        assert_eq!(
            std::fs::read_dir(temp.path())
                .expect("list after cancel")
                .count(),
            0,
            "dropping the write future must clean its partial staging directory"
        );
    }

    #[tokio::test]
    async fn cancelled_overwrite_preserves_existing_destination() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        struct PartialThenWaitingReader {
            started: std::sync::Arc<tokio::sync::Notify>,
            emitted_partial: bool,
            signaled_wait: bool,
        }
        impl AsyncRead for PartialThenWaitingReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if !self.emitted_partial {
                    buffer.put_slice(b"new bytes");
                    self.emitted_partial = true;
                    return std::task::Poll::Ready(Ok(()));
                }
                if !self.signaled_wait {
                    self.signaled_wait = true;
                    self.started.notify_one();
                }
                std::task::Poll::Pending
            }
        }

        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-cancel-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        std::fs::write(&destination_path, b"original bytes").expect("existing destination");
        #[cfg(unix)]
        std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o600))
            .expect("restrictive mode");
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let reader = PartialThenWaitingReader {
            started: std::sync::Arc::clone(&started),
            emitted_partial: false,
            signaled_wait: false,
        };
        let task = tokio::spawn(async move {
            adapter
                .write_from_reader(
                    &destination,
                    Box::pin(reader),
                    None,
                    ConflictResolution::Overwrite,
                )
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("overwrite stream should block after partial input");
        assert_eq!(
            std::fs::read(&destination_path).expect("destination during write"),
            b"original bytes",
            "a streamed overwrite must preserve the existing destination until install"
        );

        task.abort();
        assert!(task
            .await
            .expect_err("aborted overwrite task")
            .is_cancelled());
        assert_eq!(
            std::fs::read(&destination_path).expect("destination after cancel"),
            b"original bytes",
            "cancelling an overwrite must preserve existing destination contents"
        );
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&destination_path)
                .expect("metadata after cancel")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "cancelling an overwrite must preserve restrictive mode"
        );
        assert_eq!(
            std::fs::read_dir(temp.path())
                .expect("list after cancel")
                .count(),
            1,
            "cancelling an overwrite must remove its staging directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_overwrite_preserves_restrictive_mode_under_normal_umask() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-mode-0600-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        std::fs::write(&destination_path, b"original bytes").expect("existing destination");
        std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o600))
            .expect("restrictive mode");
        let before_ino = std::fs::metadata(&destination_path)
            .expect("metadata")
            .ino();
        adapter
            .write_from_reader(
                &destination,
                Box::pin(std::io::Cursor::new(b"replacement bytes")),
                Some(17),
                ConflictResolution::Overwrite,
            )
            .await
            .expect("staged overwrite");
        assert_eq!(
            std::fs::read(&destination_path).expect("contents"),
            b"replacement bytes"
        );
        let metadata = std::fs::metadata(&destination_path).expect("metadata");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "staged overwrite must not broaden a 0600 destination to the staged umask mode"
        );
        assert_eq!(
            metadata.ino(),
            before_ino,
            "in-place commit must reuse the existing file object (preserves ACLs/xattrs)"
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).expect("list").count(),
            1,
            "successful overwrite must remove its staging directory"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn staged_overwrite_preserves_windows_file_identity() {
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-windows-identity-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        std::fs::write(&destination_path, b"original bytes").expect("existing destination");
        let before = get_stable_id(&destination_path).expect("initial file identity");
        adapter
            .write_from_reader(
                &destination,
                Box::pin(std::io::Cursor::new(b"replacement bytes")),
                Some(17),
                ConflictResolution::Overwrite,
            )
            .await
            .expect("staged overwrite");
        assert_eq!(
            get_stable_id(&destination_path).expect("final file identity"),
            before,
            "in-place commit must retain the original NTFS file object and its DACL"
        );
        assert_eq!(
            std::fs::read(&destination_path).expect("contents"),
            b"replacement bytes"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_staged_dir_and_file_stay_private_while_streaming() {
        use crate::common::windows_staging_audit;

        let temp = TempDir::new().expect("tempdir");
        let dst_path = temp.path().join("dst.txt");
        let reference_path = temp.path().join("reference.txt");
        std::fs::write(&reference_path, b"").expect("direct-parent reference");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        assert!(target.path().is_file());
        assert_eq!(
            std::fs::metadata(target.path())
                .expect("staged metadata")
                .len(),
            0,
            "staged file must exist empty before payload"
        );
        // Payload stays private: the file inherits the atomic private directory
        // DACL and never carries the parent DACL while streaming.
        std::fs::write(target.path(), b"partial payload").expect("staged payload");
        let staging_dir = target
            .path()
            .parent()
            .expect("staging parent")
            .to_path_buf();
        let (dir_private, file_private, pre_equal) =
            windows_staging_audit(&staging_dir, target.path(), &reference_path)
                .expect("audit staging DACL");
        assert!(
            dir_private,
            "staging directory must be protected owner-only while streaming: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        assert!(
            file_private,
            "staged file must stay owner-only while payload is staged: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        assert!(
            !pre_equal,
            "private staged file must not yet match the direct-parent reference DACL: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        let names: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list parent")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !names.iter().any(|name| name.starts_with(".iris-sentinel-")),
            "sentinel is only for post-stream finalization, found {names:?}"
        );
        assert!(
            names.iter().any(|name| name.starts_with(".iris-write-")),
            "staging directory must own the in-flight payload, found {names:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_absent_install_finalizes_through_sentinel_with_parent_acl() {
        // Handle-relative regression for the parent ABA fix: the sentinel is
        // created with `NtCreateFile` bound to the verified parent handle
        // (`RootDirectory`), never via a parent pathname, so an
        // ancestor/path swap during creation cannot redirect the copied DACL.
        // The one-character destination exercises the rename-record ABI minimum.
        use crate::common::windows_staging_audit;

        let temp = TempDir::new().expect("tempdir");
        let reference_path = temp.path().join("reference.txt");
        std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
        let dst_path = temp.path().join("a");
        assert!(!dst_path.exists());
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        std::fs::write(target.path(), b"payload bytes").expect("staged payload");
        let staging_dir = target
            .path()
            .parent()
            .expect("staging parent")
            .to_path_buf();
        let (dir_private, file_private, pre_equal) =
            windows_staging_audit(&staging_dir, target.path(), &reference_path)
                .expect("pre-install audit");
        assert!(
            dir_private,
            "staging directory must stay private with payload: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        assert!(
            file_private,
            "staged payload must stay owner-only before install: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        assert!(
            !pre_equal,
            "private staged payload must not match the parent reference before finalization: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        let staged_path = target.path().to_path_buf();
        target
            .install(&dst_path, &ConflictResolution::Fail)
            .expect("absent no-replace install");
        assert_eq!(
            std::fs::read(&dst_path).expect("installed contents"),
            b"payload bytes"
        );
        assert!(
            !staged_path.exists(),
            "private staged file must not survive finalization"
        );
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".iris-write-")),
            "install must remove its staging directory, found {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "install must remove its sentinel, found {entries:?}"
        );
        assert_eq!(
            entries.len(),
            2,
            "install must leave only reference and destination, found {entries:?}"
        );
        let (_, final_private, post_equal) =
            windows_staging_audit(temp.path(), &dst_path, &reference_path)
                .expect("post-install audit");
        assert!(
            post_equal,
            "finalized new file must exactly match the direct-parent reference DACL"
        );
        // The finalized file inherits the parent ACL; it is not a private copy.
        assert!(
            !final_private,
            "finalized parent-ACL file must not stay owner-only"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_existing_overwrite_stays_in_place_with_private_staging() {
        use crate::common::windows_staging_audit;

        let temp = TempDir::new().expect("tempdir");
        let reference_path = temp.path().join("reference.txt");
        let acl_reference_path = temp.path().join("acl-reference.txt");
        std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
        std::fs::write(&acl_reference_path, b"custom ACL reference").expect("ACL reference");
        let dst_path = temp.path().join("dst.txt");
        std::fs::write(&dst_path, b"original bytes").expect("existing destination");
        let apply_synthetic_dacl = |path: &std::path::Path| {
            for args in [
                vec!["/inheritancelevel:d".to_owned()],
                vec!["/grant".to_owned(), "*S-1-5-4:R".to_owned()],
            ] {
                let output = std::process::Command::new("icacls")
                    .arg(path)
                    .args(&args)
                    .output()
                    .expect("run icacls for synthetic DACL");
                assert!(
                    output.status.success(),
                    "icacls failed to set synthetic protected DACL; stdout: {}; stderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        };
        // Preserve inherited access for the runner, but make both DACLs
        // protected and add the same mapped well-known Interactive SID ACE. The audit
        // helper compares exact ACE bytes and the DACL protection bit.
        apply_synthetic_dacl(&dst_path);
        apply_synthetic_dacl(&acl_reference_path);
        let (_, _, before_matches_parent) =
            windows_staging_audit(temp.path(), &dst_path, &reference_path)
                .expect("baseline parent-DACL audit");
        assert!(
            !before_matches_parent,
            "synthetic protected DACL must differ from the inherited parent DACL"
        );
        let (_, _, before_matches_synthetic) =
            windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
                .expect("baseline synthetic-DACL audit");
        assert!(
            before_matches_synthetic,
            "destination and synthetic reference must begin with identical DACL entries/protection"
        );
        let before = get_stable_id(&dst_path).expect("initial file identity");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        let staging_dir = target
            .path()
            .parent()
            .expect("staging parent")
            .to_path_buf();
        std::fs::write(target.path(), b"staged replacement").expect("staged payload");
        let (dir_private, file_private, pre_equal) =
            windows_staging_audit(&staging_dir, target.path(), &reference_path)
                .expect("staging audit");
        assert!(
            dir_private,
            "overwrite staging must stay private even for existing destinations: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        assert!(
            file_private,
            "overwrite staged payload must stay owner-only: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
        );
        target
            .install(&dst_path, &ConflictResolution::Overwrite)
            .expect("in-place overwrite");
        assert_eq!(
            std::fs::read(&dst_path).expect("contents"),
            b"staged replacement"
        );
        assert_eq!(
            get_stable_id(&dst_path).expect("final file identity"),
            before,
            "existing-file overwrite must reuse the file object and its DACL"
        );
        let (_, _, after_matches_synthetic) =
            windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
                .expect("post-overwrite synthetic-DACL audit");
        assert!(
            after_matches_synthetic,
            "in-place overwrite must preserve the destination's custom ACEs and DACL protection"
        );
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".iris-write-")),
            "overwrite must remove its staging directory, found {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "existing overwrite must not leave a sentinel, found {entries:?}"
        );
        assert_eq!(
            entries.len(),
            3,
            "overwrite must leave only the two references and destination, found {entries:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_bound_overwrite_disappearance_fails_closed_without_create() {
        let temp = TempDir::new().expect("tempdir");
        let dst_path = temp.path().join("dst.txt");
        std::fs::write(&dst_path, b"original bytes").expect("existing destination");
        let target =
            WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
                .expect("bound stage");
        std::fs::write(target.path(), b"staged replacement").expect("staged payload");
        // Simulate a racer deleting the bound destination during streaming.
        std::fs::remove_file(&dst_path).expect("simulate disappearance");
        let result = target.install(&dst_path, &ConflictResolution::Overwrite);
        assert!(
            result.is_err(),
            "disappeared bound destination must fail closed, got {result:?}"
        );
        assert!(
            !dst_path.exists(),
            "disappeared destination must not be recreated as a parent-DACL file"
        );
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".iris-write-")),
            "failed bound overwrite must remove its staging directory, found {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "failed bound overwrite must not leave a sentinel, found {entries:?}"
        );
        assert!(
            entries.is_empty(),
            "failed disappearance must leave no public file, found {entries:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_bound_overwrite_replacement_fails_closed_without_modify() {
        let temp = TempDir::new().expect("tempdir");
        let dst_path = temp.path().join("dst.txt");
        std::fs::write(&dst_path, b"original bytes").expect("existing destination");
        let target =
            WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
                .expect("bound stage");
        std::fs::write(target.path(), b"staged replacement").expect("staged payload");
        // Simulate a racer replacing the bound file with a broader-DACL file
        // during streaming: delete and recreate so the identity changes.
        std::fs::remove_file(&dst_path).expect("remove original");
        std::fs::write(&dst_path, b"racer bytes").expect("racer replacement");
        let racer_id = get_stable_id(&dst_path).expect("racer identity");
        let result = target.install(&dst_path, &ConflictResolution::Overwrite);
        assert!(
            result.is_err(),
            "replaced bound destination must fail closed, got {result:?}"
        );
        assert_eq!(
            std::fs::read(&dst_path).expect("racer contents"),
            b"racer bytes",
            "bound overwrite must not modify the replacement object"
        );
        assert_eq!(
            get_stable_id(&dst_path).expect("final racer identity"),
            racer_id,
            "bound overwrite must leave the replacement file object untouched"
        );
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".iris-write-")),
            "failed bound overwrite must remove its staging directory, found {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "failed bound overwrite must not leave a sentinel, found {entries:?}"
        );
        assert_eq!(
            entries.len(),
            1,
            "failed replacement must leave only the racer file, found {entries:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_cancelled_staged_write_leaves_no_stage_or_temp() {
        let temp = TempDir::new().expect("tempdir");
        let dst_path = temp.path().join("dst.txt");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        std::fs::write(target.path(), b"partial payload").expect("staged payload");
        let staging_dir = target
            .path()
            .parent()
            .expect("staging parent")
            .to_path_buf();
        assert!(staging_dir.exists());
        assert!(target.path().exists());
        drop(target);
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list after cancel")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            entries.is_empty(),
            "cancellation must remove staging dir and leave no sentinel, found {entries:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_stage_substitution_fails_closed_without_install() {
        let temp = TempDir::new().expect("tempdir");
        let victim_path = temp.path().join("victim.txt");
        std::fs::write(&victim_path, b"victim bytes").expect("victim");
        let dst_path = temp.path().join("new.txt");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        std::fs::write(target.path(), b"payload bytes").expect("staged payload");
        let staged_path = target.path().to_path_buf();
        // Simulate a same-user racer substituting the predictable staged file
        // with a different object after the writer handle was verified.
        std::fs::remove_file(&staged_path).expect("remove staged");
        std::fs::write(&staged_path, b"substituted bytes").expect("substituted");
        // The verified writer would now reject the substituted object before
        // any further payload.
        let expected = target
            .stage_identity
            .as_ref()
            .expect("bound stage identity")
            .clone();
        let writer_result = open_verified_staged_writer(&staged_path, &expected);
        assert!(
            writer_result.is_err(),
            "substituted staged file must fail writer verification, got {writer_result:?}"
        );
        let result = target.install(&dst_path, &ConflictResolution::Fail);
        assert!(
            result.is_err(),
            "substituted staged file must fail closed, got {result:?}"
        );
        assert!(
            !dst_path.exists(),
            "substituted staged file must not be installed"
        );
        assert_eq!(
            std::fs::read(&victim_path).expect("victim contents"),
            b"victim bytes",
            "stage substitution must not modify unrelated files"
        );
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries.iter().any(|name| name.starts_with(".iris-write-")),
            "failed substitution must remove its staging directory, found {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "failed substitution must not leave a sentinel, found {entries:?}"
        );
        assert_eq!(
            entries.len(),
            1,
            "failed substitution must leave only the victim file, found {entries:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_verified_writer_requires_private_inherited_dacl() {
        // Handle-level regression for the writer gate: the exact staged handle
        // must carry the single inherited OWNER RIGHTS allow ACE before any
        // payload, while an ordinary parent-inherited file must be rejected.
        let temp = TempDir::new().expect("tempdir");
        let dst_path = temp.path().join("dst.txt");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        let staged_path = target.path().to_path_buf();
        let expected = target
            .stage_identity
            .as_ref()
            .expect("bound stage identity")
            .clone();
        // Inherited private success at the writer layer, matching the existing
        // pathname privacy audits.
        let verified =
            open_verified_staged_writer(&staged_path, &expected).expect("private writer verifies");
        drop(verified);
        // Ordinary files inherit the direct-parent DACL rather than the single
        // OWNER RIGHTS ACE, so the same gate must fail closed without writing.
        let plain_path = temp.path().join("plain.txt");
        std::fs::write(&plain_path, b"plain bytes").expect("plain file");
        let plain_id = get_stable_id(&plain_path).expect("plain identity");
        let rejected = open_verified_staged_writer(&plain_path, &plain_id);
        assert!(
            rejected.is_err(),
            "broad DACL must fail writer verification, got {rejected:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_parent_identity_mismatch_fails_closed_without_broaden() {
        use crate::common::finalize_staged_absent;

        let temp = TempDir::new().expect("tempdir");
        let reference_path = temp.path().join("reference.txt");
        std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
        let dst_path = temp.path().join("new.txt");
        let target = WriteDestination::new_staged(&dst_path).expect("stage");
        std::fs::write(target.path(), b"payload bytes").expect("staged payload");
        let staged_path = target.path().to_path_buf();
        let stage_id = target
            .stage_identity
            .as_ref()
            .expect("bound stage identity")
            .to_string();
        // A mismatched parent identity must fail closed rather than applying a
        // parent DACL that was not proven to belong to the install directory.
        let bad_parent = "0:0";
        let result = finalize_staged_absent(&staged_path, &dst_path, &stage_id, bad_parent);
        assert!(
            result.is_err(),
            "mismatched parent identity must fail closed, got {result:?}"
        );
        assert!(
            !dst_path.exists(),
            "mismatched parent must not create the destination"
        );
        drop(target);
        let entries: Vec<_> = std::fs::read_dir(temp.path())
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            !entries
                .iter()
                .any(|name| name.starts_with(".iris-sentinel-")),
            "mismatched parent must not leave a sentinel, found {entries:?}"
        );
        assert_eq!(
            entries.len(),
            1,
            "mismatched parent must leave only the reference file, found {entries:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn staged_overwrite_preserves_macos_acl() {
        use std::process::Command;

        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("document");
        std::fs::write(&path, b"old contents").expect("existing file");
        let acl = || {
            let listing = Command::new("/bin/ls")
                .current_dir(temp.path())
                .args(["-le", "document"])
                .output()
                .expect("read ACL");
            assert!(listing.status.success());
            // Skip the long-format file metadata; only compare the ACEs.
            std::str::from_utf8(&listing.stdout)
                .expect("listing")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert!(Command::new("/bin/chmod")
            .args(["+a", "everyone deny execute"])
            .arg(&path)
            .output()
            .expect("set ACL")
            .status
            .success());
        let before = acl();
        assert!(before
            .iter()
            .any(|ace| ace.ends_with("everyone deny execute")));

        let id = BackendId("overwrite-acl-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
        adapter
            .write_from_reader(
                &file_ref(&id, "document"),
                Box::pin(std::io::Cursor::new(b"new")),
                None,
                ConflictResolution::Overwrite,
            )
            .await
            .expect("staged overwrite");
        assert_eq!(std::fs::read(&path).expect("contents"), b"new");
        assert!(acl() == before, "overwrite changed ACL entries");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_overwrite_preserves_executable_bits() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-exec-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "run.sh");
        let destination_path = temp.path().join("run.sh");
        std::fs::write(&destination_path, b"#!/bin/sh\necho old\n").expect("existing");
        std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o755))
            .expect("executable mode");
        adapter
            .write_from_reader(
                &destination,
                Box::pin(std::io::Cursor::new(b"#!/bin/sh\necho new\n")),
                None,
                ConflictResolution::Overwrite,
            )
            .await
            .expect("staged overwrite");
        let metadata = std::fs::metadata(&destination_path).expect("metadata");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o755,
            "staged overwrite must preserve executable bits"
        );
        assert!(std::fs::read(&destination_path)
            .expect("contents")
            .starts_with(b"#!/bin/sh\necho new"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_overwrite_absent_racer_keeps_racer_metadata() {
        use std::os::unix::fs::PermissionsExt;
        struct CreatingReader {
            destination: PathBuf,
            read: bool,
        }
        impl AsyncRead for CreatingReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if !self.read {
                    // Concurrent creator wins between selection (absent) and commit.
                    std::fs::write(&self.destination, b"racer bytes").expect("racer");
                    std::fs::set_permissions(
                        &self.destination,
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .expect("racer mode");
                    buffer.put_slice(b"ours");
                    self.read = true;
                }
                std::task::Poll::Ready(Ok(()))
            }
        }
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-absent-racer-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let dst = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        assert!(!destination_path.exists());
        let reader = CreatingReader {
            destination: destination_path.clone(),
            read: false,
        };
        adapter
            .write_from_reader(
                &dst,
                Box::pin(reader),
                Some(4),
                ConflictResolution::Overwrite,
            )
            .await
            .expect("overwrite commits in place over the racer");
        assert_eq!(
            std::fs::read(&destination_path).expect("contents"),
            b"ours",
            "overwrite bytes still win, but metadata must not"
        );
        assert_eq!(
            std::fs::metadata(&destination_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "must not clobber the concurrently created file with staged umask metadata"
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).expect("list").count(),
            1,
            "commit must remove its staging directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_overwrite_refuses_symlink_swap_and_cleans_staging() {
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-symlink-race-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        let target_path = temp.path().join("target.txt");
        std::fs::write(&destination_path, b"original bytes").expect("destination");
        std::fs::write(&target_path, b"target bytes").expect("target");
        // Stage through the adapter selection path, then swap the destination for
        // a symlink before commit to simulate a replacement race.
        let target = WriteDestination::new_staged(&destination_path).expect("stage");
        std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
        std::fs::remove_file(&destination_path).expect("remove for swap");
        std::os::unix::fs::symlink("target.txt", &destination_path).expect("swap to link");
        let install_path = destination_path.clone();
        let result = tokio::task::spawn_blocking(move || {
            target.install(&install_path, &ConflictResolution::Overwrite)
        })
        .await
        .expect("worker")
        .map(|_| ());
        // The adapter-level streamed path keeps following a symlink that already
        // exists at selection time; this test covers the opposite race where a
        // regular file (or absent entry) selected for staging becomes a link.
        let _ = (adapter, destination);
        assert!(
            result.is_err(),
            "staged commit over a swapped-in symlink must fail closed"
        );
        assert!(
            std::fs::symlink_metadata(&destination_path)
                .expect("link")
                .file_type()
                .is_symlink(),
            "failed commit must leave the swapped link in place"
        );
        assert_eq!(
            std::fs::read(&target_path).expect("target"),
            b"target bytes",
            "failed commit must not follow the link into its target"
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).expect("list").count(),
            2,
            "failed commit must clean staging but keep link and target"
        );
    }

    #[tokio::test]
    async fn staged_overwrite_absent_installs_and_cleans_staging() {
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-absent-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let dst = file_ref(&backend_id, "new.txt");
        let destination_path = temp.path().join("new.txt");
        assert!(!destination_path.exists());
        adapter
            .write_from_reader(
                &dst,
                Box::pin(std::io::Cursor::new(b"fresh bytes")),
                Some(11),
                ConflictResolution::Overwrite,
            )
            .await
            .expect("create absent destination");
        assert_eq!(
            std::fs::read(&destination_path).expect("contents"),
            b"fresh bytes"
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).expect("list").count(),
            1,
            "absent install must remove its staging directory"
        );
    }

    #[tokio::test]
    async fn staged_overwrite_refuses_directory_swap_and_cleans_staging() {
        let temp = TempDir::new().expect("tempdir");
        let destination_path = temp.path().join("dst.txt");
        std::fs::write(&destination_path, b"staged-bytes-source").expect("seed");
        let target = WriteDestination::new_staged(&destination_path).expect("stage");
        std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
        std::fs::remove_file(&destination_path).expect("remove for swap");
        std::fs::create_dir(&destination_path).expect("swap to directory");
        let result = target.install(&destination_path, &ConflictResolution::Overwrite);
        assert!(
            result.is_err(),
            "staged commit over a directory must fail closed"
        );
        assert!(
            std::fs::symlink_metadata(&destination_path)
                .expect("dir")
                .file_type()
                .is_dir(),
            "failed commit must leave the directory in place"
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).expect("list").count(),
            1,
            "failed commit must clean its staging directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streamed_overwrite_keeps_following_existing_symlink() {
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("overwrite-symlink-test".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
        let destination = file_ref(&backend_id, "dst.txt");
        let destination_path = temp.path().join("dst.txt");
        let target_path = temp.path().join("target.txt");
        std::fs::write(&target_path, b"original bytes").expect("target");
        std::os::unix::fs::symlink("target.txt", &destination_path).expect("destination link");

        adapter
            .write_from_reader(
                &destination,
                Box::pin(std::io::Cursor::new(b"replacement bytes")),
                Some(17),
                ConflictResolution::Overwrite,
            )
            .await
            .expect("overwrite the followed target");

        assert!(std::fs::symlink_metadata(&destination_path)
            .expect("destination metadata")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(&destination_path).expect("destination link"),
            Path::new("target.txt")
        );
        assert_eq!(
            std::fs::read(&target_path).expect("followed target contents"),
            b"replacement bytes"
        );
    }

    #[tokio::test]
    async fn nfs_non_overwrite_fails_closed_without_mutation() {
        let temp = TempDir::new().expect("tempdir");
        let backend_id = BackendId("nfs-conflict-test".into());
        let adapter = LocalFsAdapter::nfs_mount(temp.path().into(), backend_id.clone());
        let src = file_ref(&backend_id, "src");
        let dst = file_ref(&backend_id, "dst");
        std::fs::write(temp.path().join("src"), b"source").expect("source");
        for mode in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
        ] {
            assert!(matches!(
                adapter
                    .write_object(&dst, b"new".to_vec(), mode.clone())
                    .await,
                Err(BackendError::Unsupported { .. })
            ));
            assert!(matches!(
                adapter
                    .copy(
                        &src,
                        &dst,
                        CopyOptions {
                            on_conflict: mode.clone()
                        }
                    )
                    .await,
                Err(BackendError::Unsupported { .. })
            ));
            assert!(matches!(
                adapter
                    .move_object(&src, &dst, MoveOptions { on_conflict: mode })
                    .await,
                Err(BackendError::Unsupported { .. })
            ));
        }
        assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 1);
        adapter
            .write_object(&dst, b"allowed".to_vec(), ConflictResolution::Overwrite)
            .await
            .expect("overwrite is still available");
        assert_eq!(
            std::fs::read(temp.path().join("dst")).expect("read"),
            b"allowed"
        );
    }

    async fn create_flat_files(root: &Path, count: usize) {
        for index in 0..count {
            let path = root.join(format!("file-{index:04}.txt"));
            fs::write(path, b"x").await.expect("write synthetic file");
        }
    }

    #[tokio::test]
    async fn list_uses_localfs_cursor_between_pages() {
        let temp_dir = TempDir::new().expect("temp dir");
        create_flat_files(temp_dir.path(), LOCAL_LIST_PAGE_SIZE + 7).await;
        let backend_id = BackendId("localfs-cursor-test".to_string());
        let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
        let root = root_ref(&backend_id);

        let first_page = adapter.list_names(&root, None).await.expect("first page");
        assert_eq!(first_page.entries.len(), LOCAL_LIST_PAGE_SIZE);
        let cursor = first_page.next_cursor.expect("next cursor");
        assert!(cursor.0.starts_with(LOCAL_LIST_CURSOR_PREFIX));

        let second_page = adapter
            .list_names(&root, Some(cursor))
            .await
            .expect("second page");
        assert_eq!(second_page.entries.len(), 7);
        assert!(second_page.next_cursor.is_none());
    }

    #[tokio::test]
    async fn abandoned_list_cursors_are_bounded() {
        let temp_dir = TempDir::new().expect("temp dir");
        create_flat_files(temp_dir.path(), LOCAL_LIST_PAGE_SIZE + 1).await;
        let backend_id = BackendId("localfs-cursor-bound-test".to_string());
        let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
        let root = root_ref(&backend_id);

        for _ in 0..(MAX_ACTIVE_LIST_CURSORS + 8) {
            let page = adapter.list_names(&root, None).await.expect("first page");
            assert!(page.next_cursor.is_some());
        }

        let registry = adapter.list_cursors.lock().await;
        assert!(registry.states.len() <= MAX_ACTIVE_LIST_CURSORS);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_leaves_symlink_directory_kind_for_stat_hydration() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::create_dir(temp_dir.path().join("target-dir"))
            .await
            .expect("create target dir");
        std::os::unix::fs::symlink("target-dir", temp_dir.path().join("link-to-dir"))
            .expect("create symlink");

        let backend_id = BackendId("localfs-symlink-kind-test".to_string());
        let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
        let root = root_ref(&backend_id);

        let page = adapter.list_names(&root, None).await.expect("list root");
        let link_entry = page
            .entries
            .iter()
            .find(|entry| entry.name().name == "link-to-dir")
            .expect("symlink entry");

        assert!(link_entry.name().is_symlink);
        assert!(!link_entry.name().is_dir);
        assert_eq!(link_entry.metadata_level(), MetadataLevel::L0);
        assert!(
            iris_core_domain::types::list::ListEntry::from_listed_entry(link_entry.clone())
                .metadata_pending()
        );

        let metadata = adapter
            .stat(&link_entry.name().object_ref)
            .await
            .expect("stat symlink");
        assert!(metadata.is_dir);
        assert_eq!(metadata.size, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permanent_delete_removes_links_but_never_their_targets() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let target_dir = temp_dir.path().join("target-dir");
        std::fs::create_dir(&target_dir).expect("create target dir");
        std::fs::write(target_dir.join("keep.txt"), b"keep").expect("write kept file");
        std::os::unix::fs::symlink("target-dir", temp_dir.path().join("dir-link"))
            .expect("dir link");
        std::os::unix::fs::symlink("missing", temp_dir.path().join("dangling"))
            .expect("dangling link");

        let backend_id = BackendId("localfs-delete-link-test".to_string());
        let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
        for name in ["dir-link", "dangling"] {
            let object = ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId(name.to_string()),
                },
                parent_stable_id: None,
                display_path: name.to_string(),
            };
            adapter
                .delete(&object, DeleteMode::Permanent)
                .await
                .unwrap_or_else(|error| panic!("delete {name}: {error}"));
            assert!(std::fs::symlink_metadata(temp_dir.path().join(name)).is_err());
        }

        assert!(target_dir.join("keep.txt").exists());
    }

    #[tokio::test]
    async fn list_uses_path_keys_without_native_context() {
        use crate::localfs::move_pin::native_file_id;
        use iris_core_domain::backend_adapter::BackendAdapter;
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(temp.path().join("b.txt"), b"b").unwrap();
        std::fs::create_dir(temp.path().join("sub")).unwrap();
        std::fs::write(temp.path().join("sub").join("c.txt"), b"c").unwrap();
        let id = BackendId("list-native".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
        let root = root_ref(&id);
        let page = adapter.list_names(&root, None).await.unwrap();
        assert!(!page.entries.is_empty());
        for entry in &page.entries {
            let name = &entry.name();
            let full = temp.path().join(&name.object_ref.display_path);
            // Directory-entry key: path-encoded, never the native file id.
            let expected_key = StableId(iris_platform_integration::staging::encode_path(&full));
            assert_eq!(
                name.object_ref.key.stable_id, expected_key,
                "listed {} must use its path-encoded entry key",
                name.name
            );
            assert!(
                !name.is_inaccessible,
                "accessible entry must not be marked inaccessible"
            );
            assert!(
                name.is_type_known,
                "listed {} must stay typed in the name-only fast path",
                name.name
            );
            // Name-only fast path: no listing carries a native identity, not
            // even regular files. `pin_move_source` captures the identity
            // from the pinned handle at pin time.
            assert!(
                native_file_id(&name.object_ref).is_none(),
                "listed {} must leave native context absent",
                name.name
            );
        }
        // Distinct files have distinct entry keys; same file re-listed is stable.
        let ids: Vec<_> = page
            .entries
            .iter()
            .map(|e| e.name().object_ref.key.stable_id.clone())
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        sorted.dedup_by(|a, b| a.0 == b.0);
        assert_eq!(sorted.len(), ids.len(), "entry keys must distinguish files");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_distinguishes_hardlinks_and_symlinks_by_path_key() {
        use crate::localfs::move_pin::native_file_id;
        use iris_core_domain::backend_adapter::BackendAdapter;
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("regular.txt"), b"shared").unwrap();
        std::fs::hard_link(
            temp.path().join("regular.txt"),
            temp.path().join("hardlink.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink("regular.txt", temp.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink("missing-target", temp.path().join("dangling.txt")).unwrap();
        let id = BackendId("list-links".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
        let page = adapter.list_names(&root_ref(&id), None).await.unwrap();
        assert_eq!(page.entries.len(), 4);
        let by_name = |name: &str| {
            page.entries
                .iter()
                .find(|entry| entry.name().name == name)
                .unwrap_or_else(|| panic!("listed {name}"))
                .name()
                .clone()
        };
        let regular = by_name("regular.txt");
        let hardlink = by_name("hardlink.txt");
        let link = by_name("link.txt");
        let dangling = by_name("dangling.txt");
        // Each directory entry has a distinct path-encoded key, even the two
        // names sharing one inode.
        let mut keys = vec![
            regular.object_ref.key.stable_id.clone(),
            hardlink.object_ref.key.stable_id.clone(),
            link.object_ref.key.stable_id.clone(),
            dangling.object_ref.key.stable_id.clone(),
        ];
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        keys.dedup_by(|a, b| a.0 == b.0);
        assert_eq!(keys.len(), 4, "entry keys must distinguish every name");
        // Name-only fast path: hardlink aliases keep distinct entry keys and
        // leave native context absent; the pin captures the native identity
        // from the handle at pin time instead of reading it from the listing.
        for listed in [&regular, &hardlink] {
            assert!(!listed.is_symlink, "{} must not be a symlink", listed.name);
            assert!(
                listed.is_type_known,
                "{} must stay typed in the name-only fast path",
                listed.name
            );
            assert!(
                !listed.is_inaccessible,
                "{} must not be marked inaccessible",
                listed.name
            );
            assert!(
                native_file_id(&listed.object_ref).is_none(),
                "{} must leave native context absent",
                listed.name
            );
        }
        assert!(!regular.is_symlink);
        assert!(!hardlink.is_symlink);
        // Symlinks (including the dangling link) stay symlinks from the
        // no-follow file type, with no native context and distinct keys.
        for listed in [&link, &dangling] {
            assert!(listed.is_symlink, "{} must stay a symlink", listed.name);
            assert!(
                !listed.is_inaccessible,
                "{} must not be marked inaccessible",
                listed.name
            );
            assert!(
                native_file_id(&listed.object_ref).is_none(),
                "{} must not carry a native identity",
                listed.name
            );
        }
    }

    #[test]
    fn adapter_retains_trusted_root_identity_at_selection() {
        let temp = TempDir::new().unwrap();
        let id = BackendId("root-id".into());
        // Existing root: trusted native identity is retained.
        std::fs::write(temp.path().join("x"), b"x").unwrap();
        let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
        let expected = get_stable_id(temp.path()).unwrap();
        assert_eq!(adapter.pinned_root_id, Some(expected));
        // Missing root: no trusted identity, pin still fails closed later.
        let missing = temp.path().join("missing-root");
        let adapter_missing = LocalFsAdapter::new(missing, id.clone());
        assert_eq!(adapter_missing.pinned_root_id, None);
    }

    #[tokio::test]
    async fn move_source_pin_stays_disabled_and_fails_closed_off_ntfs() {
        use crate::localfs::move_pin::native_file_context;
        use iris_core_domain::backend_adapter::BackendAdapter;
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("file"), b"data").unwrap();
        let id = BackendId("pin-disabled".into());
        let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
        // Capabilities remain disabled: no cross-backend Move is claimed.
        assert!(!adapter.capabilities().can_pin_move_source);
        assert!(!adapter.capabilities().can_conditional_trash);
        // Directory-entry key with the native identity only in context.
        let path_key = StableId(iris_platform_integration::staging::encode_path(
            &temp.path().join("file"),
        ));
        let native = get_stable_id(&temp.path().join("file")).unwrap();
        let source = ObjectRef {
            context: Some(native_file_context(native)),
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: id.clone(),
                stable_id: path_key,
            },
            parent_stable_id: None,
            display_path: "file".to_string(),
        };
        // A contextless path-key ref reaches the platform pin: the actual
        // identity is captured from the final no-follow handle at pin time.
        let bare = ObjectRef {
            context: None,
            ..source.clone()
        };
        #[cfg(not(windows))]
        assert!(
            matches!(
                adapter.pin_move_source(&bare).await,
                Err(BackendError::Unsupported {
                    operation: "pin immutable move source"
                })
            ),
            "contextless pin must reach the platform pin"
        );
        #[cfg(windows)]
        let _ = adapter.pin_move_source(&bare).await;
        // A foreign nonempty context is never trusted as an identity.
        let foreign_pin = ObjectRef {
            context: Some(iris_core_domain::types::object::ObjectContext::new(
                "not-a-pin".to_string(),
            )),
            ..source.clone()
        };
        assert!(
            matches!(
                adapter.pin_move_source(&foreign_pin).await,
                Err(BackendError::Unsupported {
                    operation: "pin immutable move source with foreign context"
                })
            ),
            "pin with foreign context must fail closed"
        );
        // A shared native ID is insufficient when the ObjectKey names a
        // different directory entry: bind the path-key to the displayed path.
        // The hardlink listing fixture keeps distinct entry keys with native
        // context absent; the pin captures the identity from the handle and
        // still binds it to the requested path.
        let mismatched_entry = ObjectRef {
            display_path: "alias".to_string(),
            ..source.clone()
        };
        assert!(matches!(
            adapter.pin_move_source(&mismatched_entry).await,
            Err(BackendError::Unsupported {
                operation: "local move source entry key does not match its path"
            })
        ));
        // Off Windows (or off NTFS) the pin fails closed without deleting.
        let pinned = adapter.pin_move_source(&source).await;
        #[cfg(not(windows))]
        assert!(
            matches!(
                pinned,
                Err(BackendError::Unsupported {
                    operation: "pin immutable move source"
                })
            ),
            "non-Windows pin must fail closed: {pinned:?}"
        );
        #[cfg(windows)]
        let _ = pinned;
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"data");
        // Foreign context types are not pins: path operations still apply,
        // while pin lifecycle methods fail closed.
        let unbound = ObjectRef {
            context: Some(iris_core_domain::types::object::ObjectContext::new(
                "not-a-pin".to_string(),
            )),
            ..source.clone()
        };
        assert!(adapter.stat(&unbound).await.is_ok());
        assert!(adapter.delete_pinned_move_source(&unbound).await.is_err());
        assert!(adapter.release_move_source_pin(&unbound).await.is_err());
    }
}
