use crate::messages::Message;
use crate::runtime::{app_runtime, AppRuntime};
use crate::state::{AppState, EntryCacheStamp, FolderStats, PreviewData, ThumbnailCacheKey};
use iced::futures::{channel::mpsc, SinkExt};
use iced::stream;
use iced::widget::image as iced_image;
use iced::Task;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::types::object::{ObjectKey, ObjectRef};
use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

const PREVIEW_JPEG_MAX_DIMENSION: u32 = 1280;
const PREVIEW_RAW_MAX_DIMENSION: u32 = 2048;
const PREVIEW_VIDEO_MAX_DIMENSION: u32 = 640;
const PREVIEW_DEBOUNCE_MS: u64 = 150;

#[derive(Clone, Copy)]
struct PreviewLoadMode {
    wants_visual: bool,
    wants_metadata: bool,
}

fn preview_load_mode(state: &AppState) -> Option<PreviewLoadMode> {
    let wants_visual = state.preview_panel_visible || state.quick_look_open;
    let wants_metadata = state.properties_panel_visible;

    if wants_visual || wants_metadata {
        Some(PreviewLoadMode {
            wants_visual,
            wants_metadata,
        })
    } else {
        None
    }
}

pub fn clear_preview_state(state: &mut AppState) {
    state.preview_task = None;
    state.preview_data = None;
    state.preview_target_key = None;
    state.preview_target_stamp = None;
    state.preview_request_version = state.preview_request_version.wrapping_add(1);
    state.preview_loading = false;
    state.preview_failed = false;
}

/// Called on selection change; starts a debounce timer instead of loading immediately.
pub fn refresh_preview_for_selection(state: &mut AppState) -> Task<Message> {
    let pane = state.active_pane();
    let selected = pane.single_selected_index();
    let entry = selected.and_then(|index| pane.entry(index));
    if let Some(folder) = entry.filter(|e| {
        e.is_dir && selected == pane.focused_index && e.object_ref.ensure_operable().is_ok()
    }) {
        let target = ThumbnailCacheKey::from_entry(folder);
        clear_preview_state(state);
        if state
            .folder_scan
            .as_ref()
            .is_some_and(|scan| **scan == target && scan.path == target.path)
        {
            return Task::none();
        }
        state.focused_folder_stats = None;
        let target = Arc::new(target);
        let request = Arc::downgrade(&target);
        state.folder_scan = Some(target);
        return Task::perform(
            compute_shallow_folder_stats(request.clone()),
            move |stats| Message::FolderStatsLoaded(request.clone(), stats),
        );
    }
    state.folder_scan = None;
    state.focused_folder_stats = None;
    let Some(entry) = selected
        .and_then(|index| state.active_pane().entry(index))
        .filter(|e| !e.is_dir && preview_load_mode(state).is_some())
    else {
        clear_preview_state(state);
        return Task::none();
    };
    let stamp = EntryCacheStamp::from_entry(entry);

    if state.preview_target_key.as_ref() == Some(&entry.object_ref.key)
        && state.preview_target_stamp.as_ref() == Some(&stamp)
        && !state.preview_failed
        && (state.preview_loading || state.preview_data.is_some())
    {
        return Task::none();
    }

    state.preview_target_key = Some(entry.object_ref.key.clone());
    state.preview_request_version = state.preview_request_version.wrapping_add(1);
    let version = state.preview_request_version;
    state.preview_target_stamp = Some(stamp);
    state.preview_loading = true;
    state.preview_data = None;
    state.preview_failed = false;

    let timer = Task::perform(
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(PREVIEW_DEBOUNCE_MS)).await;
            version
        },
        Message::PreviewDebounced,
    );
    replace_preview_task(state, timer)
}

// Aborting drops the previous future and signals its media cancellation
// guards. Version and key checks still reject results already in the UI queue.
fn replace_preview_task(state: &mut AppState, task: Task<Message>) -> Task<Message> {
    let (task, handle) = task.abortable();
    state.preview_task = Some(handle.abort_on_drop());
    task
}

/// Starts the load after the debounce if the version still matches.
pub fn start_preview_load(state: &mut AppState, version: u64) -> Task<Message> {
    if state.preview_request_version != version || !state.preview_loading {
        return Task::none();
    }

    let Some(mode) = preview_load_mode(state) else {
        clear_preview_state(state);
        return Task::none();
    };

    let Some(key) = state.preview_target_key.clone() else {
        return Task::none();
    };

    let preview_entry = state.active_pane().entry_by_object_key(&key).or_else(|| {
        let other = 1 - state.active_pane;
        state.pane(other).entry_by_object_key(&key)
    });
    let Some(preview_entry) = preview_entry else {
        clear_preview_state(state);
        return Task::none();
    };

    let cached_thumbnail = state
        .thumbnail_cache
        .get(&crate::state::ThumbnailCacheKey::from_entry(preview_entry))
        .map(|thumbnail| thumbnail.handle.clone());

    let object_ref = preview_entry.object_ref.clone();
    let size = preview_entry.size;
    let unknown_file_type = crate::i18n::tr("preview-unknown-file-type");
    let load = Task::run(
        stream::channel::<Message>(2, move |mut output: mpsc::Sender<Message>| async move {
            let data = load_preview_data(
                object_ref,
                mode,
                cached_thumbnail,
                unknown_file_type,
                size,
                Some((version, key.clone(), output.clone())),
            )
            .await;
            let _ = output
                .send(Message::PreviewLoaded(version, key, data))
                .await;
        }),
        |message| message,
    );
    replace_preview_task(state, load)
}

#[cfg(test)]
fn preview_load_future(
    object_ref: ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    size: Option<u64>,
) -> impl std::future::Future<Output = Option<PreviewData>> + Send {
    // Resolve the fallback on the UI thread before the preview future can be polled.
    let unknown_file_type = crate::i18n::tr("preview-unknown-file-type");
    load_preview_data(
        object_ref,
        mode,
        cached_thumbnail,
        unknown_file_type,
        size,
        None,
    )
}

async fn load_preview_thumbnail(
    runtime: &Arc<AppRuntime>,
    object_ref: &ObjectRef,
    format: MediaFormat,
) -> Option<ThumbnailResult> {
    if format == MediaFormat::Video && !iris_thumb_preview::video::supports_video_thumbnails() {
        return None;
    }

    let hint = ThumbnailHint {
        max_dimension: match format {
            MediaFormat::Raw => PREVIEW_RAW_MAX_DIMENSION,
            MediaFormat::Video => PREVIEW_VIDEO_MAX_DIMENSION,
            _ => PREVIEW_JPEG_MAX_DIMENSION,
        },
        preferred_formats: vec![ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Png],
    };
    let content_type = mime_guess::from_path(&object_ref.display_path)
        .first()
        .map(|mime| mime.to_string());
    let token = CancellationToken::new();
    let _cancel_on_drop = token.clone().drop_guard();
    runtime
        .generate_thumbnail(object_ref, &hint, content_type.as_deref(), &token)
        .await
        .ok()
}

async fn load_video_preview(
    runtime: &Arc<AppRuntime>,
    object: &ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    progress: Option<(u64, ObjectKey, mpsc::Sender<Message>)>,
) -> Option<PreviewData> {
    let (thumbnail, mut duration_secs, can_probe_duration) =
        match (mode.wants_visual, cached_thumbnail) {
            (false, _) => (None, None, true),
            (true, Some(handle)) => (Some(handle), None, true),
            (true, None) => match load_preview_thumbnail(runtime, object, MediaFormat::Video).await
            {
                Some(result) => (
                    Some(iced_image::Handle::from_bytes(result.data)),
                    result.duration_secs,
                    matches!(
                        result.source,
                        ThumbnailSource::DirectApi | ThumbnailSource::Cached
                    ),
                ),
                None => (None, None, true),
            },
        };
    if mode.wants_visual && mode.wants_metadata && can_probe_duration && duration_secs.is_none() {
        if let Some((progress_version, progress_key, mut progress)) = progress.clone() {
            let _ = progress
                .send(Message::PreviewVideoLoaded(
                    progress_version,
                    progress_key,
                    thumbnail.clone(),
                ))
                .await;
        }
    }
    // A newly decoded video has already been probed, even if its duration is unknown.
    if mode.wants_metadata && can_probe_duration && duration_secs.is_none() {
        let token = CancellationToken::new();
        let _cancel_on_drop = token.clone().drop_guard();
        duration_secs = runtime.extract_video_duration(object, &token).await;
    }
    if !mode.wants_visual && duration_secs.is_none() {
        return None;
    }
    Some(PreviewData::Video {
        thumbnail,
        duration_secs,
    })
}

async fn load_pdf_preview(
    runtime: &Arc<AppRuntime>,
    object: &ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    progress: Option<(u64, ObjectKey, mpsc::Sender<Message>)>,
) -> Option<PreviewData> {
    let (thumbnail, mut page_count, probe_count) = match (mode.wants_visual, cached_thumbnail) {
        (false, _) => (None, None, mode.wants_metadata),
        (true, Some(handle)) => (Some(handle), None, true),
        (true, None) => match load_preview_thumbnail(runtime, object, MediaFormat::Pdf).await {
            Some(result) => (
                Some(iced_image::Handle::from_bytes(result.data)),
                result.page_count,
                matches!(
                    result.source,
                    ThumbnailSource::DirectApi | ThumbnailSource::Cached
                ),
            ),
            None => (None, None, mode.wants_metadata),
        },
    };
    if mode.wants_visual && probe_count && page_count.is_none() {
        if let Some((progress_version, progress_key, mut progress)) = progress.clone() {
            let _ = progress
                .send(Message::PreviewPdfLoaded(
                    progress_version,
                    progress_key,
                    thumbnail.clone(),
                ))
                .await;
        }
    }
    if probe_count && page_count.is_none() {
        let token = CancellationToken::new();
        let _cancel_on_drop = token.clone().drop_guard();
        page_count = runtime.extract_pdf_page_count(object, &token).await;
    }
    if thumbnail.is_none() && page_count.is_none() {
        return None;
    }
    Some(PreviewData::Pdf {
        thumbnail,
        page_count,
    })
}

async fn load_preview_data(
    object_ref: ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    unknown_file_type: String,
    size: Option<u64>,
    progress: Option<(u64, ObjectKey, mpsc::Sender<Message>)>,
) -> Option<PreviewData> {
    object_ref.ensure_operable().ok()?;
    let path = object_ref.display_path.clone();
    let ext = PathBuf::from(&path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let format = MediaFormat::from_extension(&ext);

    if let Some(format) = format.filter(|format| format.is_image()) {
        let handle = if mode.wants_visual {
            load_preview_thumbnail(app_runtime(), &object_ref, format)
                .await
                .map(|result| iced_image::Handle::from_bytes(result.data))
        } else {
            None
        };
        if mode.wants_visual && mode.wants_metadata {
            if let Some((progress_version, progress_key, mut progress)) = progress {
                let _ = progress
                    .send(Message::PreviewImageLoaded(
                        progress_version,
                        progress_key,
                        handle.clone(),
                    ))
                    .await;
            }
        }
        let metadata = if mode.wants_metadata {
            app_runtime().extract_image_metadata(&object_ref).await
        } else {
            None
        };

        if handle.is_none() && metadata.is_none() {
            return None;
        }

        let (width, height, media, exif_data) = if let Some(metadata) = metadata {
            (
                metadata.width,
                metadata.height,
                metadata.media,
                metadata.exif_entries,
            )
        } else {
            (None, None, Default::default(), Vec::new())
        };

        return Some(PreviewData::Image {
            handle,
            width,
            height,
            media,
            exif_data,
        });
    }

    if format == Some(MediaFormat::Pdf) {
        return load_pdf_preview(
            app_runtime(),
            &object_ref,
            mode,
            cached_thumbnail,
            progress.clone(),
        )
        .await;
    }

    if format == Some(MediaFormat::Video) {
        return load_video_preview(
            app_runtime(),
            &object_ref,
            mode,
            cached_thumbnail,
            progress.clone(),
        )
        .await;
    }

    if is_text_extension(&ext) {
        let count_size = size.filter(|&n| mode.wants_metadata && n <= TEXT_COUNT_BYTES);
        let limit = if count_size.is_some() {
            // One extra byte detects growth since the listing.
            TEXT_COUNT_BYTES as usize + 1
        } else if mode.wants_visual {
            // At most four UTF-8 bytes per displayed character, plus a lookahead.
            TEXT_PREVIEW_CHARS * 4 + 1
        } else {
            return None;
        };
        let bytes = app_runtime().read_object_prefix(&object_ref, limit).await?;
        return Some(text_preview(&bytes, count_size));
    }

    if !mode.wants_visual {
        return None;
    }

    let file_type = preview_file_type(&ext, &unknown_file_type);
    Some(PreviewData::Unknown {
        file_type,
        size: size.unwrap_or(0),
    })
}

const TEXT_PREVIEW_CHARS: usize = 2000;
const TEXT_COUNT_BYTES: u64 = 32 * 1024;

fn text_preview(bytes: &[u8], count_size: Option<u64>) -> PreviewData {
    let text = String::from_utf8_lossy(bytes);
    let counts = (count_size == Some(bytes.len() as u64)
        && matches!(text, std::borrow::Cow::Borrowed(_)))
    .then(|| (text.lines().count(), text.chars().count()));
    let cut = text.char_indices().nth(TEXT_PREVIEW_CHARS);
    PreviewData::Text {
        truncated: cut.is_some(),
        content: match cut {
            Some((end, _)) => format!("{}...", &text[..end]),
            None => text.into_owned(),
        },
        counts,
    }
}

pub fn is_text_extension(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "rs"
            | "js"
            | "ts"
            | "tsx"
            | "css"
            | "html"
            | "csv"
            | "log"
    )
}

/// Only the current selection owns the request. Stop scanning when it changes,
/// and never present a partial or unreadable directory as a complete total.
async fn compute_shallow_folder_stats(request: Weak<ThumbnailCacheKey>) -> Option<FolderStats> {
    tokio::time::sleep(std::time::Duration::from_millis(PREVIEW_DEBOUNCE_MS)).await;
    let target = request.upgrade()?;
    let path = Path::new(&target.path);
    let runtime = app_runtime();
    if !path.is_absolute()
        || runtime.is_virtual_display_path(&target.path)
        || runtime.backend_id_for_path(path) != target.object_key.backend_id
    {
        return None;
    }
    let path = path.to_owned();
    drop(target);
    tokio::task::spawn_blocking(move || {
        let mut stats = FolderStats {
            file_count: 0,
            dir_count: 0,
            total_size: 0,
        };
        for entry in std::fs::read_dir(path).ok()? {
            if request.strong_count() == 0 {
                return None;
            }
            let meta = entry.ok()?.metadata().ok()?;
            if meta.is_dir() {
                stats.dir_count += 1;
            } else {
                stats.file_count += 1;
                stats.total_size = stats.total_size.checked_add(meta.len())?;
            }
        }
        Some(stats)
    })
    .await
    .ok()
    .flatten()
}

fn preview_file_type(extension: &str, unknown_file_type: &str) -> String {
    if extension.is_empty() {
        unknown_file_type.to_owned()
    } else {
        extension.to_uppercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    #[cfg(feature = "video")]
    #[tokio::test]
    async fn video_duration_is_kept_from_decoding_but_only_probed_for_properties() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("generated-preview.mp4");
        std::fs::write(
            &path,
            include_bytes!("../../../thumb-preview/tests/fixtures/red-blue-32x16.mp4"),
        )
        .unwrap();
        let runtime = app_runtime();
        let object = runtime.object_ref_for_drop_path(&path).unwrap();

        let visual = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: false,
            },
            None,
            None,
        )
        .await;
        assert!(matches!(
            visual,
            Some(PreviewData::Video {
                thumbnail: Some(_),
                duration_secs: Some(2)
            })
        ));

        let cached = iced_image::Handle::from_rgba(1, 1, vec![1, 2, 3, 255]);
        for (wants_metadata, expected) in [(false, None), (true, Some(2))] {
            let mode = PreviewLoadMode {
                wants_visual: true,
                wants_metadata,
            };
            let preview =
                load_video_preview(runtime, &object, mode, Some(cached.clone()), None).await;
            assert!(matches!(
                preview,
                Some(PreviewData::Video { thumbnail: Some(handle), duration_secs })
                    if handle == cached && duration_secs == expected
            ));
        }

        let properties = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: false,
                wants_metadata: true,
            },
            None,
            None,
        )
        .await;
        assert!(matches!(
            properties,
            Some(PreviewData::Video {
                thumbnail: None,
                duration_secs: Some(2)
            })
        ));
    }

    #[cfg(feature = "video")]
    #[tokio::test]
    async fn properties_keep_duration_when_video_thumbnail_decode_fails() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("damaged-video.mp4");
        let mut bytes =
            include_bytes!("../../../thumb-preview/tests/fixtures/red-blue-32x16.mp4").to_vec();
        let mdat = bytes
            .windows(4)
            .position(|window| window == b"mdat")
            .expect("fixture contains an mdat box");
        let box_start = mdat.checked_sub(4).expect("mdat has a box-size field");
        let box_size = u32::from_be_bytes(bytes[box_start..mdat].try_into().unwrap()) as usize;
        let box_end = box_start + box_size;
        assert!(box_size >= 8 && box_end <= bytes.len());
        bytes[mdat + 4..box_end].fill(0);
        std::fs::write(&path, bytes).unwrap();

        let runtime = app_runtime();
        let object = runtime.object_ref_for_drop_path(&path).unwrap();
        let preview = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: true,
            },
            None,
            None,
        )
        .await;
        assert!(matches!(
            preview,
            Some(PreviewData::Video {
                thumbnail: None,
                duration_secs: Some(2)
            })
        ));
    }

    #[cfg(feature = "pdf")]
    #[tokio::test]
    async fn cached_pdf_handle_is_reused_and_missing_page_count_is_probed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.pdf");
        std::fs::write(
            &path,
            concat!(
                "%PDF-1.4\n",
                "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
                "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
                "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Resources << >> >>\nendobj\n",
                "xref\n",
                "0 4\n",
                "0000000000 65535 f\x20\n",
                "0000000009 00000 n\x20\n",
                "0000000058 00000 n\x20\n",
                "0000000115 00000 n\x20\n",
                "trailer\n",
                "<< /Size 4 /Root 1 0 R >>\n",
                "startxref\n",
                "202\n",
                "%%EOF\n",
            ),
        )
        .unwrap();
        let expected_count = iris_thumb_preview::pdf::pdf_page_count(&path);
        // Linux and Windows may run unit tests without the optional PDFium runtime.
        if cfg!(target_os = "macos") || iris_thumb_preview::pdf::loaded_pdfium_library().is_some() {
            assert_eq!(expected_count, Some(1));
        }

        let runtime = app_runtime();
        let object = runtime.object_ref_for_drop_path(&path).unwrap();
        let cached = iced_image::Handle::from_rgba(1, 1, vec![1, 2, 3, 255]);
        let preview = load_pdf_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: true,
            },
            Some(cached.clone()),
            None,
        )
        .await;
        assert!(matches!(
            preview,
            Some(PreviewData::Pdf { thumbnail: Some(handle), page_count })
                if handle == cached && page_count == expected_count
        ));
    }

    #[test]
    fn text_preview_limits_characters_but_counts_only_complete_utf8() {
        let text = "\u{00e9}".repeat(TEXT_PREVIEW_CHARS);
        assert!(matches!(
            text_preview(text.as_bytes(), Some(text.len() as u64)),
            PreviewData::Text {
                truncated: false,
                counts: Some((1, TEXT_PREVIEW_CHARS)),
                ..
            }
        ));
        let longer = format!("{text}\n\u{00e9}");
        assert!(
            matches!(text_preview(longer.as_bytes(), Some(longer.len() as u64)),
            PreviewData::Text { truncated: true, counts: Some((2, n)), .. } if n == TEXT_PREVIEW_CHARS + 2)
        );
        for (bytes, size) in [(b"abc".as_slice(), 4), (b"abcd", 3), (b"\xff", 1)] {
            assert!(matches!(
                text_preview(bytes, Some(size)),
                PreviewData::Text { counts: None, .. }
            ));
        }
    }

    #[tokio::test]
    async fn extensionless_preview_uses_the_captured_fallback_locale() {
        crate::i18n::initialize(Some("ja-JP"));
        let expected_fallback = crate::i18n::tr("preview-unknown-file-type");
        let preview = preview_load_future(
            ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId("synthetic".into()),
                    stable_id: StableId("README".into()),
                },
                parent_stable_id: None,
                display_path: "README".into(),
                context: None,
                local_path_is_lossy: false,
            },
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: false,
            },
            None,
            Some(42),
        );

        crate::i18n::initialize(Some("en-US"));
        let english_fallback = crate::i18n::tr("preview-unknown-file-type");
        let data = preview.await;
        crate::i18n::initialize(None);

        let Some(PreviewData::Unknown { file_type, size }) = data else {
            panic!("expected an Unknown preview for the extensionless object");
        };
        assert_eq!(file_type, expected_fallback);
        assert_ne!(file_type, english_fallback);
        assert_eq!(size, 42);
        assert_eq!(preview_file_type("jpg", &expected_fallback), "JPG");
    }
}
