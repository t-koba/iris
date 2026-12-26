//! Cache keys, source revisions and decoding of cached thumbnail bytes.

use super::*;

pub(super) fn thumbnail_session_cache_key(
    dimension: u32,
    source_metadata: &CachedObject,
) -> String {
    use sha2::{Digest, Sha256};

    let mut stamp = Sha256::new();
    stamp.update(source_metadata.size.unwrap_or_default().to_le_bytes());
    if let Some(mtime) = source_metadata.mtime {
        let duration = mtime
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        stamp.update(duration.as_secs().to_le_bytes());
        stamp.update(duration.subsec_nanos().to_le_bytes());
    }
    if let Some(etag) = &source_metadata.etag {
        stamp.update(etag.as_bytes());
    }
    let stamp = stamp.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "thumb:{}:{}:{}:{}",
        source_metadata.backend_id, source_metadata.stable_id, dimension, stamp
    )
}

pub(super) fn persistent_thumbnail_is_current(
    thumbnail_entry: &ThumbnailEntry,
    source_metadata: &CachedObject,
) -> bool {
    if thumbnail_entry.source_size != source_metadata.size {
        return false;
    }
    if thumbnail_entry.source_mtime != source_metadata.mtime {
        return false;
    }

    match (&thumbnail_entry.source_etag, &source_metadata.etag) {
        (Some(cached), Some(current)) => cached == current,
        (None, None) => true,
        _ => false,
    }
}

pub(super) fn thumbnail_result_from_cached_bytes(
    path: &Path,
    bytes: Vec<u8>,
    format: Option<ImageFormat>,
) -> Option<ThumbnailResult> {
    if let Some(info) = probe_encoded_image_bytes(&bytes) {
        return Some(ThumbnailResult {
            data: bytes,
            format: format.unwrap_or(info.format),
            width: info.width,
            height: info.height,
            source: ThumbnailSource::Cached,
            duration_secs: None,
            page_count: None,
        });
    }

    let format = format.or_else(|| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .and_then(domain_thumbnail_format_from_extension)
    })?;
    let decoded = image::load_from_memory(&bytes).ok()?;

    Some(ThumbnailResult {
        data: bytes,
        format,
        width: decoded.width(),
        height: decoded.height(),
        source: ThumbnailSource::Cached,
        duration_secs: None,
        page_count: None,
    })
}

fn domain_thumbnail_format_from_extension(extension: &str) -> Option<ImageFormat> {
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}
