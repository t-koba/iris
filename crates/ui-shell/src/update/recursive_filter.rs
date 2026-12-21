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
use iris_search::bloom::BloomSignature;
use iris_search::filter::{facets_for_records, verify_content_match, FilterModel, GpsFilter};
use iris_search::reconcile::reconcile_segment;
use iris_search::segment::{IndexedKind, Segment, SegmentRecord};
use iris_search::stream::{filter_segment_incremental, FilterEvent};
use iris_search::walker::{walk_local, WalkOptions};
use iris_thumb_preview::pdf_text::PdfTextLimits;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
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
                let mut pending = ProjectionBatch::default();
                let mut first_batch_sent = false;
                for event in events {
                    if cancellation_token.is_cancelled() {
                        return;
                    }
                    if pending.is_due()
                        && !send_recursive_batch(
                            &mut output,
                            pane_idx,
                            run_id,
                            pending.take(),
                            scanned,
                            matched,
                            false,
                        )
                        .await
                    {
                        return;
                    }
                    match event {
                        FilterEvent::Started { .. } => {}
                        FilterEvent::Hits(hits) => {
                            let mut items = Vec::with_capacity(hits.len());
                            for hit in hits {
                                let annotation = recursive_content_annotation(
                                    hit.content_candidate,
                                    hit.record,
                                    &filter_text,
                                    pdf_limits,
                                    &pdf_scan_labels,
                                )
                                .await;
                                items.push((
                                    hit.record.path.clone(),
                                    annotation,
                                    hit.record.local_path_is_lossy,
                                    hit.record.native_locator.clone(),
                                ));
                            }
                            if cancellation_token.is_cancelled() {
                                return;
                            }
                            let entries = list_entries_for_paths_with_annotations(items).await;
                            if cancellation_token.is_cancelled() {
                                return;
                            }
                            pending.extend(entries);
                            if !first_batch_sent && !pending.is_empty() {
                                first_batch_sent = true;
                                if !send_recursive_batch(
                                    &mut output,
                                    pane_idx,
                                    run_id,
                                    pending.take(),
                                    scanned,
                                    matched,
                                    false,
                                )
                                .await
                                {
                                    return;
                                }
                            } else if pending.is_due()
                                && !send_recursive_batch(
                                    &mut output,
                                    pane_idx,
                                    run_id,
                                    pending.take(),
                                    scanned,
                                    matched,
                                    false,
                                )
                                .await
                            {
                                return;
                            }
                        }
                        FilterEvent::Progress(stats) => {
                            scanned = stats.scanned;
                            matched = stats.matched;
                            if pending.is_due()
                                && !send_recursive_batch(
                                    &mut output,
                                    pane_idx,
                                    run_id,
                                    pending.take(),
                                    scanned,
                                    matched,
                                    false,
                                )
                                .await
                            {
                                return;
                            }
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

                let _ = send_recursive_batch(
                    &mut output,
                    pane_idx,
                    run_id,
                    pending.take(),
                    scanned,
                    matched,
                    true,
                )
                .await;
            },
        ),
        |message| message,
    )
}

async fn send_recursive_batch(
    output: &mut iced::futures::channel::mpsc::Sender<Message>,
    pane_idx: usize,
    run_id: u64,
    entries: Vec<ListEntry>,
    scanned: usize,
    matched: usize,
    done: bool,
) -> bool {
    output
        .send(Message::Pane(
            pane_idx,
            PaneMessage::RecursiveFilterBatch {
                run_id,
                entries,
                scanned,
                matched,
                done,
            },
        ))
        .await
        .is_ok()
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

async fn recursive_content_annotation(
    content_candidate: bool,
    record: &SegmentRecord,
    query: &str,
    limits: PdfTextLimits,
    labels: &PdfScanLabels,
) -> Option<String> {
    if record.local_path_is_lossy || !content_candidate || record.kind != IndexedKind::Pdf {
        return None;
    }
    // Parsing a PDF is blocking work with megabyte budgets; keep it off the
    // async executor exactly like the signature extraction above.
    let path = PathBuf::from(&record.path);
    let query = query.to_string();
    let labels = labels.clone();
    tokio::task::spawn_blocking(move || pdf_content_snippet(&path, &query, limits, &labels))
        .await
        .ok()
        .flatten()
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
mod tests {
    use super::*;
    use iris_search::filter::GpsBounds;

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
                recursive_content_annotation(true, record, &model.text, limits, &labels).await;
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
        let snippet = recursive_content_annotation(true, &records[0], &model.text, limits, &labels)
            .await
            .unwrap();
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
