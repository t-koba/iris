use crate::messages::Message;
use crate::runtime::app_runtime;
use crate::state::{AppState, EntryCacheStamp, FolderStats, PreviewData};
use iced::widget::image as iced_image;
use iced::Task;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::types::metadata::MetadataResult;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailHint};
use std::future::Future;
use std::path::PathBuf;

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
    state.preview_target_path = None;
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
    let path = entry.object_ref.display_path.clone();
    let stamp = EntryCacheStamp::from_entry(entry);

    if state.preview_target_path.as_ref() == Some(&path)
        && state.preview_target_stamp.as_ref() == Some(&stamp)
        && !state.preview_failed
        && (state.preview_loading || state.preview_data.is_some())
    {
        return Task::none();
    }

    state.preview_request_version = state.preview_request_version.wrapping_add(1);
    let version = state.preview_request_version;
    state.preview_target_path = Some(path);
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

    let Some(path) = state.preview_target_path.clone() else {
        return Task::none();
    };

    let preview_entry = state
        .active_pane()
        .entry_by_display_path(&path)
        .cloned()
        .or_else(|| {
            let other = 1 - state.active_pane;
            state.pane(other).entry_by_display_path(&path).cloned()
        });
    let Some(preview_entry) = preview_entry else {
        return Task::none();
    };

    let cached_thumbnail = state
        .thumbnail_cache
        .get(&crate::state::ThumbnailCacheKey::from_entry(&preview_entry))
        .map(|thumbnail| thumbnail.handle.clone());

    let guidance = app_runtime().backend_error_guidance();
    Task::perform(
        preview_load_future(
            preview_entry.object_ref,
            mode,
            cached_thumbnail,
            move |object_ref| async move { app_runtime().stat_object(&object_ref, &guidance).await },
        ),
        move |data| Message::PreviewLoaded(version, path, data),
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

async fn load_preview_visual(
    object_ref: &ObjectRef,
    format: MediaFormat,
    cached_thumbnail: Option<iced_image::Handle>,
) -> Option<iced_image::Handle> {
    if format == MediaFormat::Video {
        if let Some(cached_thumbnail) = cached_thumbnail {
            return Some(cached_thumbnail);
        }
        if !iris_thumb_preview::video::supports_video_thumbnails() {
            return None;
        }
    }

    let path = &object_ref.display_path;
    let hint = ThumbnailHint {
        max_dimension: match format {
            MediaFormat::Raw => PREVIEW_RAW_MAX_DIMENSION,
            MediaFormat::Video => PREVIEW_VIDEO_MAX_DIMENSION,
            _ => PREVIEW_JPEG_MAX_DIMENSION,
        },
        preferred_formats: vec![ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Png],
    };
    let content_type = mime_guess::from_path(path)
        .first()
        .map(|mime| mime.to_string());
    let generated = app_runtime()
        .generate_thumbnail(
            object_ref,
            &hint,
            content_type.as_deref(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .ok()?;

    Some(iced_image::Handle::from_bytes(generated.data))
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
            load_preview_visual(&object_ref, format, None).await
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
        let thumbnail = if mode.wants_visual {
            load_preview_visual(&object_ref, MediaFormat::Pdf, None).await
        } else {
            None
        };
        let page_count = if mode.wants_metadata && object_ref.key.backend_id.0.starts_with("local")
        {
            let p = PathBuf::from(&path);
            tokio::task::spawn_blocking(move || iris_thumb_preview::pdf::pdf_page_count(&p))
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        if thumbnail.is_none() && page_count.is_none() {
            return None;
        }

        return Some(PreviewData::Pdf {
            thumbnail,
            page_count,
        });
    }

    if format == Some(MediaFormat::Video) {
        if !mode.wants_visual {
            return None;
        }

        return Some(PreviewData::Video {
            thumbnail: load_preview_visual(&object_ref, MediaFormat::Video, cached_thumbnail).await,
            duration_secs: None,
        });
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
