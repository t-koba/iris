use crate::messages::Message;
use crate::runtime::{app_runtime, AppRuntime};
use crate::state::{AppState, EntryCacheStamp, FolderStats, PreviewData};
use iced::widget::image as iced_image;
use iced::Task;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::types::metadata::MetadataResult;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use std::future::Future;
use std::path::PathBuf;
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
    state.preview_data = None;
    state.preview_target_key = None;
    state.preview_target_stamp = None;
    state.preview_request_version = state.preview_request_version.wrapping_add(1);
    state.preview_loading = false;
    state.preview_failed = false;
}

/// Called on selection change; starts a debounce timer instead of loading immediately.
pub fn refresh_preview_for_selection(state: &mut AppState) -> Task<Message> {
    let should_clear = if state.active_pane().selected_indices.len() != 1 {
        true
    } else {
        let index = state
            .active_pane()
            .selected_indices
            .iter()
            .copied()
            .next()
            .unwrap_or(0);
        state
            .active_pane()
            .entry(index)
            .map(|e| e.is_dir)
            .unwrap_or(true)
    };

    // For a selected folder, also fetch shallow folder statistics.
    let folder_stats_task = {
        let pane = state.active_pane();
        let focused_entry = pane
            .selected_indices
            .iter()
            .copied()
            .next()
            .and_then(|i| pane.entry(i));
        if let Some(entry) = focused_entry {
            if entry.is_dir {
                let folder_path = format!("{}/{}", pane.current_path, entry.name);
                if state.focused_folder_stats_path.as_deref() != Some(&folder_path) {
                    state.focused_folder_stats = None;
                    state.focused_folder_stats_path = Some(folder_path.clone());
                    let path_for_msg = folder_path.clone();
                    Task::perform(compute_shallow_folder_stats(folder_path), move |stats| {
                        Message::FolderStatsLoaded(path_for_msg, stats)
                    })
                } else {
                    Task::none()
                }
            } else {
                state.focused_folder_stats = None;
                state.focused_folder_stats_path = None;
                Task::none()
            }
        } else {
            state.focused_folder_stats = None;
            state.focused_folder_stats_path = None;
            Task::none()
        }
    };

    if preview_load_mode(state).is_none() {
        clear_preview_state(state);
        return folder_stats_task;
    }

    if should_clear {
        clear_preview_state(state);
        return folder_stats_task;
    }

    let Some(index) = state.active_pane().selected_indices.iter().copied().next() else {
        return folder_stats_task;
    };
    let Some(entry) = state.active_pane().entry(index) else {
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

    Task::perform(
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(PREVIEW_DEBOUNCE_MS)).await;
            version
        },
        Message::PreviewDebounced,
    )
}

/// Starts the load after the debounce if the version still matches.
pub fn start_preview_load(state: &mut AppState, version: u64) -> Task<Message> {
    if state.preview_request_version != version {
        return Task::none();
    }

    let Some(mode) = preview_load_mode(state) else {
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
        return Task::none();
    };

    let cached_thumbnail = state
        .thumbnail_cache
        .get(&crate::state::ThumbnailCacheKey::from_entry(preview_entry))
        .map(|thumbnail| thumbnail.handle.clone());

    let guidance = app_runtime().backend_error_guidance();
    Task::perform(
        preview_load_future(
            preview_entry.object_ref.clone(),
            mode,
            cached_thumbnail,
            move |object_ref| async move { app_runtime().stat_object(&object_ref, &guidance).await },
        ),
        move |data| Message::PreviewLoaded(version, key, data),
    )
}

fn preview_load_future<F>(
    object_ref: ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    stat: impl FnOnce(ObjectRef) -> F + Send,
) -> impl Future<Output = Option<PreviewData>> + Send
where
    F: Future<Output = Result<MetadataResult, String>> + Send,
{
    // Resolve the fallback on the UI thread before the preview future can be polled.
    let unknown_file_type = crate::i18n::tr("preview-unknown-file-type");
    load_preview_data(object_ref, mode, cached_thumbnail, unknown_file_type, stat)
}

async fn load_preview_thumbnail(
    runtime: &AppRuntime,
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
    runtime: &AppRuntime,
    object: &ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
) -> Option<PreviewData> {
    let (thumbnail, mut duration_secs, probe_duration) = match (mode.wants_visual, cached_thumbnail)
    {
        (false, _) => (None, None, mode.wants_metadata),
        (true, Some(handle)) => (Some(handle), None, true),
        (true, None) => match load_preview_thumbnail(runtime, object, MediaFormat::Video).await {
            Some(result) => (
                Some(iced_image::Handle::from_bytes(result.data)),
                result.duration_secs,
                matches!(
                    result.source,
                    ThumbnailSource::DirectApi | ThumbnailSource::Cached
                ),
            ),
            None => (None, None, mode.wants_metadata),
        },
    };
    // A newly decoded video has already been probed, even if its duration is unknown.
    if probe_duration && duration_secs.is_none() {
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
    runtime: &AppRuntime,
    object: &ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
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

async fn load_preview_data<F>(
    object_ref: ObjectRef,
    mode: PreviewLoadMode,
    cached_thumbnail: Option<iced_image::Handle>,
    unknown_file_type: String,
    stat: impl FnOnce(ObjectRef) -> F,
) -> Option<PreviewData>
where
    F: Future<Output = Result<MetadataResult, String>>,
{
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
        let metadata = if mode.wants_metadata {
            app_runtime().extract_image_metadata(&object_ref).await.ok()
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
        return load_pdf_preview(app_runtime(), &object_ref, mode, cached_thumbnail).await;
    }

    if format == Some(MediaFormat::Video) {
        return load_video_preview(app_runtime(), &object_ref, mode, cached_thumbnail).await;
    }

    if is_text_extension(&ext) {
        let bytes = app_runtime()
            .read_object_prefix(&object_ref, 32 * 1024)
            .await
            .ok()?;
        let content = String::from_utf8_lossy(&bytes).to_string();
        return Some(PreviewData::Text { content });
    }

    if !mode.wants_visual {
        return None;
    }

    let file_type = preview_file_type(&ext, &unknown_file_type);
    let metadata = stat(object_ref).await.ok()?;
    Some(PreviewData::Unknown {
        file_type,
        size: metadata.size.unwrap_or(0),
    })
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

/// File count, folder count and total size of the direct children.
async fn compute_shallow_folder_stats(path: String) -> FolderStats {
    tokio::task::spawn_blocking(move || {
        let mut file_count = 0usize;
        let mut dir_count = 0usize;
        let mut total_size = 0u64;
        if let Ok(entries) = std::fs::read_dir(&path) {
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_dir() {
                        dir_count += 1;
                    } else {
                        file_count += 1;
                        total_size += meta.len();
                    }
                }
            }
        }
        FolderStats {
            file_count,
            dir_count,
            total_size,
        }
    })
    .await
    .unwrap_or(FolderStats {
        file_count: 0,
        dir_count: 0,
        total_size: 0,
    })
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
    use iris_core_domain::types::metadata::MetadataLevel;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    #[cfg(feature = "video")]
    #[tokio::test]
    async fn generated_video_preview_and_properties_include_duration() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("generated-preview.mp4");
        std::fs::write(
            &path,
            include_bytes!("../../../thumb-preview/tests/fixtures/red-blue-32x16.mp4"),
        )
        .unwrap();
        let runtime = app_runtime();
        let mut object = runtime.object_ref_for_drop_path(&path).unwrap();
        object.display_path = path.to_str().unwrap().to_owned();

        let visual = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: false,
            },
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

        let properties = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: false,
                wants_metadata: true,
            },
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
        let mut object = runtime.object_ref_for_drop_path(&path).unwrap();
        object.display_path = path.to_str().unwrap().to_owned();
        let preview = load_video_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: true,
            },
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

    #[cfg(feature = "video")]
    #[tokio::test]
    async fn cached_video_handle_is_reused_and_missing_duration_is_probed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.mp4");
        std::fs::write(
            &path,
            include_bytes!("../../../thumb-preview/tests/fixtures/red-blue-32x16.mp4"),
        )
        .unwrap();
        let runtime = app_runtime();
        let mut object = runtime.object_ref_for_drop_path(&path).unwrap();
        // Selection entries carry absolute display paths, unlike adapter references.
        object.display_path = path.to_str().unwrap().to_owned();
        let cached = iced_image::Handle::from_rgba(1, 1, vec![1, 2, 3, 255]);
        let mode = PreviewLoadMode {
            wants_visual: true,
            wants_metadata: false,
        };
        let preview = load_video_preview(runtime, &object, mode, Some(cached.clone())).await;
        assert!(matches!(
            preview,
            Some(PreviewData::Video { thumbnail: Some(handle), duration_secs: Some(2) })
                if handle == cached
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
        let mut object = runtime.object_ref_for_drop_path(&path).unwrap();
        object.display_path = path.to_str().unwrap().to_owned();
        let cached = iced_image::Handle::from_rgba(1, 1, vec![1, 2, 3, 255]);
        let preview = load_pdf_preview(
            runtime,
            &object,
            PreviewLoadMode {
                wants_visual: true,
                wants_metadata: true,
            },
            Some(cached.clone()),
        )
        .await;
        assert!(matches!(
            preview,
            Some(PreviewData::Pdf { thumbnail: Some(handle), page_count })
                if handle == cached && page_count == expected_count
        ));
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
            |_| async {
                Ok(MetadataResult {
                    level: MetadataLevel::L1,
                    is_dir: false,
                    is_type_known: true,
                    size: Some(42),
                    mtime: None,
                    ctime: None,
                    content_type: None,
                    etag: None,
                })
            },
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
