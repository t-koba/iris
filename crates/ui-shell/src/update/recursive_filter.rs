use super::helpers::ProjectionBatch;
use crate::i18n::tr;
use crate::messages::{Message, PaneMessage};
use crate::runtime::app_runtime;
use iced::futures::SinkExt;
use iced::stream;
use iced::Task;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::metadata::MediaMetadata;
use iris_core_domain::types::object::{ObjectKey, ObjectRef, StableId};
use iris_search::filter::{facets_for_records, verify_content_match, FilterModel, GpsFilter};
use iris_search::reconcile::reconcile_segment;
use iris_search::segment::{IndexedKind, Segment, SegmentRecord};
use iris_search::stream::{filter_records_incremental, FilterEvent};
use iris_search::walker::{walk_local, WalkOptions};
use iris_thumb_preview::pdf_text::PdfTextLimits;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub(super) struct RecursiveFilterRequest {
    pub(super) pane_idx: usize,
    pub(super) run_id: u64,
    pub(super) path: String,
    pub(super) show_hidden: bool,
    pub(super) model: FilterModel,
    pub(super) cancellation_token: CancellationToken,
    pub(super) collect_gps_points: bool,
    pub(super) pdf_limits: PdfTextLimits,
}

pub(super) fn recursive_filter_task(request: RecursiveFilterRequest) -> Task<Message> {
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
                let mut annotations = enrich_recursive_records_if_needed(
                    &mut records,
                    &model,
                    &cancellation_token,
                    collect_gps_points,
                    pdf_limits,
                    pdf_scan_labels,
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
                // Annotations belong to this query only, never to the index cache.
                let records = segment
                    .records()
                    .iter()
                    .zip((0..).map(move |index| annotations.remove(&index)));
                let events = filter_records_incremental(
                    records,
                    Some(segment.records().len()),
                    model,
                    128,
                    || filter_token.is_cancelled(),
                );
                let mut pending = ProjectionBatch::default();
                let mut first_batch_sent = false;
                for event in events {
                    if cancellation_token.is_cancelled() {
                        return;
                    }
                    // Each group of hits is followed by its cumulative counts.
                    let (stats, done) = match event {
                        FilterEvent::Started { .. } => continue,
                        FilterEvent::Hits(hits) => {
                            let items = hits
                                .into_iter()
                                .map(|hit| {
                                    (
                                        hit.record.path.clone(),
                                        hit.annotation,
                                        hit.record.local_path_is_lossy,
                                        hit.record.native_locator.clone(),
                                    )
                                })
                                .collect();
                            let entries = list_entries_for_paths_with_annotations(items).await;
                            if cancellation_token.is_cancelled() {
                                return;
                            }
                            pending.extend(entries);
                            continue;
                        }
                        FilterEvent::Progress(stats) => (stats, false),
                        FilterEvent::Finished(stats) => (stats, true),
                        FilterEvent::Cancelled(_) => return,
                    };
                    if !done && (pending.is_empty() || (first_batch_sent && !pending.is_due())) {
                        continue;
                    }
                    let batch = PaneMessage::RecursiveFilterBatch {
                        run_id,
                        entries: pending.take(),
                        scanned: stats.scanned,
                        done,
                    };
                    if output.send(Message::Pane(pane_idx, batch)).await.is_err() {
                        return;
                    }
                    first_batch_sent = true;
                }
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
    labels: PdfScanLabels,
) -> HashMap<usize, String> {
    let mut annotations = HashMap::new();
    let needs_pdf_content = model.content && !model.text.trim().is_empty();
    let needs_images = collect_gps_points || filter_needs_media_metadata(model);
    if !needs_images && !needs_pdf_content {
        return annotations;
    }

    // Drain completions as we go so even finished tasks count toward the limit.
    let mut tasks = JoinSet::new();
    let mut remaining = 0..records.len();
    loop {
        while tasks.len() < 4 {
            let Some(index) = remaining.next() else { break };
            if cancellation_token.is_cancelled() {
                return annotations;
            }
            let record = &records[index];
            if record.local_path_is_lossy {
                continue;
            }
            match record.kind {
                IndexedKind::Pdf if needs_pdf_content => {
                    let path = PathBuf::from(&record.path);
                    let query = model.text.clone();
                    let labels = labels.clone();
                    tasks.spawn_blocking(move || {
                        (
                            index,
                            None,
                            pdf_content_snippet(&path, &query, pdf_limits, &labels),
                        )
                    });
                }
                IndexedKind::Image if needs_images => {
                    let path = PathBuf::from(&record.path);
                    tasks.spawn_blocking(move || {
                        let metadata =
                            iris_thumb_preview::metadata::extract_image_metadata_from_path(&path);
                        (index, Some(metadata.media), None)
                    });
                }
                _ => {}
            }
        }
        let Some(result) = (tokio::select! {
            _ = cancellation_token.cancelled() => return annotations,
            result = tasks.join_next() => result,
        }) else {
            break;
        };
        if let Ok((index, media, annotation)) = result {
            if let Some(media) = media {
                apply_media_metadata_to_record(&mut records[index], &media);
            }
            if let Some(annotation) = annotation {
                annotations.insert(index, annotation);
            }
        }
    }
    annotations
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

#[derive(Clone)]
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

#[cfg(test)]
mod tests;
