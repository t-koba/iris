use crate::smb::capabilities::smb_capabilities;
use crate::smb::connection::{SmbConnectionConfig, SmbListingConfig, SmbNativeSession, SmbPool};
use async_trait::async_trait;
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use iris_core_domain::types::list::{EntryNameOnly, ListCursor, ListPage, ListedEntry};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::{BackendId, ObjectContext, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use iris_smb_client::file::{close_guarded, mark_for_deletion, open_file_for_move_source};
use iris_smb_client::{
    close, copy_file_chunks, create_directory, delete, delete_tree, open_file_and_read,
    open_file_for_read, open_file_for_write, read_file_ranges_pipelined, rename, set_basic_info,
    stat_path, write_file_at, write_file_chunks_pipelined, Smb2CreateDisposition,
    Smb2CreateResponse, Smb2FileAttributes, Smb2FileBasicInformation, SmbClientError,
    SmbConnectionActor, SmbConnectionError, SmbDirectoryEntry, SmbDirectoryEnumeration, SmbHandle,
    SmbNtStatus, SmbReadRange, SmbTransportError, DEFAULT_READ_CHUNK_LENGTH,
    DEFAULT_WRITE_CHUNK_LENGTH,
};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

/// SMB adapter built on the native SMB2/3 client (never an OS mount).
/// Prefers server-side copy over client relay and avoids bursts of small random reads.
pub struct SmbAdapter {
    backend_id: BackendId,
    pool: Arc<SmbPool>,
    ticket_counter: AtomicU64,
    listing: SmbListingConfig,
    list_cursors: Arc<Mutex<HashMap<String, NativeListCursor>>>,
    cursor_reaper: Mutex<Option<tokio::task::JoinHandle<()>>>,
    cursor_reaper_wake: Arc<tokio::sync::Notify>,
}

struct NativeListCursor {
    directory: ObjectRef,
    generation: u64,
    enumeration: SmbDirectoryEnumeration,
    touched: Option<Instant>,
}

struct CursorRegistrationGuard {
    cursors: Arc<Mutex<HashMap<String, NativeListCursor>>>,
    token: Option<String>,
}

impl CursorRegistrationGuard {
    fn new(cursors: Arc<Mutex<HashMap<String, NativeListCursor>>>, token: String) -> Self {
        Self {
            cursors,
            token: Some(token),
        }
    }

    fn disarm(&mut self) {
        self.token = None;
    }
}

impl Drop for CursorRegistrationGuard {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let cursor = {
            let mut cursors = self
                .cursors
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cursors.remove(&token)
        };
        // Drop outside the registry lock; an unclosed enumeration synchronously
        // retires its SMB actor generation.
        drop(cursor);
    }
}

async fn close_list_cursors(
    cursors: Vec<NativeListCursor>,
    active_generation: u64,
) -> Result<(), BackendError> {
    let mut active_generation_error = None;
    for mut cursor in cursors {
        if let Err(error) = cursor.enumeration.close().await {
            if cursor.generation == active_generation && active_generation_error.is_none() {
                active_generation_error = Some(BackendError::Network(NetworkErrorDetail {
                    message: format!("SMB native directory cursor cleanup failed: {error}"),
                    is_timeout: false,
                }));
            }
        }
    }
    active_generation_error.map_or(Ok(()), Err)
}

fn invalid_list_cursor() -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "SMB list cursor is expired, consumed, or belongs to another directory/generation",
    )))
}

// An interrupted or ambiguous handle operation retires its transport instead
// of reusing a generation with an unknown handle or requests still in flight.
struct SmbGenerationGuard {
    pool: Arc<SmbPool>,
    generation: u64,
    armed: bool,
}

impl SmbGenerationGuard {
    fn new(pool: &Arc<SmbPool>, generation: u64) -> Self {
        Self {
            pool: Arc::clone(pool),
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SmbGenerationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.pool.mark_invalid(self.generation);
        }
    }
}

struct SmbMoveSourcePin {
    key: ObjectKey,
    native: SmbNativeSession,
    pool: Arc<SmbPool>,
    // Serialize requests that use this handle with the release that takes it.
    file: tokio::sync::Mutex<Option<SmbHandle>>,
}

impl SmbMoveSourcePin {
    async fn active_file(
        &self,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, SmbHandle>, BackendError> {
        tokio::sync::MutexGuard::try_map(self.file.lock().await, Option::as_mut).map_err(|_| {
            BackendError::Unsupported {
                operation: "SMB move source pin has been released",
            }
        })
    }

    async fn active_size(&self) -> Result<u64, BackendError> {
        let file = self.active_file().await?;
        self.native
            .actor
            .state()
            .await
            .map_err(|error| smb_network_error("check move source session", error))?;
        // The share lock protects the size captured by CREATE. Reopening for
        // path metadata would risk observing a different file.
        Ok(file.end_of_file)
    }

    async fn release(&self) -> Result<(), BackendError> {
        let Some(file) = self.file.lock().await.take() else {
            return Ok(());
        };
        close_smb_file(&self.pool, &self.native, file)
            .await
            .map_err(|error| smb_network_error("close move source pin", error))
    }
}

impl Drop for SmbMoveSourcePin {
    fn drop(&mut self) {
        if let Some(file) = self.file.get_mut().take() {
            schedule_smb_file_close(&self.pool, &self.native, file);
        }
    }
}

fn smb_move_source_pin(object: &ObjectRef) -> Option<&Arc<SmbMoveSourcePin>> {
    object.context.as_ref()?.downcast_ref()
}

fn reject_pinned_path_operation(object: &ObjectRef) -> Result<(), BackendError> {
    if smb_move_source_pin(object).is_some() {
        return Err(BackendError::Unsupported {
            operation: "path operation on a pinned SMB move source",
        });
    }
    Ok(())
}

impl SmbAdapter {
    pub fn new(config: SmbConnectionConfig, backend_id: BackendId) -> Self {
        Self {
            listing: config.listing.clone(),
            list_cursors: Arc::new(Mutex::new(HashMap::new())),
            cursor_reaper: Mutex::new(None),
            cursor_reaper_wake: Arc::new(tokio::sync::Notify::new()),
            pool: Arc::new(SmbPool::new(config)),
            backend_id,
            ticket_counter: AtomicU64::new(1),
        }
    }

    fn next_ticket(&self, kind: OperationKind) -> OperationTicket {
        let id = self.ticket_counter.fetch_add(1, Ordering::Relaxed);
        OperationTicket {
            id: TicketId(id),
            kind,
        }
    }

    async fn native_session(&self) -> Result<SmbNativeSession, BackendError> {
        Ok(self.pool.session().await?.native)
    }

    fn move_source_pin<'a>(
        &self,
        object: &'a ObjectRef,
    ) -> Result<Option<&'a Arc<SmbMoveSourcePin>>, BackendError> {
        let pin = smb_move_source_pin(object);
        if pin.is_some_and(|pin| pin.key != object.key || !Arc::ptr_eq(&self.pool, &pin.pool)) {
            return Err(BackendError::Unsupported {
                operation: "SMB move source pin belongs to a different object or connection pool",
            });
        }
        Ok(pin)
    }

    fn require_move_source_pin<'a>(
        &self,
        object: &'a ObjectRef,
    ) -> Result<&'a SmbMoveSourcePin, BackendError> {
        self.move_source_pin(object)?
            .map(Arc::as_ref)
            .ok_or(BackendError::Unsupported {
                operation: "SMB move source pin required",
            })
    }

    async fn with_read_reconnect<T, Operation, OperationFuture>(
        &self,
        operation: Operation,
    ) -> Result<T, BackendError>
    where
        Operation: Fn(SmbNativeSession) -> OperationFuture,
        OperationFuture: Future<Output = Result<T, BackendError>>,
    {
        let native = self.native_session().await?;
        match operation(native.clone()).await {
            Err(BackendError::Network(_)) => {
                self.pool.invalidate(native.generation).await;
                let retry_native = self.native_session().await?;
                let result = operation(retry_native.clone()).await;
                if matches!(result, Err(BackendError::Network(_))) {
                    self.pool.invalidate(retry_native.generation).await;
                }
                result
            }
            result => result,
        }
    }

    async fn finish_mutation<T>(
        &self,
        native: &SmbNativeSession,
        result: Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        if matches!(&result, Err(BackendError::Network(_))) {
            self.pool.invalidate(native.generation).await;
        }
        result
    }

    fn start_cursor_reaper(&self) {
        let mut task = self
            .cursor_reaper
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if task.is_some() {
            return;
        }

        let cursors = Arc::downgrade(&self.list_cursors);
        let pool = Arc::downgrade(&self.pool);
        let wake = self.cursor_reaper_wake.clone();
        let idle_timeout = self.listing.idle_timeout;
        *task = Some(tokio::spawn(async move {
            loop {
                let Some(registry) = cursors.upgrade() else {
                    break;
                };
                let deadline = registry
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .values()
                    .filter_map(|state| {
                        state
                            .touched
                            .and_then(|touched| touched.checked_add(idle_timeout))
                    })
                    .min();
                drop(registry);

                match deadline {
                    Some(deadline) => {
                        tokio::select! {
                            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                            _ = wake.notified() => {}
                        }
                    }
                    None => wake.notified().await,
                }

                let Some(registry) = cursors.upgrade() else {
                    break;
                };
                let now = Instant::now();
                let expired = {
                    let mut registry = registry.lock().unwrap_or_else(|error| error.into_inner());
                    let keys = registry
                        .iter()
                        .filter(|(_, state)| {
                            state
                                .touched
                                .is_some_and(|touched| now.duration_since(touched) >= idle_timeout)
                        })
                        .map(|(key, _)| key.clone())
                        .collect::<Vec<_>>();
                    keys.into_iter()
                        .filter_map(|key| registry.remove(&key))
                        .collect::<Vec<_>>()
                };
                drop(registry);

                for mut cursor in expired {
                    if cursor.enumeration.close().await.is_err() {
                        if let Some(pool) = pool.upgrade() {
                            pool.invalidate(cursor.generation).await;
                        }
                    }
                }
            }
        }));
    }

    async fn list_names_native(
        &self,
        native: &SmbNativeSession,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        self.start_cursor_reaper();
        // Take ownership before any await. Cancellation drops these states and
        // synchronously shuts down their actors; no lock spans SMB I/O.
        let (state, expired) = {
            let mut registry = self
                .list_cursors
                .lock()
                .expect("SMB cursor registry mutex poisoned");
            let now = Instant::now();
            let keys = registry
                .iter()
                .filter(|(_, state)| {
                    state.touched.is_some_and(|touched| {
                        now.duration_since(touched) >= self.listing.idle_timeout
                    }) || state.generation < native.generation
                })
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            let expired = keys
                .into_iter()
                .filter_map(|key| registry.remove(&key))
                .collect();
            let state = cursor
                .as_ref()
                .and_then(|cursor| registry.remove(&cursor.0));
            (state, expired)
        };
        close_list_cursors(expired, native.generation).await?;
        let mut state = match (cursor, state) {
            (Some(_), Some(mut state)) => {
                if state.directory.key != dir.key
                    || state.directory.display_path != dir.display_path
                    || state.generation != native.generation
                {
                    if let Err(error) = state.enumeration.close().await {
                        return Err(BackendError::Network(NetworkErrorDetail {
                            message: format!("SMB native directory cursor cleanup failed: {error}"),
                            is_timeout: false,
                        }));
                    }
                    return Err(invalid_list_cursor());
                }
                state
            }
            (Some(_), None) => return Err(invalid_list_cursor()),
            (None, _) => NativeListCursor {
                directory: dir.clone(),
                generation: native.generation,
                enumeration: SmbDirectoryEnumeration::open(
                    &native.actor,
                    smb_relative_path(&dir.display_path)?,
                )
                .await
                .map_err(|error| smb_network_error("open directory", error))?,
                touched: Some(Instant::now()),
            },
        };
        let mut entries = Vec::new();
        while entries.len() < self.listing.page_size.get() && !state.enumeration.is_closed() {
            let remaining =
                std::num::NonZeroUsize::new(self.listing.page_size.get() - entries.len())
                    .expect("directory page has remaining capacity");
            let page = state
                .enumeration
                .next_page(remaining)
                .await
                .map_err(|error| {
                    smb_list_directory_error(
                        error,
                        native.negotiated.dialect,
                        native.negotiated.max_transact_size,
                    )
                })?;
            entries.extend(
                page.into_iter()
                    .filter(|entry| entry.file_name != "." && entry.file_name != "..")
                    .map(|entry| self.native_listed_entry(dir, entry)),
            );
        }
        let next_cursor = if state.enumeration.is_closed() {
            None
        } else {
            // Random one-use tokens are adapter-owned, never SMB file_index or
            // a numeric offset. A new token is issued for every returned page.
            let mut random = [0u8; 16];
            if SystemRandom::new().fill(&mut random).is_err() {
                let _ = state.enumeration.close().await;
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "SMB cursor randomness unavailable",
                ))));
            }
            let token = format!(
                "smb-list:{}",
                random
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            );
            // Do not start the idle period until the cursor is actually
            // returned; closing evicted handles below may take time.
            state.touched = None;
            let evicted = {
                let mut registry = self
                    .list_cursors
                    .lock()
                    .expect("SMB cursor registry mutex poisoned");
                let mut evicted = Vec::new();
                if registry.len() >= self.listing.max_active.get() {
                    if let Some(key) = registry
                        .iter()
                        .min_by_key(|(_, state)| state.touched.unwrap_or_else(Instant::now))
                        .map(|(key, _)| key.clone())
                    {
                        evicted.extend(registry.remove(&key));
                    }
                }
                evicted.extend(registry.insert(token.clone(), state));
                evicted
            };
            let mut registration =
                CursorRegistrationGuard::new(self.list_cursors.clone(), token.clone());
            // The armed guard removes this unreturned cursor on close failure
            // or future cancellation while the evicted handles are closed.
            close_list_cursors(evicted, native.generation).await?;
            let registered = {
                let mut registry = self
                    .list_cursors
                    .lock()
                    .expect("SMB cursor registry mutex poisoned");
                registry.get_mut(&token).is_some_and(|state| {
                    state.touched = Some(Instant::now());
                    true
                })
            };
            if !registered {
                return Err(invalid_list_cursor());
            }
            self.cursor_reaper_wake.notify_one();
            registration.disarm();
            Some(ListCursor(token))
        };
        Ok(ListPage {
            entries,
            next_cursor,
        })
    }

    fn native_listed_entry(&self, dir: &ObjectRef, entry: SmbDirectoryEntry) -> ListedEntry {
        let display_path = child_display_path(&dir.display_path, &entry.file_name);
        // Reparse tags are not interpreted here, so none is safe to traverse as a directory.
        let is_reparse_point = entry
            .file_attributes
            .contains(Smb2FileAttributes::REPARSE_POINT);
        ListedEntry::NameOnly(EntryNameOnly {
            object_ref: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: self.backend_id.clone(),
                    stable_id: StableId(display_path.clone()),
                },
                parent_stable_id: Some(dir.key.stable_id.clone()),
                display_path,
            },
            name: entry.file_name,
            is_dir: entry
                .file_attributes
                .contains(Smb2FileAttributes::DIRECTORY)
                && !is_reparse_point,
            is_type_known: true,
            is_symlink: is_reparse_point,
            is_inaccessible: false,
        })
    }

    async fn stat_path_native(
        &self,
        native: &SmbNativeSession,
        object: &ObjectRef,
    ) -> Result<Smb2CreateResponse, BackendError> {
        stat_path(&native.actor, smb_relative_path(&object.display_path)?)
            .await
            .map_err(|error| match error {
                SmbConnectionError::UnexpectedStatus {
                    status: 0xc000_000f | 0xc000_0034 | 0xc000_003a,
                    ..
                } => BackendError::NotFound {
                    object: Box::new(object.clone()),
                },
                error => smb_network_error("stat child", error),
            })
    }

    async fn stat_native(
        &self,
        native: &SmbNativeSession,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if object.display_path.is_empty() {
            return Ok(MetadataResult {
                level,
                is_dir: true,
                is_type_known: true,
                size: None,
                mtime: None,
                ctime: None,
                content_type: None,
                etag: None,
            });
        }

        let entry = self.stat_path_native(native, object).await?;
        let is_dir = entry
            .file_attributes
            .contains(Smb2FileAttributes::DIRECTORY)
            && !entry
                .file_attributes
                .contains(Smb2FileAttributes::REPARSE_POINT);

        Ok(MetadataResult {
            level,
            is_dir,
            is_type_known: true,
            size: if is_dir {
                None
            } else {
                Some(entry.end_of_file)
            },
            mtime: filetime_to_system_time(entry.last_write_time),
            ctime: filetime_to_system_time(entry.creation_time),
            content_type: mime_guess::from_path(&object.display_path)
                .first()
                .map(|mime| mime.to_string()),
            etag: None,
        })
    }

    async fn read_native(
        &self,
        native: &SmbNativeSession,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let smb_path = smb_relative_path(&object.display_path)?;
        let start = range.as_ref().map_or(0, |range| range.offset);
        let initial_length = range
            .as_ref()
            .and_then(|range| range.length)
            .unwrap_or(u64::from(DEFAULT_READ_CHUNK_LENGTH))
            .min(u64::from(DEFAULT_READ_CHUNK_LENGTH)) as u32;
        let (file, initial_data) = if initial_length == 0 {
            (
                open_file_for_read(&native.actor, smb_path)
                    .await
                    .map_err(|error| smb_network_error("open file", error))?,
                Vec::new(),
            )
        } else {
            open_file_and_read(
                &native.actor,
                smb_path,
                SmbReadRange {
                    offset: start,
                    length: initial_length,
                },
            )
            .await
            .map_err(|error| smb_network_error("open file and read", error))?
        };
        let size = file.end_of_file;
        Ok(NativeSmbReadStream::open(
            Arc::clone(&self.pool),
            native.clone(),
            NativeSmbReadSource::Owned(file),
            size,
            range,
            initial_data,
        ))
    }

    async fn native_conflict_display_path(
        &self,
        native: &SmbNativeSession,
        dst: &ObjectRef,
        on_conflict: &ConflictResolution,
    ) -> Result<String, BackendError> {
        if !self.native_path_exists(native, &dst.display_path).await? {
            return Ok(dst.display_path.clone());
        }

        match on_conflict {
            ConflictResolution::Overwrite => Ok(dst.display_path.clone()),
            ConflictResolution::Fail | ConflictResolution::Skip => Err(BackendError::Conflict {
                object: Box::new(dst.clone()),
            }),
            ConflictResolution::Rename => {
                for attempt in 1..=u32::MAX {
                    let candidate = native_conflict_name(&dst.display_path, attempt)?;
                    if !self.native_path_exists(native, &candidate).await? {
                        return Ok(candidate);
                    }
                }
                Err(BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "exhausted SMB conflict rename candidates",
                ))))
            }
        }
    }

    async fn native_path_exists(
        &self,
        native: &SmbNativeSession,
        display_path: &str,
    ) -> Result<bool, BackendError> {
        if display_path.is_empty() {
            return Ok(true);
        }
        match self
            .stat_native(
                native,
                &self.object_ref_for_display_path(display_path),
                MetadataLevel::L0,
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(BackendError::NotFound { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn object_ref_for_display_path(&self, display_path: &str) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(display_path.to_string()),
            },
            parent_stable_id: parent_stable_id_for_display_path(display_path),
            display_path: display_path.to_string(),
        }
    }

    async fn write_bytes_native(
        &self,
        native: &SmbNativeSession,
        display_path: &str,
        data: Vec<u8>,
        create_disposition: Smb2CreateDisposition,
    ) -> Result<(), BackendError> {
        let smb_path = smb_relative_path(display_path)?;
        let file = open_file_for_write(&native.actor, smb_path, create_disposition)
            .await
            .map_err(|error| smb_network_error("open file for write", error))?;
        let write_result = if data.is_empty() {
            Ok(())
        } else {
            write_file_at(&native.actor, &file, 0, data)
                .await
                .map(|_| ())
                .map_err(|error| smb_network_error("write file", error))
        };
        let close_result = close(&native.actor, file)
            .await
            .map(|_| ())
            .map_err(|error| smb_network_error("close written file", error));
        write_result.and(close_result)
    }

    async fn write_reader_native(
        &self,
        native: &SmbNativeSession,
        display_path: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        create_disposition: Smb2CreateDisposition,
    ) -> Result<(), BackendError> {
        let smb_path = smb_relative_path(display_path)?;
        let mut guard = SmbGenerationGuard::new(&self.pool, native.generation);
        let file = open_file_for_write(&native.actor, smb_path, create_disposition)
            .await
            .map_err(|error| smb_network_error("open file for streaming write", error))?;
        const PIPELINE_DEPTH: usize = 8;
        let mut offset = 0u64;
        let mut buffer = vec![0; DEFAULT_WRITE_CHUNK_LENGTH];
        let mut write_result = Ok(());

        'stream: loop {
            let mut chunks = Vec::with_capacity(PIPELINE_DEPTH);
            for _ in 0..PIPELINE_DEPTH {
                let read = match reader.read(&mut buffer).await {
                    Ok(read) => read,
                    Err(error) => {
                        write_result = Err(BackendError::Internal(Box::new(error)));
                        break 'stream;
                    }
                };
                if read == 0 {
                    break;
                }
                chunks.push((offset, buffer[..read].to_vec()));
                offset = offset.saturating_add(read as u64);
            }
            if chunks.is_empty() {
                break;
            }
            if let Err(error) =
                write_file_chunks_pipelined(&native.actor, &file, chunks, PIPELINE_DEPTH).await
            {
                // The pipeline returns on its first error and detaches sibling
                // tasks (at most PIPELINE_DEPTH). They retain their actor request
                // deadlines. Skip CLOSE: it could race those writes on the wire.
                // The armed guard invalidates and evicts this generation; the
                // actor drains dispatched requests before closing the connection.
                return Err(smb_network_error("streaming write", error));
            }
        }

        let close_result = close(&native.actor, file)
            .await
            .map(|_| ())
            .map_err(|error| smb_network_error("close streamed file", error));
        guard.armed = close_result.is_err();
        // A reader error takes precedence over a cleanup error.
        write_result.and(close_result)
    }

    async fn move_native(
        &self,
        native: &SmbNativeSession,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: &MoveOptions,
    ) -> Result<(), BackendError> {
        // Metadata exposes directory reparse points as links; CREATE for rename
        // still needs their raw DIRECTORY bit while OPEN_REPARSE_POINT avoids traversal.
        let source_attributes = self.stat_path_native(native, src).await?.file_attributes;
        let final_display_path = self
            .native_conflict_display_path(native, dst, &options.on_conflict)
            .await?;
        let source_path = smb_relative_path(&src.display_path)?;
        let target_path = smb_relative_path(&final_display_path)?;
        let replace_if_exists = matches!(options.on_conflict, ConflictResolution::Overwrite);
        rename(
            &native.actor,
            source_path,
            target_path,
            source_attributes.contains(Smb2FileAttributes::DIRECTORY),
            replace_if_exists,
        )
        .await
        .map_err(|error| smb_network_error("rename", error))
    }

    async fn copy_native(
        &self,
        native: &SmbNativeSession,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: &CopyOptions,
    ) -> Result<(), BackendError> {
        let src_metadata = self.stat_native(native, src, MetadataLevel::L1).await?;
        if src_metadata.is_dir {
            return Err(BackendError::Unsupported {
                operation: "copy SMB native directory with COPYCHUNK",
            });
        }

        let final_display_path = self
            .native_conflict_display_path(native, dst, &options.on_conflict)
            .await?;
        let source_path = smb_relative_path(&src.display_path)?;
        let target_path = smb_relative_path(&final_display_path)?;
        copy_file_chunks(
            &native.actor,
            source_path,
            target_path.clone(),
            native_write_disposition(&options.on_conflict),
        )
        .await
        .map_err(|error| smb_network_error("server-side copy", error))?;

        if let Some(mtime) = src_metadata.mtime {
            set_basic_info(
                &native.actor,
                target_path,
                Smb2FileBasicInformation {
                    creation_time: 0,
                    last_access_time: 0,
                    last_write_time: system_time_to_filetime(mtime)?,
                    change_time: 0,
                    file_attributes: Smb2FileAttributes(0),
                },
            )
            .await
            .map_err(|error| smb_network_error("set copied file times", error))?;
        }

        Ok(())
    }

    async fn delete_native_recursive(
        &self,
        native: &SmbNativeSession,
        object: &ObjectRef,
    ) -> Result<(), BackendError> {
        let path = smb_relative_path(&object.display_path)?;
        if path.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "delete SMB share root",
            });
        }
        delete_tree(&native.actor, &path)
            .await
            .map_err(|error| match error {
                SmbConnectionError::UnexpectedStatus {
                    status: 0xc000_000f | 0xc000_0034 | 0xc000_003a,
                    ..
                } => BackendError::NotFound {
                    object: Box::new(object.clone()),
                },
                error => smb_network_error("recursive delete", error),
            })
    }
}

type ReadChunkFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<u8>>> + Send>>;
type CloseFileFuture = Pin<Box<dyn Future<Output = Result<(), SmbConnectionError>> + Send>>;

fn close_smb_file(
    pool: &Arc<SmbPool>,
    native: &SmbNativeSession,
    file: SmbHandle,
) -> CloseFileFuture {
    // Arm before constructing the future: the runtime may drop it unpolled.
    let mut guard = SmbGenerationGuard::new(pool, native.generation);
    let actor = native.actor.clone();
    Box::pin(async move {
        let result = close_guarded(&actor, file).await;
        if result.is_ok() {
            guard.disarm();
        }
        result
    })
}

fn schedule_smb_file_close(pool: &Arc<SmbPool>, native: &SmbNativeSession, file: SmbHandle) {
    let cleanup = close_smb_file(pool, native, file);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(cleanup);
    }
    // Without a runtime, dropping cleanup synchronously invalidates the generation.
}

#[derive(Clone)]
enum NativeSmbReadSource {
    Owned(SmbHandle),
    Pinned(Arc<SmbMoveSourcePin>),
}

struct NativeSmbReadStream {
    native: SmbNativeSession,
    pool: Arc<SmbPool>,
    source: Option<NativeSmbReadSource>,
    next_offset: u64,
    remaining: u64,
    buffer: Vec<u8>,
    buffer_offset: usize,
    read_future: Option<ReadChunkFuture>,
    close_future: Option<CloseFileFuture>,
    failed: bool,
}

impl NativeSmbReadStream {
    fn open(
        pool: Arc<SmbPool>,
        native: SmbNativeSession,
        source: NativeSmbReadSource,
        total_size: u64,
        range: Option<ByteRange>,
        mut initial_data: Vec<u8>,
    ) -> ReadHandle {
        let offset = range.as_ref().map_or(0, |range| range.offset);
        let available = total_size.saturating_sub(offset);
        let length = range
            .as_ref()
            .and_then(|range| range.length)
            .unwrap_or(available)
            .min(available);
        initial_data.truncate(usize::try_from(length).unwrap_or(usize::MAX));
        ReadHandle {
            stream: Box::pin(Self {
                native,
                pool,
                source: Some(source),
                next_offset: offset.saturating_add(initial_data.len() as u64),
                remaining: length - initial_data.len() as u64,
                buffer: initial_data,
                buffer_offset: 0,
                read_future: None,
                close_future: None,
                failed: false,
            }),
            content_length: Some(length),
            content_range: range,
        }
    }

    fn poll_buffer(&mut self, read_buf: &mut ReadBuf<'_>) -> bool {
        if self.buffer_offset >= self.buffer.len() {
            self.buffer.clear();
            self.buffer_offset = 0;
            return false;
        }

        let available = self.buffer.len() - self.buffer_offset;
        let to_copy = available.min(read_buf.remaining());
        read_buf.put_slice(&self.buffer[self.buffer_offset..self.buffer_offset + to_copy]);
        self.buffer_offset += to_copy;
        true
    }

    fn start_next_read(&mut self) {
        let source = self.source.clone().expect("SMB read source before EOF");
        const PIPELINE_DEPTH: usize = 8;
        let mut ranges = Vec::with_capacity(PIPELINE_DEPTH);
        for _ in 0..PIPELINE_DEPTH {
            if self.remaining == 0 {
                break;
            }
            let length = self.remaining.min(u64::from(DEFAULT_READ_CHUNK_LENGTH)) as u32;
            ranges.push(SmbReadRange {
                offset: self.next_offset,
                length,
            });
            self.next_offset = self.next_offset.saturating_add(u64::from(length));
            self.remaining -= u64::from(length);
        }
        let actor = self.native.actor.clone();
        let pool = Arc::clone(&self.pool);
        let generation = self.native.generation;
        self.read_future = Some(Box::pin(async move {
            let pin_file;
            let file = match &source {
                NativeSmbReadSource::Owned(file) => file,
                NativeSmbReadSource::Pinned(pin) => {
                    pin_file = pin.active_file().await.map_err(std::io::Error::other)?;
                    &*pin_file
                }
            };
            // Pipeline failures/cancellation can leave sibling READs in flight.
            // Invalidate before unlocking the pin so neither CLOSE nor SET_INFO
            // can race those requests on a usable generation.
            let mut guard = SmbGenerationGuard::new(&pool, generation);
            let chunks =
                read_file_ranges_pipelined(&actor, file, ranges.iter().copied(), PIPELINE_DEPTH)
                    .await
                    .map_err(std::io::Error::other)?;
            if matches!(source, NativeSmbReadSource::Pinned(_))
                && chunks
                    .iter()
                    .zip(&ranges)
                    .any(|(chunk, range)| chunk.len() != range.length as usize)
            {
                return Err(std::io::Error::other(
                    "SMB pinned read did not return the requested byte count",
                ));
            }
            guard.disarm();
            Ok(chunks.concat())
        }));
    }

    fn start_close(&mut self) {
        if let Some(NativeSmbReadSource::Owned(file)) = self.source.take() {
            self.close_future = Some(close_smb_file(&self.pool, &self.native, file));
        }
    }
}

impl AsyncRead for NativeSmbReadStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        read_buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let stream = self.get_mut();

        loop {
            if read_buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if stream.failed {
                return Poll::Ready(Err(std::io::Error::other("SMB read stream has failed")));
            }
            if stream.poll_buffer(read_buf) {
                return Poll::Ready(Ok(()));
            }

            if let Some(read_future) = stream.read_future.as_mut() {
                match read_future.as_mut().poll(cx) {
                    Poll::Ready(Ok(chunk)) => {
                        stream.read_future = None;
                        stream.buffer = chunk;
                        stream.buffer_offset = 0;
                        continue;
                    }
                    Poll::Ready(Err(error)) => {
                        stream.read_future = None;
                        stream.failed = true;
                        stream.source = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            if stream.remaining > 0 {
                stream.start_next_read();
                continue;
            }

            stream.start_close();
            if let Some(close_future) = stream.close_future.as_mut() {
                match close_future.as_mut().poll(cx) {
                    Poll::Ready(Ok(())) => {
                        stream.close_future = None;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(error)) => {
                        stream.close_future = None;
                        stream.failed = true;
                        return Poll::Ready(Err(std::io::Error::other(error)));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            return Poll::Ready(Ok(()));
        }
    }
}

impl Drop for NativeSmbReadStream {
    fn drop(&mut self) {
        if self.read_future.take().is_none() {
            if let Some(NativeSmbReadSource::Owned(file)) = self.source.take() {
                schedule_smb_file_close(&self.pool, &self.native, file);
            }
        }
    }
}

impl Drop for SmbAdapter {
    fn drop(&mut self) {
        if let Some(task) = self
            .cursor_reaper
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

#[async_trait]
impl BackendAdapter for SmbAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let session = self.pool.session().await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: format!("SMB: {}", session.native.tree.unc_path),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        reject_pinned_path_operation(dir)?;
        if cursor.is_some() {
            // Continuations are generation-bound: never reconnect/restart a page.
            let native = self.native_session().await?;
            let result = self.list_names_native(&native, dir, cursor).await;
            self.finish_mutation(&native, result).await
        } else {
            self.with_read_reconnect(|native| async move {
                self.list_names_native(&native, dir, None).await
            })
            .await
        }
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            let size = pin.active_size().await?;
            return Ok(NativeSmbReadStream::open(
                Arc::clone(&pin.pool),
                pin.native.clone(),
                NativeSmbReadSource::Pinned(Arc::clone(pin)),
                size,
                range,
                Vec::new(),
            ));
        }
        self.with_read_reconnect(|native| {
            let range = range.clone();
            async move { self.read_native(&native, object, range).await }
        })
        .await
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "SMB move source belongs to a different backend",
            });
        }
        if let Some(pin) = self.move_source_pin(source)? {
            pin.active_size().await?;
            return Ok(source.clone());
        }
        let path = smb_relative_path(&source.display_path)?;
        if path.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "pin SMB share root as a move source",
            });
        }
        let native = self.native_session().await?;
        let mut guard = SmbGenerationGuard::new(&self.pool, native.generation);
        let result = open_file_for_move_source(&native.actor, path).await;
        guard.armed = ambiguous_handle_result(&result);
        let file = result.map_err(|error| smb_network_error("open move source pin", error))?;
        let attributes = file.file_attributes;
        let pin = SmbMoveSourcePin {
            key: source.key.clone(),
            native,
            pool: Arc::clone(&self.pool),
            file: tokio::sync::Mutex::new(Some(file)),
        };
        if attributes.contains(Smb2FileAttributes::DIRECTORY)
            || attributes.contains(Smb2FileAttributes::REPARSE_POINT)
        {
            pin.release().await?;
            return Err(BackendError::Unsupported {
                operation: "pin non-regular SMB move source",
            });
        }
        Ok(ObjectRef {
            context: Some(ObjectContext::new(Arc::new(pin))),
            ..source.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let pin = self.require_move_source_pin(source)?;
        let file = pin.active_file().await?;
        let mut guard = SmbGenerationGuard::new(&pin.pool, pin.native.generation);
        let result = mark_for_deletion(&pin.native.actor, &file).await;
        guard.armed = ambiguous_handle_result(&result);
        result.map_err(|error| smb_network_error("mark pinned move source for deletion", error))
    }

    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        self.require_move_source_pin(source)?.release().await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let conflict_result = self
            .native_conflict_display_path(&native, dst, &on_conflict)
            .await;
        let final_display_path = self.finish_mutation(&native, conflict_result).await?;
        let result = self
            .write_bytes_native(
                &native,
                &final_display_path,
                data,
                native_write_disposition(&on_conflict),
            )
            .await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        _content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let conflict_result = self
            .native_conflict_display_path(&native, dst, &on_conflict)
            .await;
        let final_display_path = self.finish_mutation(&native, conflict_result).await?;
        let result = self
            .write_reader_native(
                &native,
                &final_display_path,
                reader,
                native_write_disposition(&on_conflict),
            )
            .await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Copy).into())
    }

    async fn set_mtime(
        &self,
        object: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        reject_pinned_path_operation(object)?;
        let native = self.native_session().await?;
        let path = smb_relative_path(&object.display_path)?;
        let result = set_basic_info(
            &native.actor,
            path,
            Smb2FileBasicInformation {
                // Zero leaves a time unchanged; only the write time is set.
                creation_time: 0,
                last_access_time: 0,
                last_write_time: system_time_to_filetime(mtime)?,
                change_time: 0,
                file_attributes: Smb2FileAttributes(0),
            },
        )
        .await
        .map_err(|error| smb_network_error("set modification time", error));
        self.finish_mutation(&native, result).await
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        reject_pinned_path_operation(parent)?;
        let native = self.native_session().await?;
        let display_path = child_display_path(&parent.display_path, name);
        let smb_path = smb_relative_path(&display_path)?;
        let result = create_directory(&native.actor, smb_path)
            .await
            .map_err(|error| smb_network_error("create directory", error));
        let directory = self.finish_mutation(&native, result).await?;
        let result = close_directory_after_create(&native.actor, directory).await;
        self.finish_mutation(&native, result).await?;
        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(display_path.clone()),
            },
            parent_stable_id: Some(parent.key.stable_id.clone()),
            display_path,
        })
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let result = self.copy_native(&native, src, dst, &options).await;
        self.finish_mutation(&native, result).await?;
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
        let native = self.native_session().await?;
        let result = self.move_native(&native, src, dst, &options).await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Move))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(object)?;
        let native = self.native_session().await?;
        match mode {
            DeleteMode::Trash => {
                return Err(BackendError::Unsupported {
                    operation: "trash on SMB native",
                });
            }
            DeleteMode::Permanent => {
                let result = self.delete_native_recursive(&native, object).await;
                self.finish_mutation(&native, result).await?;
            }
        }
        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn remove_empty_directory(&self, object: &ObjectRef) -> Result<bool, BackendError> {
        reject_pinned_path_operation(object)?;
        let path = smb_relative_path(&object.display_path)?;
        if path.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "delete SMB share root",
            });
        }
        let native = self.native_session().await?;
        // FILE_DISPOSITION_INFORMATION on a directory handle lets the server enforce
        // emptiness. Unlike the adapter's recursive delete, this never visits children.
        let result = match delete(&native.actor, path, true).await {
            Ok(()) => Ok(true),
            Err(SmbConnectionError::UnexpectedStatus { status, .. })
                if SmbNtStatus(status) == SmbNtStatus::DIRECTORY_NOT_EMPTY =>
            {
                Ok(false)
            }
            Err(error) => Err(smb_network_error("remove empty directory", error)),
        };
        self.finish_mutation(&native, result).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(MetadataResult {
                level,
                is_dir: false,
                is_type_known: true,
                size: Some(pin.active_size().await?),
                mtime: None,
                ctime: None,
                content_type: mime_guess::from_path(&object.display_path)
                    .first()
                    .map(|mime| mime.to_string()),
                etag: None,
            });
        }
        self.with_read_reconnect(
            |native| async move { self.stat_native(&native, object, level).await },
        )
        .await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(pin.key.stable_id.clone());
        }
        let _native = self.native_session().await?;
        smb_relative_path(&object.display_path)?;
        Ok(StableId(object.display_path.clone()))
    }

    fn capabilities(&self) -> CapabilitySet {
        smb_capabilities()
    }
}

fn native_write_disposition(resolution: &ConflictResolution) -> Smb2CreateDisposition {
    match resolution {
        ConflictResolution::Overwrite => Smb2CreateDisposition::OverwriteIf,
        ConflictResolution::Fail | ConflictResolution::Skip | ConflictResolution::Rename => {
            Smb2CreateDisposition::Create
        }
    }
}

async fn close_directory_after_create(
    actor: &SmbConnectionActor,
    directory: SmbHandle,
) -> Result<(), BackendError> {
    close(actor, directory)
        .await
        .map(|_| ())
        .map_err(|error| smb_network_error("close created directory", error))
}

fn smb_relative_path(display_path: &str) -> Result<String, BackendError> {
    let components = checked_relative_components(display_path)?;
    Ok(components.join("\\"))
}

fn parent_display_path_and_name(display_path: &str) -> Result<(String, String), BackendError> {
    let components = checked_relative_components(display_path)?;
    let Some((name, parent)) = components.split_last() else {
        return Err(BackendError::Unsupported {
            operation: "stat SMB share root by parent lookup",
        });
    };
    Ok((parent.join("/"), name.clone()))
}

fn checked_relative_components(display_path: &str) -> Result<Vec<String>, BackendError> {
    let normalized = display_path.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(invalid_smb_path(
            display_path,
            "absolute paths are not valid SMB object paths",
        ));
    }

    let mut components = Vec::new();
    for component in normalized.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(invalid_smb_path(
                display_path,
                "parent traversal is not valid in SMB object paths",
            ));
        }
        components.push(component.to_string());
    }
    Ok(components)
}

fn child_display_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn parent_stable_id_for_display_path(display_path: &str) -> Option<StableId> {
    parent_display_path_and_name(display_path)
        .ok()
        .map(|(parent, _)| StableId(parent))
}

fn native_conflict_name(display_path: &str, attempt: u32) -> Result<String, BackendError> {
    let (parent, name) = parent_display_path_and_name(display_path)?;
    let (stem, extension) = split_extension(&name);
    Ok(child_display_path(
        &parent,
        &format!("{stem} ({attempt}){extension}"),
    ))
}

fn split_extension(name: &str) -> (&str, &str) {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return (name, "");
    };
    if stem.is_empty() {
        (name, "")
    } else {
        (stem, extension_with_dot(name, extension))
    }
}

fn extension_with_dot<'a>(name: &'a str, extension: &str) -> &'a str {
    &name[name.len() - extension.len() - 1..]
}

fn filetime_to_system_time(filetime: u64) -> Option<SystemTime> {
    const FILETIME_UNIX_EPOCH_OFFSET_TICKS: u64 = 116_444_736_000_000_000;
    const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;

    if filetime == 0 {
        return None;
    }
    let unix_ticks = filetime.checked_sub(FILETIME_UNIX_EPOCH_OFFSET_TICKS)?;
    let seconds = unix_ticks / FILETIME_TICKS_PER_SECOND;
    let nanos = ((unix_ticks % FILETIME_TICKS_PER_SECOND) * 100) as u32;
    Some(UNIX_EPOCH + Duration::new(seconds, nanos))
}

fn system_time_to_filetime(time: SystemTime) -> Result<u64, BackendError> {
    const FILETIME_UNIX_EPOCH_OFFSET_TICKS: u64 = 116_444_736_000_000_000;
    const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;

    let duration = time.duration_since(UNIX_EPOCH).map_err(|error| {
        BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("SMB FILETIME cannot represent time before UNIX epoch: {error}"),
        )))
    })?;
    let ticks_from_seconds = duration
        .as_secs()
        .checked_mul(FILETIME_TICKS_PER_SECOND)
        .ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SMB FILETIME seconds overflowed",
            )))
        })?;
    ticks_from_seconds
        .checked_add(u64::from(duration.subsec_nanos() / 100))
        .and_then(|ticks| ticks.checked_add(FILETIME_UNIX_EPOCH_OFFSET_TICKS))
        .ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SMB FILETIME overflowed",
            )))
        })
}

fn invalid_smb_path(display_path: &str, reason: &'static str) -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("invalid SMB object path '{display_path}': {reason}"),
    )))
}

fn ambiguous_handle_result<T>(result: &Result<T, SmbConnectionError>) -> bool {
    !matches!(
        result,
        Ok(_) | Err(SmbConnectionError::UnexpectedStatus { .. })
    )
}

fn smb_network_error(operation: &'static str, error: SmbConnectionError) -> BackendError {
    if matches!(
        &error,
        SmbConnectionError::UnexpectedStatus { .. }
            | SmbConnectionError::UnexpectedQueryDirectoryStatus { .. }
            | SmbConnectionError::UnexpectedFsctlStatus { .. }
            | SmbConnectionError::ShortWrite { .. }
            | SmbConnectionError::Protocol(
                SmbClientError::InvalidDeletePath | SmbClientError::UnsafeDeleteAncestor
            )
    ) {
        return BackendError::Internal(Box::new(std::io::Error::other(format!(
            "SMB native {operation} failed: {error}"
        ))));
    }
    // The shell selects a timeout-specific message from this flag, so a
    // request deadline or a socket timeout must not read as a generic failure.
    let is_timeout = match &error {
        SmbConnectionError::RequestTimedOut { .. } => true,
        SmbConnectionError::Transport(SmbTransportError::Io(error)) => {
            error.kind() == std::io::ErrorKind::TimedOut
        }
        _ => false,
    };
    BackendError::Network(NetworkErrorDetail {
        message: format!("SMB native {operation} failed: {error}"),
        is_timeout,
    })
}

fn smb_list_directory_error(
    error: SmbConnectionError,
    dialect: iris_smb_client::Smb2Dialect,
    max_transact_size: u32,
) -> BackendError {
    match error {
        SmbConnectionError::UnexpectedQueryDirectoryStatus {
            status,
            message_id,
            file_information_class,
            flags,
            file_index,
            file_id_persistent,
            file_id_volatile,
            file_name_bytes,
            output_buffer_length,
            request_credit_charge,
            response_credits_granted,
        } => BackendError::Internal(Box::new(std::io::Error::other(format!(
            "SMB native list directory failed: SMB QueryDirectory returned status \
             0x{status:08x} (dialect={dialect:?}, max_transact_size={max_transact_size}, \
             message_id={message_id}, class=0x{file_information_class:02x}, flags=0x{flags:02x}, \
             file_index={file_index}, file_id_persistent=0x{file_id_persistent:016x}, \
             file_id_volatile=0x{file_id_volatile:016x}, file_name_bytes={file_name_bytes}, \
             output_buffer_length={output_buffer_length}, request_credit_charge={request_credit_charge}, \
             response_credits_granted={response_credits_granted})"
        )))),
        error => smb_network_error("list directory", error),
    }
}

#[cfg(test)]
mod tests;
