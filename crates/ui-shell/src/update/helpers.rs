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
use iris_core_domain::types::metadata::{MediaMetadata, MetadataLevel};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_search::bloom::BloomSignature;
use iris_search::filter::{facets_for_records, verify_content_match, FilterModel, GpsFilter};
use iris_search::reconcile::reconcile_segment;
use iris_search::segment::{IndexedKind, Segment, SegmentRecord};
use iris_search::stream::{filter_segment_incremental, FilterEvent};
use iris_search::walker::{walk_local, WalkOptions};
use iris_thumb_preview::pdf_text::PdfTextLimits;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const DIRECTORY_HEAD_LIMIT: usize = 100;
const DIRECTORY_BATCH_LIMIT: usize = 500;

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

pub(crate) struct RecursiveFilterRequest {
    pub(crate) pane_idx: usize,
    pub(crate) run_id: u64,
    pub(crate) path: String,
    pub(crate) show_hidden: bool,
    pub(crate) model: FilterModel,
    pub(crate) cancellation_token: CancellationToken,
    pub(crate) collect_gps_points: bool,
    pub(crate) pdf_limits: PdfTextLimits,
}

pub(crate) fn recursive_filter_task(request: RecursiveFilterRequest) -> Task<Message> {
    let RecursiveFilterRequest {
        pane_idx,
        run_id,
        path,
        show_hidden,
        model,
        cancellation_token,
        collect_gps_points,
        pdf_limits,
    } = request;
    // Capture on the UI caller thread: workers have their own thread-local locale.
    let pdf_scan_labels = PdfScanLabels::localized();
    Task::run(
        stream::channel::<Message>(
            16,
            move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
                let root = PathBuf::from(&path);
                let index_cache_path = app_runtime().filter_index_cache_path(&root, show_hidden);
                let walk_token = cancellation_token.clone();
                let walk_root = root.clone();
                let walk_result = tokio::task::spawn_blocking(move || {
                    walk_local(
                        &walk_root,
                        &WalkOptions {
                            recursive: true,
                            include_hidden: show_hidden,
                            max_entries: None,
                        },
                        || walk_token.is_cancelled(),
                    )
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));

                let Ok(walk_result) = walk_result else {
                    let error = walk_result
                        .err()
                        .unwrap_or_else(|| "recursive filter failed".to_string());
                    let _ = output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::RecursiveFilterFailed { run_id, error },
                        ))
                        .await;
                    return;
                };

                if cancellation_token.is_cancelled() {
                    return;
                }
                let cache_path_for_read = index_cache_path.clone();
                let records = walk_result.records;
                let segment = tokio::task::spawn_blocking(move || match cache_path_for_read {
                    Some(path) => reconcile_records_with_index_cache(&path, records),
                    None => Segment::new(records),
                })
                .await
                .unwrap_or_default();
                if cancellation_token.is_cancelled() {
                    return;
                }
                let mut records = segment.into_records();
                enrich_recursive_records_if_needed(
                    &mut records,
                    &model,
                    &cancellation_token,
                    collect_gps_points,
                    pdf_limits,
                )
                .await;
                if cancellation_token.is_cancelled() {
                    return;
                }
                if collect_gps_points {
                    let points = facets_for_records(&records).gps_points;
                    if output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::RecursiveFilterGpsPoints { run_id, points },
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                let segment = Segment::new(records);
                if let Some(cache_path_for_write) = index_cache_path {
                    let cache_segment = segment.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        cache_segment.write_atomic(&cache_path_for_write)
                    })
                    .await;
                }
                if cancellation_token.is_cancelled() {
                    return;
                }
                let filter_token = cancellation_token.clone();
                let filter_text = model.text.clone();
                let events = filter_segment_incremental(&segment, model, 128, || {
                    filter_token.is_cancelled()
                });
                let mut scanned = 0;
                let mut matched = 0;
                for event in events {
                    if cancellation_token.is_cancelled() {
                        return;
                    }
                    match event {
                        FilterEvent::Started { .. } => {}
                        FilterEvent::Hits(hits) => {
                            let items = hits
                                .into_iter()
                                .map(|hit| {
                                    let annotation = recursive_content_annotation(
                                        hit.content_candidate,
                                        hit.record,
                                        &filter_text,
                                        pdf_limits,
                                        &pdf_scan_labels,
                                    );
                                    (
                                        hit.record.path.clone(),
                                        annotation,
                                        hit.record.local_path_is_lossy,
                                        hit.record.native_locator.clone(),
                                    )
                                })
                                .collect::<Vec<_>>();
                            if cancellation_token.is_cancelled() {
                                return;
                            }
                            let entries = list_entries_for_paths_with_annotations(items).await;
                            if cancellation_token.is_cancelled() {
                                return;
                            }
                            if !entries.is_empty()
                                && output
                                    .send(Message::Pane(
                                        pane_idx,
                                        PaneMessage::RecursiveFilterBatch {
                                            run_id,
                                            entries,
                                            scanned,
                                            matched,
                                            done: false,
                                        },
                                    ))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                        }
                        FilterEvent::Progress(stats) => {
                            scanned = stats.scanned;
                            matched = stats.matched;
                            if output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::RecursiveFilterProgress {
                                        run_id,
                                        scanned,
                                        matched,
                                    },
                                ))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        FilterEvent::Finished(stats) | FilterEvent::Cancelled(stats) => {
                            scanned = stats.scanned;
                            matched = stats.matched;
                        }
                    }
                }

                let _ = output
                    .send(Message::Pane(
                        pane_idx,
                        PaneMessage::RecursiveFilterBatch {
                            run_id,
                            entries: Vec::new(),
                            scanned,
                            matched,
                            done: true,
                        },
                    ))
                    .await;
            },
        ),
        |message| message,
    )
}

fn reconcile_records_with_index_cache(cache_path: &Path, records: Vec<SegmentRecord>) -> Segment {
    let existing = Segment::read_cache(cache_path)
        .ok()
        .flatten()
        .unwrap_or_default();
    reconcile_segment(&existing, records).segment
}

async fn enrich_recursive_records_if_needed(
    records: &mut [SegmentRecord],
    model: &FilterModel,
    cancellation_token: &CancellationToken,
    collect_gps_points: bool,
    pdf_limits: PdfTextLimits,
) {
    let needs_pdf_content = model.content && !model.text.trim().is_empty();
    if !collect_gps_points && !filter_needs_media_metadata(model) && !needs_pdf_content {
        return;
    }

    let semaphore = Arc::new(Semaphore::new(4));
    let mut tasks = JoinSet::new();
    for (index, record) in records.iter_mut().enumerate() {
        if cancellation_token.is_cancelled() {
            return;
        }
        if record.local_path_is_lossy {
            continue;
        }
        if record.kind != IndexedKind::Image {
            if record.kind == IndexedKind::Pdf && needs_pdf_content {
                // Cached signatures may predate these budgets/settings. Even an
                // empty new scan must replace a stale negative/positive signature.
                record.content_signature = None;
                let Ok(permit) = semaphore.clone().acquire_owned().await else {
                    return;
                };
                let path = PathBuf::from(record.path.clone());
                tasks.spawn_blocking(move || {
                    let _permit = permit;
                    let signature = pdf_content_signature(&path, pdf_limits);
                    (index, None::<MediaMetadata>, signature)
                });
            }
            continue;
        }
        let Ok(permit) = semaphore.clone().acquire_owned().await else {
            return;
        };
        let path = PathBuf::from(record.path.clone());
        tasks.spawn_blocking(move || {
            let _permit = permit;
            let metadata = iris_thumb_preview::metadata::extract_image_metadata_from_path(&path);
            (index, Some(metadata.media), None::<BloomSignature>)
        });
    }

    while let Some(result) = tasks.join_next().await {
        if cancellation_token.is_cancelled() {
            tasks.abort_all();
            return;
        }
        let Ok((index, media, content_signature)) = result else {
            continue;
        };
        if let Some(record) = records.get_mut(index) {
            if let Some(media) = media {
                apply_media_metadata_to_record(record, &media);
            }
            if let Some(content_signature) = content_signature {
                record.content_signature = Some(content_signature);
            }
        }
    }
}

fn pdf_content_signature(path: &Path, limits: PdfTextLimits) -> Option<BloomSignature> {
    let result = iris_thumb_preview::pdf_text::extract_pdf_text(path, limits);
    if result.truncated {
        // Saturate: every query remains a candidate, never a partial negative.
        Some(BloomSignature::from_bytes(
            [u8::MAX; iris_search::bloom::BLOOM_BYTES],
        ))
    } else {
        (!result.text.is_empty()).then(|| BloomSignature::from_content(&result.text))
    }
}

fn filter_needs_media_metadata(model: &FilterModel) -> bool {
    model.date.is_some()
        || model.camera.is_some()
        || model.lens.is_some()
        || !matches!(model.gps, GpsFilter::Any)
}

fn apply_media_metadata_to_record(record: &mut SegmentRecord, media: &MediaMetadata) {
    record.width = media.width;
    record.height = media.height;
    record.capture_secs = media.capture_naive_secs;
    record.capture_offset_min = media.capture_offset_min;
    record.camera = media.camera_label();
    record.lens = media.lens_model.clone();
    record.gps_lat = media.gps_lat.map(|value| value as f32);
    record.gps_lon = media.gps_lon.map(|value| value as f32);
}

async fn list_entries_for_paths_with_annotations(
    items: Vec<(String, Option<String>, bool, Option<String>)>,
) -> Vec<ListEntry> {
    let mut entries = Vec::with_capacity(items.len());
    for (path, annotation, local_path_is_lossy, native_locator) in items {
        if local_path_is_lossy {
            // Only parse display text; never resolve or read this path. Keep its
            // identity separate from a real Unicode sibling with the same label.
            let display_path = Path::new(&path);
            let name = display_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let object_ref = ObjectRef {
                key: ObjectKey {
                    backend_id: app_runtime().backend_id_for_path(display_path),
                    stable_id: StableId(format!(
                        "lossy:{}",
                        native_locator.unwrap_or_else(|| {
                            iris_platform_integration::staging::encode_path(display_path)
                        })
                    )),
                },
                parent_stable_id: None,
                display_path: path,
                context: None,
                local_path_is_lossy: true,
            };
            entries.push(ListEntry {
                is_inaccessible: true,
                annotation,
                ..ListEntry::new(object_ref, name, false)
            });
            continue;
        }
        let full_path = PathBuf::from(&path);
        let name = full_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.clone());
        let backend_id = app_runtime().backend_id_for_path(&full_path);
        let parent_stable_id = full_path
            .parent()
            .map(|parent| app_runtime().stable_id_for_path(parent))
            .unwrap_or_else(|| StableId(path.clone()));
        let mut entry =
            crate::runtime::local_list_entry(full_path, name, &backend_id, &parent_stable_id).await;
        if !entry.is_inaccessible {
            app_runtime().cache_list_entry_metadata(
                &entry.object_ref,
                entry.size,
                entry.mtime,
                None,
            );
        }
        entry.annotation = annotation;
        entries.push(entry);
    }
    entries
}

struct PdfScanLabels {
    incomplete: String,
    unknown: String,
}

impl PdfScanLabels {
    fn localized() -> Self {
        Self {
            incomplete: tr("pdf-text-scan-incomplete"),
            unknown: tr("pdf-text-scan-match-unknown"),
        }
    }
}

fn recursive_content_annotation(
    content_candidate: bool,
    record: &SegmentRecord,
    query: &str,
    limits: PdfTextLimits,
    labels: &PdfScanLabels,
) -> Option<String> {
    if record.local_path_is_lossy || !content_candidate || record.kind != IndexedKind::Pdf {
        return None;
    }
    pdf_content_snippet(Path::new(&record.path), query, limits, labels)
}

fn pdf_content_snippet(
    path: &Path,
    query: &str,
    limits: PdfTextLimits,
    labels: &PdfScanLabels,
) -> Option<String> {
    let result = iris_thumb_preview::pdf_text::extract_pdf_text(path, limits);
    let snippet = verify_content_match(&result.text, query, 18).map(|snippet| snippet.snippet);
    if result.truncated {
        Some(match snippet {
            Some(text) => format!("{text} [{}]", labels.incomplete),
            None => labels.unknown.clone(),
        })
    } else {
        snippet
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
                    while let Some(entries) = receiver.recv().await {
                        let message = if head_sent {
                            Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryBatchLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                    done: false,
                                },
                            )
                        } else {
                            head_sent = true;
                            Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryHeadLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                },
                            )
                        };
                        if output.send(message).await.is_err() {
                            listing.abort();
                            return;
                        }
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

                if pane_idx != 0 {
                    let result = if recent_complete_snapshot {
                        Ok(cached_entries)
                    } else {
                        read_directory_with_guidance(
                            &target,
                            show_hidden,
                            &folder_open_guidance,
                            &backend_guidance,
                        )
                        .await
                    };
                    let _ = output
                        .send(directory_result_message(pane_idx, target, request, result))
                        .await;
                    return;
                }

                let local_path = PathBuf::from(path);
                let mut rd = match tokio::fs::read_dir(&local_path).await {
                    Ok(rd) => rd,
                    Err(error) => {
                        let _ = output
                            .send(Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryLoadFailed {
                                    target: target.clone(),
                                    request: request.clone(),
                                    error: format!("{}: {}", local_path.display(), error),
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
                let mut head_sent = false;
                loop {
                    let entry = match rd.next_entry().await {
                        Ok(entry) => entry,
                        Err(error) => {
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

                    batch.push(entry);

                    let batch_limit = if head_sent {
                        DIRECTORY_BATCH_LIMIT
                    } else {
                        DIRECTORY_HEAD_LIMIT
                    };
                    if batch.len() >= batch_limit {
                        let entries = std::mem::take(&mut batch);
                        let message = if head_sent {
                            Message::Pane(
                                0,
                                PaneMessage::DirectoryBatchLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                    done: false,
                                },
                            )
                        } else {
                            head_sent = true;
                            Message::Pane(
                                0,
                                PaneMessage::DirectoryHeadLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                },
                            )
                        };
                        if output.send(message).await.is_err() {
                            return;
                        }
                        batch = Vec::with_capacity(DIRECTORY_BATCH_LIMIT);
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

                if !batch.is_empty() {
                    let entries = std::mem::take(&mut batch);
                    let message = if head_sent {
                        Message::Pane(
                            0,
                            PaneMessage::DirectoryBatchLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries,
                                done: false,
                            },
                        )
                    } else {
                        Message::Pane(
                            0,
                            PaneMessage::DirectoryHeadLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries,
                            },
                        )
                    };
                    if output.send(message).await.is_err() {
                        return;
                    }
                }

                let _ = output
                    .send(Message::Pane(
                        0,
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
    use iris_search::filter::GpsBounds;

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

    #[test]
    fn media_metadata_need_includes_all_gps_predicates_except_any() {
        let mut model = FilterModel::default();
        assert!(!filter_needs_media_metadata(&model));

        model.gps = GpsFilter::Absent;
        assert!(filter_needs_media_metadata(&model));

        model.gps = GpsFilter::Bounds(GpsBounds {
            min_lat: 35.0,
            max_lat: 36.0,
            min_lon: 138.0,
            max_lon: 140.0,
        });
        assert!(filter_needs_media_metadata(&model));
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
    fn media_metadata_updates_segment_record_filter_fields() {
        let mut record = SegmentRecord {
            native_locator: None,
            local_path_is_lossy: false,
            path: "/tmp/photo.jpg".to_string(),
            name: "photo.jpg".to_string(),
            size: 10,
            mtime_secs: 1,
            kind: IndexedKind::Image,
            width: None,
            height: None,
            capture_secs: None,
            capture_offset_min: None,
            camera: None,
            lens: None,
            gps_lat: None,
            gps_lon: None,
            content_signature: None,
        };
        let media = MediaMetadata {
            width: Some(4000),
            height: Some(3000),
            capture_naive_secs: Some(1_700_000_000),
            capture_offset_min: Some(540),
            camera_make: Some("Canon".to_string()),
            camera_model: Some("Canon EOS R5".to_string()),
            lens_model: Some("RF 35mm".to_string()),
            gps_lat: Some(35.681236),
            gps_lon: Some(139.767125),
        };

        apply_media_metadata_to_record(&mut record, &media);

        assert_eq!(record.width, Some(4000));
        assert_eq!(record.height, Some(3000));
        assert_eq!(record.capture_secs, Some(1_700_000_000));
        assert_eq!(record.capture_offset_min, Some(540));
        assert_eq!(record.camera.as_deref(), Some("Canon EOS R5"));
        assert_eq!(record.lens.as_deref(), Some("RF 35mm"));
        assert_eq!(record.gps_lat, Some(35.681236_f32));
        assert_eq!(record.gps_lon, Some(139.767_12_f32));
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

    #[cfg(unix)]
    #[tokio::test]
    async fn recursive_lossy_hits_with_colliding_display_paths_have_distinct_stable_ids() {
        use iris_platform_integration::staging::encode_path;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join(OsString::from_vec(b"a\xff.txt".to_vec()));
        let second = dir.path().join(OsString::from_vec(b"a\xfe.txt".to_vec()));
        let display_path = first.to_string_lossy().into_owned();
        assert_eq!(display_path, second.to_string_lossy());
        let locators = [encode_path(&first), encode_path(&second)];
        let entries = list_entries_for_paths_with_annotations(
            locators
                .iter()
                .map(|locator| (display_path.clone(), None, true, Some(locator.clone())))
                .collect(),
        )
        .await;

        assert_eq!(entries.len(), 2);
        assert_ne!(
            entries[0].object_ref.key.stable_id,
            entries[1].object_ref.key.stable_id
        );
        for (entry, locator) in entries.iter().zip(&locators) {
            assert_eq!(
                entry.object_ref.key.stable_id,
                StableId(format!("lossy:{locator}"))
            );
            assert_eq!(entry.object_ref.display_path, display_path);
            assert!(entry.object_ref.local_path_is_lossy);
            assert!(entry.is_inaccessible);
            assert!(entry.object_ref.ensure_operable().is_err());
            assert_eq!(entry.size, None);
            assert_eq!(entry.mtime, None);
        }
        let fallback =
            list_entries_for_paths_with_annotations(vec![(display_path.clone(), None, true, None)])
                .await;
        assert_eq!(
            fallback[0].object_ref.key.stable_id,
            StableId(format!("lossy:{}", encode_path(Path::new(&display_path))))
        );
        assert!(fallback[0].is_inaccessible);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn recursive_pdf_lossy_paths_never_read_unicode_siblings() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path()
                .join(OsString::from_vec(b"native-\xff.pdf".to_vec())),
            b"<< >>\nstream\n(native secret)\nendstream",
        )
        .unwrap();
        for name in ["native-\u{FFFD}.pdf", "\u{65e5}\u{672c}\u{8a9e}.pdf"] {
            std::fs::write(
                temp.path().join(name),
                b"<< >>\nstream\n(sibling invoice)\nendstream",
            )
            .unwrap();
        }
        let mut records = walk_local(temp.path(), &WalkOptions::default(), || false)
            .unwrap()
            .records;
        assert_eq!(records.len(), 3);
        assert_eq!(
            records
                .iter()
                .filter(|record| record.local_path_is_lossy)
                .count(),
            1
        );
        let model = FilterModel {
            content: true,
            text: "invoice".into(),
            ..FilterModel::default()
        };
        let limits = crate::config::PdfTextSearchSettings::default().limits();
        enrich_recursive_records_if_needed(
            &mut records,
            &model,
            &CancellationToken::new(),
            false,
            limits,
        )
        .await;
        let labels = PdfScanLabels {
            incomplete: "incomplete".into(),
            unknown: "unknown".into(),
        };
        for record in &records {
            let annotation =
                recursive_content_annotation(true, record, &model.text, limits, &labels);
            if record.local_path_is_lossy {
                assert!(
                    record.content_signature.is_none(),
                    "lossy path read the Unicode sibling's PDF signature"
                );
                assert_eq!(
                    annotation, None,
                    "lossy path read the Unicode sibling's annotation"
                );
            } else {
                assert!(record
                    .content_signature
                    .as_ref()
                    .unwrap()
                    .might_contain_query("invoice"));
                assert!(annotation.unwrap().contains("invoice"));
            }
        }

        let items = records
            .iter()
            .map(|record| {
                (
                    record.path.clone(),
                    Some("display annotation".into()),
                    record.local_path_is_lossy,
                    record.native_locator.clone(),
                )
            })
            .collect();
        let entries = list_entries_for_paths_with_annotations(items).await;
        assert_eq!(entries.len(), 3);
        let lossy = entries
            .iter()
            .find(|entry| entry.object_ref.local_path_is_lossy)
            .unwrap();
        assert!(lossy.is_inaccessible);
        assert!(!lossy.is_dir);
        assert_eq!(lossy.size, None);
        assert_eq!(lossy.mtime, None);
        assert!(lossy.object_ref.ensure_operable().is_err());
        assert_eq!(lossy.annotation.as_deref(), Some("display annotation"));
        let sibling = entries
            .iter()
            .find(|entry| {
                !entry.object_ref.local_path_is_lossy
                    && entry.object_ref.display_path == lossy.object_ref.display_path
            })
            .unwrap();
        assert!(!sibling.is_inaccessible);
        assert!(sibling.size.unwrap() > 0);
        assert!(sibling.object_ref.ensure_operable().is_ok());
        assert_eq!(
            lossy.object_ref.key.backend_id,
            sibling.object_ref.key.backend_id
        );
        assert_ne!(
            lossy.object_ref.key.stable_id,
            sibling.object_ref.key.stable_id
        );
        let repeated = list_entries_for_paths_with_annotations(vec![(
            lossy.object_ref.display_path.clone(),
            None,
            true,
            records
                .iter()
                .find(|record| record.local_path_is_lossy)
                .unwrap()
                .native_locator
                .clone(),
        )])
        .await;
        assert_eq!(repeated[0].object_ref.key, lossy.object_ref.key);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn recursive_image_lossy_paths_never_read_unicode_siblings() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path()
                .join(OsString::from_vec(b"native-\xff.png".to_vec())),
            b"not an image",
        )
        .unwrap();
        image::RgbImage::new(7, 11)
            .save(temp.path().join("native-\u{FFFD}.png"))
            .unwrap();
        let mut records = walk_local(temp.path(), &WalkOptions::default(), || false)
            .unwrap()
            .records;
        assert_eq!(records.len(), 2);
        let model = FilterModel {
            gps: GpsFilter::Absent,
            ..FilterModel::default()
        };
        enrich_recursive_records_if_needed(
            &mut records,
            &model,
            &CancellationToken::new(),
            false,
            crate::config::PdfTextSearchSettings::default().limits(),
        )
        .await;
        let lossy = records
            .iter()
            .find(|record| record.local_path_is_lossy)
            .unwrap();
        let unicode = records
            .iter()
            .find(|record| !record.local_path_is_lossy)
            .unwrap();
        assert_eq!(lossy.path, unicode.path);
        assert_eq!((lossy.width, lossy.height), (None, None));
        assert_eq!((unicode.width, unicode.height), (Some(7), Some(11)));
    }

    #[tokio::test]
    async fn pdf_content_rescan_replaces_cached_signature_and_keeps_partial_candidates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_path = temp.path().join("root.idx");
        let path = temp.path().join("doc.pdf");
        std::fs::write(&path, b"<< >>\nstream\n(invoice total)\nendstream").unwrap();
        let mut cached = SegmentRecord {
            native_locator: None,
            local_path_is_lossy: false,
            path: temp.path().join("doc.pdf").to_string_lossy().to_string(),
            name: "doc.pdf".to_string(),
            size: 42,
            mtime_secs: 100,
            kind: IndexedKind::Pdf,
            width: None,
            height: None,
            capture_secs: None,
            capture_offset_min: None,
            camera: None,
            lens: None,
            gps_lat: None,
            gps_lon: None,
            content_signature: Some(BloomSignature::from_content("invoice total")),
        };
        Segment::new(vec![cached.clone()])
            .write_atomic(&cache_path)
            .expect("write index cache");
        cached.content_signature = None;

        let segment = reconcile_records_with_index_cache(&cache_path, vec![cached]);

        assert!(segment.records()[0]
            .content_signature
            .as_ref()
            .is_some_and(|signature| signature.might_contain_query("invoice")));

        let limits = PdfTextLimits {
            text_bytes: 3,
            ..crate::config::PdfTextSearchSettings::default().limits()
        };
        let model = FilterModel {
            content: true,
            text: "unseenword".into(),
            ..FilterModel::default()
        };
        let mut records = segment.into_records();
        enrich_recursive_records_if_needed(
            &mut records,
            &model,
            &CancellationToken::new(),
            false,
            limits,
        )
        .await;
        let compiled = iris_search::filter::CompiledFilter::new(model.clone());
        assert!(
            compiled
                .matches_record(&records[0])
                .unwrap()
                .content_candidate
        );
        crate::i18n::initialize(Some("en"));
        let labels = PdfScanLabels::localized();
        let snippet =
            recursive_content_annotation(true, &records[0], &model.text, limits, &labels).unwrap();
        assert!(snippet.contains("incomplete") && snippet.contains("unknown"));
        let found = pdf_content_snippet(&path, "inv", limits, &labels).unwrap();
        assert!(found.contains("inv") && found.contains("incomplete"));

        // A complete empty scan must also clear the previous cached signature.
        std::fs::write(&path, b"<< >>\nstream\n( )\nendstream").unwrap();
        enrich_recursive_records_if_needed(
            &mut records,
            &model,
            &CancellationToken::new(),
            false,
            crate::config::PdfTextSearchSettings::default().limits(),
        )
        .await;
        assert!(records[0].content_signature.is_none());
    }

    #[test]
    fn pdf_content_signature_keeps_nested_decode_parameters_as_candidates() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("doc.pdf");
        for filter in ["ASCII85Decode", "FlateDecode"] {
            std::fs::write(
                &path,
                format!(
                    "<< /Filter /{filter} /DecodeParms << /Columns 5 >> >>\nstream\n(encoded text)\nendstream"
                ),
            )
            .unwrap();
            let signature = pdf_content_signature(
                &path,
                crate::config::PdfTextSearchSettings::default().limits(),
            )
            .expect("incomplete scan must retain a signature");
            assert!(
                signature.might_contain_query("arbitrary unseen query"),
                "{filter}"
            );
        }
    }

    #[test]
    fn pdf_content_search_reads_stream_after_dictionary_comment() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("doc.pdf");
        std::fs::write(
            &path,
            b"%PDF-1.4\n<< /Length 12 /Metadata (a >> b) >> % comment\nstream\n(needle) Tj\nendstream",
        )
        .unwrap();
        let limits = crate::config::PdfTextSearchSettings::default().limits();
        let signature = pdf_content_signature(&path, limits).expect("text signature");
        assert!(signature.might_contain_query("needle"));
        assert_eq!(
            pdf_content_snippet(&path, "needle", limits, &PdfScanLabels::localized()),
            Some("needle".to_string())
        );
    }

    #[test]
    fn pdf_content_signature_reads_text_layer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("doc.pdf");
        std::fs::write(
            &path,
            b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Contents 4 0 R >> endobj
4 0 obj << /Length 33 >> stream
BT (invoice total) Tj ET
endstream endobj
%%EOF",
        )
        .expect("write pdf");

        let signature = pdf_content_signature(
            &path,
            crate::config::PdfTextSearchSettings::default().limits(),
        )
        .expect("signature");

        assert!(signature.might_contain_query("invoice"));
    }

    #[test]
    fn pdf_content_snippet_keeps_caller_locale_on_worker() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("doc.pdf");
        std::fs::write(&path, b"<< >>\nstream\n(invoice total)\nendstream").unwrap();
        let limits = PdfTextLimits {
            text_bytes: 3,
            ..crate::config::PdfTextSearchSettings::default().limits()
        };
        for (locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(locale));
            let labels = PdfScanLabels::localized();
            let expected_incomplete = labels.incomplete.clone();
            let expected_unknown = labels.unknown.clone();
            assert_ne!(expected_incomplete, "pdf-text-scan-incomplete");
            assert_ne!(expected_unknown, "pdf-text-scan-match-unknown");
            let path = path.clone();
            std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                assert_ne!(PdfScanLabels::localized().incomplete, expected_incomplete);
                assert_eq!(
                    pdf_content_snippet(&path, "inv", limits, &labels).unwrap(),
                    format!("inv [{expected_incomplete}]")
                );
                assert_eq!(
                    pdf_content_snippet(&path, "unseenword", limits, &labels).unwrap(),
                    expected_unknown
                );
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn pdf_content_snippet_verifies_text_layer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("doc.pdf");
        std::fs::write(
            &path,
            b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Contents 4 0 R >> endobj
4 0 obj << /Length 46 >> stream
BT (invoice total due on Friday) Tj ET
endstream endobj
%%EOF",
        )
        .expect("write pdf");

        let snippet = pdf_content_snippet(
            &path,
            "total due",
            crate::config::PdfTextSearchSettings::default().limits(),
            &PdfScanLabels::localized(),
        )
        .expect("snippet");

        assert!(snippet.contains("total due"));
    }
}
