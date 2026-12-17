use crate::i18n::tr;
use crate::messages::{DirectoryMessage, Message, PaneMessage};
use crate::runtime::{app_runtime, BackendErrorGuidance, StorageCategory};
use crate::state::{AppState, DirectoryTarget, PaneLoadState, StorageUsage};
use crate::update::preview::clear_preview_state;
use crate::update::thumbnail::clear_thumbnail_cache;
use iced::futures::SinkExt;
use iced::stream;
use iced::Task;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::metadata::MetadataLevel;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DIRECTORY_HEAD_LIMIT: usize = 100;
const DIRECTORY_BATCH_LIMIT: usize = 500;
const PROJECTION_BATCH_LIMIT: usize = 2_000;
const PROJECTION_BATCH_DELAY: Duration = Duration::from_millis(16);

/// Accumulates streamed rows before publishing a new full UI projection.
/// Initial results remain immediate; later rows flush at a frame-sized interval
/// or a bounded batch size, whichever comes first.
pub(super) struct ProjectionBatch {
    entries: Vec<ListEntry>,
    started_at: Option<tokio::time::Instant>,
}

impl Default for ProjectionBatch {
    fn default() -> Self {
        Self {
            entries: Vec::with_capacity(PROJECTION_BATCH_LIMIT),
            started_at: None,
        }
    }
}

impl ProjectionBatch {
    pub(super) fn push(&mut self, entry: ListEntry) {
        if self.entries.is_empty() {
            self.started_at = Some(tokio::time::Instant::now());
        }
        self.entries.push(entry);
    }

    pub(super) fn extend(&mut self, entries: Vec<ListEntry>) {
        if entries.is_empty() {
            return;
        }
        if self.entries.is_empty() {
            self.started_at = Some(tokio::time::Instant::now());
        }
        self.entries.extend(entries);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.started_at
            .map(|started_at| started_at + PROJECTION_BATCH_DELAY)
    }

    pub(super) fn is_due(&self) -> bool {
        self.entries.len() >= PROJECTION_BATCH_LIMIT
            || self
                .deadline()
                .is_some_and(|deadline| deadline <= tokio::time::Instant::now())
    }

    pub(super) fn take(&mut self) -> Vec<ListEntry> {
        self.started_at = None;
        std::mem::replace(
            &mut self.entries,
            Vec::with_capacity(PROJECTION_BATCH_LIMIT),
        )
    }
}

async fn send_directory_batch(
    output: &mut iced::futures::channel::mpsc::Sender<Message>,
    pane_idx: usize,
    target: &DirectoryTarget,
    request: &Arc<()>,
    entries: Vec<ListEntry>,
) -> bool {
    output
        .send(Message::Pane(
            pane_idx,
            PaneMessage::DirectoryBatchLoaded {
                target: target.clone(),
                request: request.clone(),
                entries,
                done: false,
            },
        ))
        .await
        .is_ok()
}

type DirectorySignatureRow = (
    String,
    String,
    String,
    MetadataLevel,
    Option<u64>,
    Option<SystemTime>,
);

pub fn reset_directory_state(state: &mut AppState) {
    reset_pane_directory_state(state, 0);
    clear_thumbnail_cache(state);
    clear_preview_state(state);
    state.thumbnail_generation_queue.clear();
    state.thumbnail_generation_queued.clear();
    state.thumbnail_generation_requests.clear();
}

pub fn reset_pane_directory_state(state: &mut AppState, pane_idx: usize) {
    let pane = state.pane_mut(pane_idx);
    pane.remote_path_request = None;
    pane.directory_load_request = None;
    pane.clear_entries();
    pane.metadata_hydration_inflight.clear();
    pane.selected_indices.clear();
    pane.selection_anchor_key = None;
    pane.focused_index = None;
    pane.last_click_index = None;
    pane.last_click_at = None;
    pane.stop_recursive_filter();
    pane.load_state = PaneLoadState::Idle;
    pane.set_filter_query(String::new());
}

pub fn directory_signature(entries: &[ListEntry]) -> Vec<DirectorySignatureRow> {
    let mut signature: Vec<DirectorySignatureRow> = entries
        .iter()
        .map(|entry| {
            (
                entry.object_ref.display_path.clone(),
                entry.object_ref.key.backend_id.0.clone(),
                entry.object_ref.key.stable_id.0.clone(),
                entry.metadata_level,
                entry.size,
                entry.mtime,
            )
        })
        .collect();
    signature.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    signature
}

/// The path a pane shows for `path`: `.` and `..` resolved lexically.
///
/// No file system access: this runs on the UI thread, and a dead network mount would block
/// `canonicalize` indefinitely. Symlinked folders keep the path they were opened through, so
/// Up returns to where the user came from.
pub fn pane_display_path(path: String) -> String {
    if app_runtime().is_virtual_display_path(&path) {
        path
    } else {
        iris_path_service::normalize_local_path(std::path::Path::new(&path))
    }
}

pub fn navigate_to_path(state: &mut AppState, path: String) -> Task<Message> {
    navigate_pane_to_path(state, 0, path)
}

pub(crate) fn navigate_pane_to_path(
    state: &mut AppState,
    pane_idx: usize,
    path: String,
) -> Task<Message> {
    navigate_to_target(state, pane_idx, pane_display_path(path).into())
}

pub(crate) fn navigate_to_target(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
) -> Task<Message> {
    state.pane_mut(pane_idx).push_to_history(target.clone());
    load_history_target(state, pane_idx, target)
}

pub(crate) fn load_history_target(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
) -> Task<Message> {
    if pane_idx == 0 {
        reset_directory_state(state);
    } else {
        reset_pane_directory_state(state, pane_idx);
    }
    let pane = state.pane_mut(pane_idx);
    pane.set_directory_target(target);
    pane.scroll_y = 0.0;
    load_current_directory(state, pane_idx)
}

pub(crate) fn load_current_directory(state: &mut AppState, pane_idx: usize) -> Task<Message> {
    let pane = state.pane_mut(pane_idx);
    let target = pane.directory_target();
    if target.display_path().is_empty() {
        return Task::none();
    }
    pane.load_state = PaneLoadState::LoadingInitial;
    let request = Arc::new(());
    pane.directory_load_request = Some(request.clone());
    let runtime = app_runtime();
    pane.breadcrumb_segments = runtime.breadcrumbs_for_directory(&target);
    if let DirectoryTarget::Path(path) = &target {
        if runtime.is_virtual_display_path(path) {
            let remote_request = Arc::new(());
            pane.remote_path_request = Some(remote_request.clone());
            let path = path.clone();
            let guidance = runtime.backend_error_guidance();
            return Task::perform(
                async move {
                    runtime
                        .resolve_typed_remote_directory(&path, &guidance)
                        .await
                },
                move |result| {
                    Message::Pane(
                        pane_idx,
                        PaneMessage::RemotePathResolved {
                            target,
                            request: remote_request,
                            result,
                        },
                    )
                },
            );
        }
    }
    load_pane_directory(pane_idx, target, state.show_hidden_files, request)
}

struct FolderOpenGuidance {
    not_found: String,
    permission: String,
    not_a_folder: String,
}

impl FolderOpenGuidance {
    fn localized() -> Self {
        Self {
            not_found: tr("folder-error-not-found"),
            permission: tr("folder-error-permission"),
            not_a_folder: tr("folder-error-not-a-folder"),
        }
    }
}

pub(crate) fn read_directory_task(
    target: DirectoryTarget,
    show_hidden: bool,
) -> impl std::future::Future<Output = Result<Vec<ListEntry>, String>> + Send + 'static {
    let guidance = FolderOpenGuidance::localized();
    let backend_guidance = app_runtime().backend_error_guidance();
    async move { read_directory_with_guidance(&target, show_hidden, &guidance, &backend_guidance).await }
}

async fn read_directory_with_guidance(
    target: &DirectoryTarget,
    show_hidden: bool,
    guidance: &FolderOpenGuidance,
    backend_guidance: &BackendErrorGuidance,
) -> Result<Vec<ListEntry>, String> {
    if let DirectoryTarget::Object(object) = target {
        return app_runtime()
            .read_directory_object(object, show_hidden, None, backend_guidance)
            .await;
    }

    let path = PathBuf::from(target.display_path());
    let mut rd = tokio::fs::read_dir(&path)
        .await
        .map_err(|error| folder_open_error(&error, guidance))?;

    let mut entries = Vec::new();
    let backend_id = app_runtime().backend_id_for_path(&path);
    let parent_stable_id = app_runtime().stable_id_for_path(&path);
    let mut snapshot_write =
        app_runtime().begin_directory_snapshot_for_path(path.to_string_lossy().as_ref());
    let mut snapshot_batch = Vec::with_capacity(DIRECTORY_BATCH_LIMIT);
    while let Some(de) = rd.next_entry().await.map_err(|e| e.to_string())? {
        let name = de.file_name().to_string_lossy().to_string();
        let hidden = name.starts_with('.');
        let entry = build_local_l0_entry_safe(de, name, &backend_id, &parent_stable_id).await;
        snapshot_batch.push(entry.clone());
        if snapshot_batch.len() >= DIRECTORY_BATCH_LIMIT {
            if snapshot_write.as_ref().is_some_and(|write| {
                !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
            }) {
                snapshot_write = None;
            }
            snapshot_batch.clear();
        }
        if !show_hidden && hidden {
            continue;
        }

        entries.push(entry);
    }

    if !snapshot_batch.is_empty()
        && snapshot_write.as_ref().is_some_and(|write| {
            !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
        })
    {
        snapshot_write = None;
    }
    if let Some(write) = snapshot_write {
        let _ = app_runtime().complete_directory_snapshot(write);
    }

    Ok(entries)
}

/// What the pane shows when a local folder cannot be listed. The pane already shows the path,
/// so the common causes get a plain sentence; anything else keeps the OS message.
fn folder_open_error(error: &std::io::Error, guidance: &FolderOpenGuidance) -> String {
    tracing::debug!("failed to open folder: {error}");
    match error.kind() {
        std::io::ErrorKind::NotFound => guidance.not_found.clone(),
        std::io::ErrorKind::PermissionDenied => guidance.permission.clone(),
        std::io::ErrorKind::NotADirectory => guidance.not_a_folder.clone(),
        _ => error.to_string(),
    }
}

async fn build_local_l0_entry_safe(
    entry: tokio::fs::DirEntry,
    name: String,
    backend_id: &BackendId,
    parent_stable_id: &StableId,
) -> ListEntry {
    let path = entry.path();
    let display_path = path.to_string_lossy().to_string();
    let stable_id = StableId(iris_platform_integration::staging::encode_path(&path));
    let object_ref = ObjectRef {
        context: None,
        local_path_is_lossy: path.to_str().is_none(),
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id,
        },
        parent_stable_id: Some(parent_stable_id.clone()),
        display_path,
    };
    match entry.file_type().await {
        Ok(file_type) => ListEntry {
            is_symlink: file_type.is_symlink(),
            ..ListEntry::new(object_ref, name, file_type.is_dir())
        },
        Err(_) => ListEntry {
            is_inaccessible: true,
            ..ListEntry::new(object_ref, name, false)
        },
    }
}

fn load_pane_directory(
    pane_idx: usize,
    target: DirectoryTarget,
    show_hidden: bool,
    request: Arc<()>,
) -> Task<Message> {
    let folder_open_guidance = FolderOpenGuidance::localized();
    let backend_guidance = app_runtime().backend_error_guidance();
    Task::run(
        stream::channel::<Message>(
            2,
            move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
                let runtime = app_runtime();
                let path = target.display_path();
                let (cached_entries, recent_complete_snapshot) = match &target {
                    DirectoryTarget::Object(object) => (
                        runtime.cached_entries_for_object(object, show_hidden),
                        runtime.has_recent_complete_directory_snapshot_for_object(object),
                    ),
                    DirectoryTarget::Path(path) => {
                        (runtime.cached_directory_entries(path, show_hidden), false)
                    }
                };
                if !recent_complete_snapshot
                    && !cached_entries.is_empty()
                    && output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::DirectoryHeadLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries: cached_entries.clone(),
                            },
                        ))
                        .await
                        .is_err()
                {
                    return;
                }

                if let DirectoryTarget::Object(object) = &target {
                    if recent_complete_snapshot {
                        let _ = output
                            .send(directory_result_message(
                                pane_idx,
                                target,
                                request,
                                Ok(cached_entries),
                            ))
                            .await;
                        return;
                    }

                    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
                    let object = object.as_ref().clone();
                    let listing = tokio::spawn(async move {
                        runtime
                            .stream_directory_object(
                                &object,
                                show_hidden,
                                &backend_guidance,
                                sender,
                                DIRECTORY_HEAD_LIMIT,
                                DIRECTORY_BATCH_LIMIT,
                            )
                            .await
                    });
                    let mut head_sent = false;
                    let mut pending = ProjectionBatch::default();
                    loop {
                        let deadline = pending.deadline();
                        let entries = tokio::select! {
                            entries = receiver.recv() => match entries {
                                Some(entries) => entries,
                                None => break,
                            },
                            _ = tokio::time::sleep_until(
                                deadline.unwrap_or_else(tokio::time::Instant::now)
                            ), if deadline.is_some() => {
                                if !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                ).await {
                                    listing.abort();
                                    return;
                                }
                                continue;
                            }
                        };
                        if head_sent {
                            pending.extend(entries);
                            if pending.is_due()
                                && !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                )
                                .await
                            {
                                listing.abort();
                                return;
                            }
                            continue;
                        }
                        head_sent = true;
                        if output
                            .send(Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryHeadLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                },
                            ))
                            .await
                            .is_err()
                        {
                            listing.abort();
                            return;
                        }
                    }

                    if !pending.is_empty()
                        && !send_directory_batch(
                            &mut output,
                            pane_idx,
                            &target,
                            &request,
                            pending.take(),
                        )
                        .await
                    {
                        listing.abort();
                        return;
                    }
                    let result = listing.await.unwrap_or_else(|error| Err(error.to_string()));
                    match result {
                        Ok(()) => {
                            if !head_sent
                                && output
                                    .send(Message::Pane(
                                        pane_idx,
                                        PaneMessage::DirectoryHeadLoaded {
                                            target: target.clone(),
                                            request: request.clone(),
                                            entries: Vec::new(),
                                        },
                                    ))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryBatchLoaded {
                                        target,
                                        request,
                                        entries: Vec::new(),
                                        done: true,
                                    },
                                ))
                                .await;
                        }
                        Err(error) => {
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryLoadFailed {
                                        target,
                                        request,
                                        error,
                                        preserve_entries: head_sent,
                                    },
                                ))
                                .await;
                        }
                    }
                    return;
                }

                let local_path = PathBuf::from(path);
                let mut rd = match tokio::fs::read_dir(&local_path).await {
                    Ok(rd) => rd,
                    Err(error) => {
                        let message = folder_open_error(&error, &folder_open_guidance);
                        let _ = output
                            .send(Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryLoadFailed {
                                    target: target.clone(),
                                    request: request.clone(),
                                    error: message,
                                    preserve_entries: false,
                                },
                            ))
                            .await;
                        return;
                    }
                };

                let backend_id = app_runtime().backend_id_for_path(&local_path);
                let parent_stable_id = app_runtime().stable_id_for_path(&local_path);
                let mut snapshot_write = app_runtime().begin_directory_snapshot_for_path(path);
                let mut snapshot_batch = Vec::with_capacity(DIRECTORY_BATCH_LIMIT);
                let mut batch = Vec::with_capacity(DIRECTORY_HEAD_LIMIT);
                let mut pending = ProjectionBatch::default();
                let mut head_sent = false;
                loop {
                    let deadline = pending.deadline();
                    let next_entry = tokio::select! {
                        entry = rd.next_entry() => entry,
                        _ = tokio::time::sleep_until(
                            deadline.unwrap_or_else(tokio::time::Instant::now)
                        ), if deadline.is_some() => {
                            if !send_directory_batch(
                                &mut output,
                                pane_idx,
                                &target,
                                &request,
                                pending.take(),
                            ).await {
                                return;
                            }
                            continue;
                        }
                    };
                    let entry = match next_entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            if !pending.is_empty()
                                && !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                )
                                .await
                            {
                                return;
                            }
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryLoadFailed {
                                        target: target.clone(),
                                        request: request.clone(),
                                        error: error.to_string(),
                                        preserve_entries: head_sent,
                                    },
                                ))
                                .await;
                            return;
                        }
                    };
                    let Some(de) = entry else {
                        break;
                    };

                    let name = de.file_name().to_string_lossy().to_string();
                    let hidden = name.starts_with('.');
                    let entry =
                        build_local_l0_entry_safe(de, name, &backend_id, &parent_stable_id).await;
                    snapshot_batch.push(entry.clone());
                    if snapshot_batch.len() >= DIRECTORY_BATCH_LIMIT {
                        if snapshot_write.as_ref().is_some_and(|write| {
                            !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
                        }) {
                            snapshot_write = None;
                        }
                        snapshot_batch.clear();
                    }
                    if !show_hidden && hidden {
                        continue;
                    }

                    if head_sent {
                        pending.push(entry);
                        if pending.is_due()
                            && !send_directory_batch(
                                &mut output,
                                pane_idx,
                                &target,
                                &request,
                                pending.take(),
                            )
                            .await
                        {
                            return;
                        }
                    } else {
                        batch.push(entry);
                        if batch.len() >= DIRECTORY_HEAD_LIMIT {
                            head_sent = true;
                            let entries = std::mem::take(&mut batch);
                            if output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryHeadLoaded {
                                        target: target.clone(),
                                        request: request.clone(),
                                        entries,
                                    },
                                ))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }

                if !snapshot_batch.is_empty()
                    && snapshot_write.as_ref().is_some_and(|write| {
                        !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
                    })
                {
                    snapshot_write = None;
                }
                if let Some(write) = snapshot_write {
                    let _ = app_runtime().complete_directory_snapshot(write);
                }

                if !head_sent {
                    if output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::DirectoryHeadLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries: std::mem::take(&mut batch),
                            },
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                } else if !pending.is_empty()
                    && !send_directory_batch(
                        &mut output,
                        pane_idx,
                        &target,
                        &request,
                        pending.take(),
                    )
                    .await
                {
                    return;
                }

                let _ = output
                    .send(Message::Pane(
                        pane_idx,
                        PaneMessage::DirectoryBatchLoaded {
                            target,
                            request,
                            entries: Vec::new(),
                            done: true,
                        },
                    ))
                    .await;
            },
        ),
        |message| message,
    )
}

fn directory_result_message(
    pane_idx: usize,
    target: DirectoryTarget,
    request: Arc<()>,
    result: Result<Vec<ListEntry>, String>,
) -> Message {
    match result {
        Ok(entries) if pane_idx == 0 => DirectoryMessage::Polled {
            target,
            request: Some(request),
            entries,
        }
        .into(),
        Ok(entries) => Message::Pane(
            pane_idx,
            PaneMessage::DirectoryLoaded {
                target,
                request,
                entries,
            },
        ),
        Err(error) => Message::Pane(
            pane_idx,
            PaneMessage::DirectoryLoadFailed {
                target,
                request,
                error,
                preserve_entries: pane_idx == 0,
            },
        ),
    }
}

pub(crate) fn refresh_directory_task(state: &mut AppState, pane_idx: usize) -> Task<Message> {
    let target = state.pane(pane_idx).directory_target();
    // A failed virtual path has no exact object yet. Retry resolution (including the
    // ambiguity check) instead of sending its display path to the native loader.
    if matches!(&target, DirectoryTarget::Path(path) if app_runtime().is_virtual_display_path(path))
    {
        return load_current_directory(state, pane_idx);
    }
    let request = Arc::new(());
    state.pane_mut(pane_idx).directory_load_request = Some(request.clone());
    let show_hidden = state.show_hidden_files;
    let runtime = app_runtime();
    let backend_guidance = runtime.backend_error_guidance();
    let read_target = target.clone();
    let read_task = async move {
        match read_target {
            DirectoryTarget::Object(object) => {
                runtime
                    .refresh_directory_object(&object, show_hidden, &backend_guidance)
                    .await
            }
            DirectoryTarget::Path(path) => {
                read_directory_task(DirectoryTarget::Path(path), show_hidden).await
            }
        }
    };
    Task::perform(read_task, move |result| {
        directory_result_message(pane_idx, target, request, result)
    })
}

/// Disk usage per category of the directories the app manages.
pub async fn calculate_storage_usage() -> StorageUsage {
    let dirs = app_runtime().storage_directories();
    tokio::task::spawn_blocking(move || {
        let mut usage = StorageUsage::default();
        for (category, dir) in &dirs {
            if dir.exists() {
                let size = match category {
                    StorageCategory::Quarantine => corrupt_size_recursive(dir),
                    _ => dir_size_recursive(dir),
                };
                match category {
                    StorageCategory::Thumbnail => {
                        usage.thumbnail_bytes = usage.thumbnail_bytes.saturating_add(size);
                    }
                    StorageCategory::Index => {
                        usage.index_bytes = usage.index_bytes.saturating_add(size);
                    }
                    StorageCategory::Tile => {
                        usage.tile_bytes = usage.tile_bytes.saturating_add(size);
                    }
                    StorageCategory::Log => {
                        usage.log_bytes = usage.log_bytes.saturating_add(size);
                    }
                    StorageCategory::Quarantine => {
                        usage.quarantined_bytes = usage.quarantined_bytes.saturating_add(size);
                    }
                }
            }
        }
        usage
    })
    .await
    .unwrap_or_default()
}

fn dir_size_recursive(path: &Path) -> u64 {
    let mut size = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let meta = entry.metadata();
            if let Ok(meta) = meta {
                if meta.is_dir() {
                    size += dir_size_recursive(&entry.path());
                } else {
                    size += meta.len();
                }
            }
        }
    }
    size
}

fn corrupt_size_recursive(path: &Path) -> u64 {
    let mut size = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let meta = entry.metadata();
            if let Ok(meta) = meta {
                if meta.is_dir() {
                    size += corrupt_size_recursive(&entry.path());
                } else if entry.file_name().to_string_lossy().contains(".corrupt-") {
                    size += meta.len();
                }
            }
        }
    }
    size
}

pub async fn clear_disk_cache() -> Result<(), String> {
    let dirs = app_runtime().cache_directories();
    tokio::task::spawn_blocking(move || {
        clear_disk_cache_dirs(&dirs).map_err(|error| error.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn clear_disk_cache_dirs(dirs: &[PathBuf]) -> std::io::Result<()> {
    for dir in dirs {
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

pub fn is_compact_layout(state: &AppState) -> bool {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(state.active_pane)
        .width
        < 720.0
}

pub fn is_ultra_compact_layout(state: &AppState) -> bool {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(state.active_pane)
        .width
        < 420.0
}

pub fn pane_available_width(state: &AppState, pane_idx: usize) -> f32 {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(pane_idx)
        .content_width
}

pub fn grid_items_per_row_for_pane(state: &AppState, pane_idx: usize) -> usize {
    use crate::views::theme;
    let available = pane_available_width(state, pane_idx);
    let cell_with_spacing = theme::GRID_CELL_WIDTH + 8.0 + 4.0;
    let per_row = ((available + 4.0) / cell_with_spacing).floor() as usize;
    per_row.clamp(2, 20)
}

pub fn pane_under_cursor(state: &AppState, position: iced::Point) -> usize {
    if !state.dual_pane_enabled {
        return 0;
    }
    let layout = crate::app::resolved_layout::ResolvedLayout::resolve(state);
    let divider_x = layout.main_left + layout.pane(0).width;

    if position.x < divider_x {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_signature_distinguishes_backend_identity_for_duplicate_paths() {
        let entry = |backend_id: &str| {
            ListEntry::new(
                ObjectRef {
                    key: ObjectKey {
                        backend_id: BackendId(backend_id.to_string()),
                        stable_id: StableId("same-id".to_string()),
                    },
                    parent_stable_id: None,
                    display_path: "remote:/same-name".to_string(),
                    context: None,
                    local_path_is_lossy: false,
                },
                "same-name".to_string(),
                true,
            )
        };

        let left = vec![entry("remote:first"), entry("remote:second")];
        let reversed = vec![entry("remote:second"), entry("remote:first")];

        assert_eq!(directory_signature(&left), directory_signature(&reversed));
        assert_ne!(
            directory_signature(&left[..1]),
            directory_signature(&reversed[..1])
        );
    }

    #[tokio::test]
    async fn missing_folder_reports_a_plain_message() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("gone");

        let error = read_directory_task(missing.to_string_lossy().into_owned().into(), false)
            .await
            .expect_err("missing folder");

        assert_eq!(error, tr("folder-error-not-found"));
    }

    #[test]
    fn folder_open_guidance_uses_captured_ui_locale_on_worker() {
        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let guidance = FolderOpenGuidance::localized();
            let cases = [
                (std::io::ErrorKind::NotFound, tr("folder-error-not-found")),
                (
                    std::io::ErrorKind::PermissionDenied,
                    tr("folder-error-permission"),
                ),
                (
                    std::io::ErrorKind::NotADirectory,
                    tr("folder-error-not-a-folder"),
                ),
            ];
            std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                for (kind, expected) in cases {
                    assert_ne!(
                        expected,
                        tr(match kind {
                            std::io::ErrorKind::NotFound => "folder-error-not-found",
                            std::io::ErrorKind::PermissionDenied => "folder-error-permission",
                            std::io::ErrorKind::NotADirectory => "folder-error-not-a-folder",
                            _ => unreachable!(),
                        })
                    );
                    let error = std::io::Error::from(kind);
                    assert_eq!(folder_open_error(&error, &guidance), expected);
                }
                let error = std::io::Error::other("raw OS failure");
                assert_eq!(folder_open_error(&error, &guidance), "raw OS failure");
            })
            .join()
            .unwrap();
        }
        crate::i18n::initialize(None);
    }

    #[test]
    fn read_directory_task_captures_locale_before_worker_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("gone");

        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let expected = tr("folder-error-not-found");
            let future = read_directory_task(missing.to_string_lossy().into_owned().into(), false);
            let error = std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("worker runtime")
                    .block_on(future)
                    .expect_err("missing folder")
            })
            .join()
            .expect("worker");
            assert_eq!(error, expected);
        }
        crate::i18n::initialize(None);
    }

    #[cfg(unix)]
    #[test]
    fn pane_paths_resolve_dot_segments_but_keep_symlinked_folders() {
        let temp = tempfile::tempdir().expect("tempdir");
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("create real");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("create link");

        let through_link = link.join("sub").join("..");
        assert_eq!(
            pane_display_path(through_link.to_string_lossy().into_owned()),
            link.to_string_lossy()
        );
        // Nothing is read from disk: a path that does not exist normalizes the same way.
        assert_eq!(
            pane_display_path("/no/such/./dir/../folder".to_string()),
            "/no/such/folder"
        );
    }

    #[tokio::test]
    async fn read_directory_snapshots_hidden_entries_independently_of_current_filter() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("visible.txt"), b"visible").expect("visible file");
        std::fs::write(temp.path().join(".hidden.txt"), b"hidden").expect("hidden file");
        let root = temp.path().to_string_lossy().to_string();

        let visible = read_directory_task(root.clone().into(), false)
            .await
            .expect("read directory");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");

        let cached = app_runtime().cached_directory_entries(&root, true);
        assert_eq!(cached.len(), 2);
        assert!(cached.iter().any(|entry| entry.name == ".hidden.txt"));
    }

    #[tokio::test]
    async fn read_directory_keeps_all_entries_across_progressive_batch_boundaries() {
        let temp = tempfile::tempdir().expect("tempdir");
        for index in 0..500 {
            std::fs::File::create(temp.path().join(format!("file-{index:03}.txt")))
                .expect("create fixture");
        }
        let cjk_name = "\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{9577}\u{3044}\
                        \u{30d5}\u{30a1}\u{30a4}\u{30eb}\u{540d}.txt";
        std::fs::File::create(temp.path().join(cjk_name)).expect("create CJK fixture");

        let entries = read_directory_task(temp.path().to_string_lossy().into_owned().into(), false)
            .await
            .expect("read directory");

        assert_eq!(entries.len(), 501);
        assert!(entries.iter().any(|entry| entry.name == cjk_name));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_l0_entry_does_not_stat_symlink_target_kind() {
        let temp = tempfile::tempdir().expect("tempdir");
        tokio::fs::create_dir(temp.path().join("target-dir"))
            .await
            .expect("target dir");
        std::os::unix::fs::symlink("target-dir", temp.path().join("link-to-dir")).expect("symlink");

        let mut read_dir = tokio::fs::read_dir(temp.path()).await.expect("read dir");
        let mut symlink_entry = None;
        while let Some(entry) = read_dir.next_entry().await.expect("next entry") {
            if entry.file_name().to_string_lossy() == "link-to-dir" {
                symlink_entry = Some(entry);
                break;
            }
        }

        let entry = build_local_l0_entry_safe(
            symlink_entry.expect("symlink entry"),
            "link-to-dir".to_string(),
            &BackendId("local".to_string()),
            &StableId("parent".to_string()),
        )
        .await;

        assert!(entry.is_symlink);
        assert!(!entry.is_dir);
        assert_eq!(entry.metadata_level, MetadataLevel::L0);
        assert!(entry.metadata_pending());
    }

    #[test]
    fn clear_disk_cache_dirs_removes_all_cache_categories_and_recreates_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let thumbnail_dir = temp.path().join("thumbnails");
        let index_dir = temp.path().join("index");
        let tile_dir = temp.path().join("tiles");
        std::fs::create_dir_all(&thumbnail_dir).expect("thumbnail dir");
        std::fs::create_dir_all(&index_dir).expect("index dir");
        std::fs::create_dir_all(&tile_dir).expect("tile dir");
        std::fs::write(thumbnail_dir.join("thumb.bin"), b"thumb").expect("thumb");
        std::fs::write(index_dir.join("root.idx"), b"index").expect("index");
        std::fs::write(tile_dir.join("8-227-100.png"), b"tile").expect("tile");

        clear_disk_cache_dirs(&[thumbnail_dir.clone(), index_dir.clone(), tile_dir.clone()])
            .expect("clear cache dirs");

        for dir in [thumbnail_dir, index_dir, tile_dir] {
            assert!(dir.is_dir());
            assert_eq!(
                std::fs::read_dir(&dir).expect("read dir").count(),
                0,
                "{} should be empty",
                dir.display()
            );
        }
    }
}
