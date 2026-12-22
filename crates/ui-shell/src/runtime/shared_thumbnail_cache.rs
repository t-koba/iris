//! Freedesktop shared thumbnail cache reuse (Linux only).
//!
//! Implements the lookup side of the [Thumbnail Managing Standard][spec]:
//! thumbnails stored by other applications under
//! `$XDG_CACHE_HOME/thumbnails` (fallback `~/.cache/thumbnails`) are keyed by
//! the lowercase hex MD5 of the canonical `file://` URI of the source, with
//! one directory per size class (`normal` 128, `large` 256, `x-large` 512,
//! `xx-large` 1024 bounding boxes). Validity comes from the PNG text chunks,
//! never from the filename alone: `Thumb::URI` must equal the source URI,
//! `Thumb::MTime` (seconds since the epoch) must equal the source mtime, and
//! `Thumb::Size`, when present, must equal the source size.
//!
//! The write side re-encodes generated thumbnails as PNG with the same text
//! chunks through the `png` crate (already in the dependency closure via
//! `image`) so other standard-compliant readers can reuse Iris thumbnails.
//!
//! Placement: this lives in `iris-ui-shell` rather than `iris-thumb-preview`
//! because the private disk-cache keying it complements (catalog + cache dir)
//! and the lookup wiring (`thumbnail_bridge`) both live here, and every
//! dependency it needs (`image`, `flate2`, `md-5`, `png`) is already a direct
//! dependency of this crate or already pinned in `Cargo.lock`.
//!
//! [spec]: https://specifications.freedesktop.org/thumbnail-spec/thumbnail-spec-latest.html

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use iris_core_domain::types::thumbnail::ThumbnailResult;

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

const THUMB_URI_KEY: &str = "Thumb::URI";
const THUMB_MTIME_KEY: &str = "Thumb::MTime";
const THUMB_SIZE_KEY: &str = "Thumb::Size";

/// Size-class directory for a requested bounding-box edge.
///
/// Exact bucket only: a larger cached class is never substituted for a smaller
/// request, so shared hits always match the requested class directory.
pub fn size_class_dir(max_dimension: u32) -> &'static str {
    if max_dimension <= 128 {
        "normal"
    } else if max_dimension <= 256 {
        "large"
    } else if max_dimension <= 512 {
        "x-large"
    } else {
        "xx-large"
    }
}

/// Bounding-box edge of a size class directory.
fn class_bound(dir: &str) -> u32 {
    match dir {
        "normal" => 128,
        "large" => 256,
        "x-large" => 512,
        _ => 1024,
    }
}

/// Width/height from the PNG IHDR chunk, when `bytes` is a PNG.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // Signature (8) + length (4) + "IHDR" (4) precede the dimension fields.
    if bytes.len() < 24 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

/// Lowercase hex MD5 of `bytes` (RFC 1321 implementation via the `md-5` crate).
pub fn md5_hex(bytes: &[u8]) -> String {
    use md5::{Digest, Md5};

    let mut hasher = Md5::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Canonical `file://` URI of a local source path.
///
/// Canonicalization resolves symlinks and normalizes `.`/`..`, matching the
/// standard's "canonical URI" requirement. Path bytes outside the RFC 3986
/// unreserved set (plus `/` separators) are `%XX`-encoded, so the result is
/// pure ASCII. Returns `None` when the path cannot be canonicalized (missing
/// or unreadable source) or is not representable.
pub fn source_uri(source: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(source).ok()?;
    let bytes = canonical.as_os_str().as_bytes();
    let mut uri = String::with_capacity(bytes.len() + "file://".len());
    uri.push_str("file://");
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(uri)
}

fn cache_base_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"))
}

/// Shared-cache path for `source` at the requested bounding-box edge.
///
/// Returns `None` when the cache base directory or the canonical source URI
/// cannot be determined.
pub fn shared_thumbnail_path(source: &Path, max_dimension: u32) -> Option<PathBuf> {
    shared_thumbnail_path_in(&cache_base_dir()?, source, max_dimension)
}

/// [`shared_thumbnail_path`] with an explicit base directory.
///
/// The indirection exists so tests can point at a temp dir instead of mutating
/// `XDG_CACHE_HOME` (process-wide env mutation is racy under parallel tests).
pub(crate) fn shared_thumbnail_path_in(
    base: &Path,
    source: &Path,
    max_dimension: u32,
) -> Option<PathBuf> {
    let uri = source_uri(source)?;
    let digest = md5_hex(uri.as_bytes());
    Some(
        base.join("thumbnails")
            .join(size_class_dir(max_dimension))
            .join(format!("{digest}.png")),
    )
}

/// Reads and validates the shared-cache entry for `source`.
///
/// Read access is established by opening the source first: missing,
/// unreadable, or non-file sources miss without touching the cache. A hit
/// requires the exact class directory for `max_dimension`, a well-formed PNG,
/// `Thumb::URI` equal to the canonical source URI, `Thumb::MTime` equal to
/// the source mtime in whole seconds, and `Thumb::Size` equal to the source
/// size when the chunk is present.
pub fn load_verified(source: &Path, max_dimension: u32) -> Option<Vec<u8>> {
    load_verified_in(&cache_base_dir()?, source, max_dimension)
}

/// Opens `source` for reading without ever blocking on a FIFO.
///
/// A plain `File::open` on a FIFO with no writer blocks until a writer
/// appears, so a FIFO selected for thumbnailing (or swapped in for a regular
/// file after any stat check) would stall a thumbnail worker forever. On Unix
/// the source is opened with `O_NONBLOCK`, which makes a writer-less FIFO
/// open return immediately; the caller then misses on the handle `is_file`
/// check below. Revision metadata still comes from the open handle, so there
/// is no check-then-open race.
#[cfg(unix)]
fn open_source_nonblocking(source: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(source)
        .ok()
}

/// Non-Unix fallback: plain open plus the same handle `is_file` check.
#[cfg(not(unix))]
fn open_source_nonblocking(source: &Path) -> Option<std::fs::File> {
    std::fs::File::open(source).ok()
}

/// Natural pixel size of `source` (header only), verified against the expected revision.
///
/// Opens via [`open_source_nonblocking`] so a writerless FIFO swapped in for
/// the source after the entry stat never blocks the publisher; such sources
/// miss via the handle `is_file`/revision check below. The open handle's
/// metadata must still describe the revision that was decoded
/// (`expected_mtime`/`expected_size`), otherwise `None` is returned. Returns
/// the `max(width, height)` header dimensions, or `None` when they are
/// unreadable; callers publish unreadable sources only when the fitted
/// rendition already fills the class.
fn natural_source_max(
    source: &Path,
    expected_mtime: SystemTime,
    expected_size: u64,
) -> Option<u32> {
    let file = open_source_nonblocking(source)?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.modified().ok() != Some(expected_mtime) || metadata.len() != expected_size {
        return None;
    }
    image::ImageReader::new(std::io::BufReader::new(file))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
        .map(|(width, height)| width.max(height))
}

/// [`load_verified`] with an explicit base directory (see
/// [`shared_thumbnail_path_in`]).
///
pub(crate) fn load_verified_in(base: &Path, source: &Path, max_dimension: u32) -> Option<Vec<u8>> {
    let file = open_source_nonblocking(source)?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mtime_secs = source_mtime_secs(&metadata)?;
    let size = metadata.len();
    let expected_uri = source_uri(source)?;
    let bytes = std::fs::read(shared_thumbnail_path_in(base, source, max_dimension)?).ok()?;
    // An entry smaller than the request must not satisfy it: another
    // application (or an earlier small Iris request) may have stored an
    // undersized rendition in this class directory.
    let (width, height) = png_dimensions(&bytes)?;
    if width.max(height) < max_dimension {
        return None;
    }
    let chunks = read_png_text_chunks(&bytes)?;
    let uri_matches = chunks
        .get(THUMB_URI_KEY)
        .is_some_and(|uri| *uri == expected_uri);
    let mtime_matches = chunks
        .get(THUMB_MTIME_KEY)
        .is_some_and(|mtime| mtime.parse::<u64>().is_ok_and(|value| value == mtime_secs));
    let size_matches = chunks
        .get(THUMB_SIZE_KEY)
        .is_none_or(|expected| expected.parse::<u64>().is_ok_and(|value| value == size));
    if uri_matches && mtime_matches && size_matches {
        Some(bytes)
    } else {
        None
    }
}

/// Stores a generated thumbnail in the shared cache (best effort).
///
/// The rendition is re-encoded as PNG with `Thumb::URI`/`Thumb::MTime`/
/// `Thumb::Size` text chunks, written to a temp file in the class directory
/// (created `0700`) with `0600` permissions and atomically renamed over any
/// previous entry. Returns `false` — without failing the caller — when the
/// source has no known mtime, the rendition cannot be decoded, or any I/O
/// step fails, or the source revision changed since `expected_*` was
/// captured. Encrypted-cache sources must never reach this function; the
/// bridge only calls it for plain local files.
pub fn store_generated(
    source: &Path,
    max_dimension: u32,
    generated: &ThumbnailResult,
    expected_mtime: SystemTime,
    expected_size: u64,
) -> bool {
    match cache_base_dir() {
        Some(base) => store_generated_in(
            &base,
            source,
            max_dimension,
            generated,
            expected_mtime,
            expected_size,
        ),
        None => false,
    }
}

/// [`store_generated`] with an explicit base directory.
///
/// `expected_mtime`/`expected_size` describe the source revision that was
/// actually decoded, captured before generation. The live stat must still
/// match exactly at publish time (full timestamp precision — a same-second,
/// same-size rewrite must not pass); a source replaced during decoding must
/// never be certified with the replacement's metadata. Only the serialized
/// `Thumb::MTime` chunk truncates to seconds, per the standard.
///
/// The rendition is fitted to its size class before publishing: renditions
/// larger than the class bound are downscaled preserving aspect so the
/// stored entry's max dimension equals the bound (never upscaled). An entry
/// is published only when the fitted rendition fills the class
/// (`fitted_max >= bound`), or when the source itself is naturally smaller
/// than the class and the fitted rendition is at least the source's natural
/// size; undersized renditions from larger sources stay private, and
/// oversized renditions are stored fitted, never oversized.
pub(crate) fn store_generated_in(
    base: &Path,
    source: &Path,
    max_dimension: u32,
    generated: &ThumbnailResult,
    expected_mtime: SystemTime,
    expected_size: u64,
) -> bool {
    if generated.width == 0 || generated.height == 0 || generated.data.is_empty() {
        return false;
    }
    let metadata = match std::fs::metadata(source) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return false,
    };
    let mtime_secs = match source_mtime_secs(&metadata) {
        Some(secs) => secs,
        None => return false,
    };
    if metadata.modified().ok() != Some(expected_mtime) || metadata.len() != expected_size {
        return false;
    }
    let (uri, cache_path) =
        match source_uri(source).zip(shared_thumbnail_path_in(base, source, max_dimension)) {
            Some(pair) => pair,
            None => return false,
        };
    let dir = match cache_path.parent() {
        Some(dir) => dir,
        None => return false,
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // The standard puts both the `thumbnails` root and the size-class
        // directory at 0700.
        if let Some(parent) = dir.parent() {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let decoded = match image::load_from_memory(&generated.data) {
        Ok(image) => image,
        Err(_) => return false,
    };
    let decoded_pixels = decoded.to_rgba8();
    let (rendition_width, rendition_height) = decoded_pixels.dimensions();
    if rendition_width == 0 || rendition_height == 0 {
        return false;
    }
    let bound = class_bound(size_class_dir(max_dimension));
    // Fit the rendition to the size class: downscale oversized renditions
    // preserving aspect so the stored entry's max dimension equals the
    // bound. Smaller renditions are kept as is; never upscale.
    let (pixels, width, height) = if rendition_width.max(rendition_height) > bound {
        let (fitted_width, fitted_height) = if rendition_width >= rendition_height {
            let height = (u64::from(rendition_height) * u64::from(bound)
                / u64::from(rendition_width))
            .max(1)
            .min(u64::from(bound)) as u32;
            (bound, height)
        } else {
            let width = (u64::from(rendition_width) * u64::from(bound)
                / u64::from(rendition_height))
            .max(1)
            .min(u64::from(bound)) as u32;
            (width, bound)
        };
        (
            image::imageops::resize(
                &decoded_pixels,
                fitted_width,
                fitted_height,
                image::imageops::FilterType::Lanczos3,
            ),
            fitted_width,
            fitted_height,
        )
    } else {
        (decoded_pixels, rendition_width, rendition_height)
    };
    let fitted_max = width.max(height);
    // Publish only fitted-to-class entries: the fitted rendition must fill
    // the class, unless the source is naturally smaller than the class and
    // the rendition already reaches the source's natural size (generation
    // never upscales, so EXIF-thumb renditions smaller than the source stay
    // private). Unreadable source dimensions publish only when fitted. The
    // natural-size probe is lazy and nonblocking: it is skipped entirely when
    // the rendition already fills the class, and otherwise opens via
    // `open_source_nonblocking` so a FIFO swapped in after the entry stat
    // misses instead of blocking the publisher forever.
    if fitted_max < bound {
        let source_max = natural_source_max(source, expected_mtime, expected_size);
        if !source_max.is_some_and(|natural| natural < bound && fitted_max >= natural) {
            return false;
        }
    }
    // Never downgrade a *valid* existing entry: a larger entry that is
    // invalid for the current source revision (stale URI/mtime/size, or
    // corrupt) is replaceable and must not block refresh forever.
    if let Ok(existing) = std::fs::read(&cache_path) {
        if let Some((ew, eh)) = png_dimensions(&existing) {
            if ew.max(eh) > fitted_max
                && existing_entry_valid(&existing, &uri, mtime_secs, metadata.len())
            {
                return false;
            }
        }
    }
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        if encoder
            .add_text_chunk(THUMB_URI_KEY.to_owned(), uri)
            .is_err()
        {
            return false;
        }
        if encoder
            .add_text_chunk(THUMB_MTIME_KEY.to_owned(), mtime_secs.to_string())
            .is_err()
        {
            return false;
        }
        if encoder
            .add_text_chunk(THUMB_SIZE_KEY.to_owned(), metadata.len().to_string())
            .is_err()
        {
            return false;
        }
        let mut writer = match encoder.write_header() {
            Ok(writer) => writer,
            Err(_) => return false,
        };
        if writer.write_image_data(&pixels).is_err() {
            return false;
        }
    }
    let mut temp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(temp) => temp,
        Err(_) => return false,
    };
    if temp.write_all(&png_bytes).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let _ = temp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    temp.persist(&cache_path).is_ok()
}

/// Whether `bytes` is a PNG whose Thumb metadata matches the given
/// current source revision (same checks as the loader).
fn existing_entry_valid(bytes: &[u8], uri: &str, mtime_secs: u64, size: u64) -> bool {
    // Metadata alone is not enough: a truncated/corrupt PNG whose text
    // chunks survived must still be replaceable. Require a full decode.
    if image::load_from_memory(bytes).is_err() {
        return false;
    }
    let Some(chunks) = read_png_text_chunks(bytes) else {
        return false;
    };
    chunks.get(THUMB_URI_KEY).is_some_and(|value| value == uri)
        && chunks
            .get(THUMB_MTIME_KEY)
            .is_some_and(|value| value.parse::<u64>().is_ok_and(|mtime| mtime == mtime_secs))
        && chunks.get(THUMB_SIZE_KEY).is_none_or(|value| {
            value
                .parse::<u64>()
                .is_ok_and(|existing_size| existing_size == size)
        })
}

fn source_mtime_secs(metadata: &std::fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// Collects PNG `tEXt`/`zTXt`/`iTXt` chunks into a keyword map.
///
/// Returns `None` when `bytes` is not a well-formed PNG. Chunk CRCs are not
/// verified here: metadata equality against the live source stat is the trust
/// check, and the image decoder downstream rejects corrupt pixel data.
/// Unknown chunk types are skipped; the first occurrence of a keyword wins.
fn read_png_text_chunks(bytes: &[u8]) -> Option<HashMap<String, String>> {
    if bytes.len() < PNG_SIGNATURE.len() || &bytes[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return None;
    }
    let mut chunks = HashMap::new();
    let mut offset = PNG_SIGNATURE.len();
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        offset += 8;
        let end = offset.checked_add(length)?.checked_add(4)?;
        if end > bytes.len() {
            return None;
        }
        let data = &bytes[offset..offset + length];
        let parsed = match kind {
            b"tEXt" => parse_text_chunk(data),
            b"zTXt" => parse_compressed_text_chunk(data),
            b"iTXt" => parse_international_text_chunk(data),
            _ => None,
        };
        if let Some((keyword, text)) = parsed {
            chunks.entry(keyword).or_insert(text);
        }
        if kind == b"IEND" {
            break;
        }
        offset = end;
    }
    Some(chunks)
}

fn parse_text_chunk(data: &[u8]) -> Option<(String, String)> {
    let nul = data.iter().position(|&byte| byte == 0)?;
    if nul == 0 || nul > 79 {
        return None;
    }
    let keyword = std::str::from_utf8(&data[..nul]).ok()?.to_owned();
    let text = std::str::from_utf8(&data[nul + 1..]).ok()?.to_owned();
    Some((keyword, text))
}

fn parse_compressed_text_chunk(data: &[u8]) -> Option<(String, String)> {
    let nul = data.iter().position(|&byte| byte == 0)?;
    if nul == 0 || nul > 79 {
        return None;
    }
    if data.get(nul + 1) != Some(&0) {
        // Only zlib/deflate (method 0) is defined.
        return None;
    }
    let keyword = std::str::from_utf8(&data[..nul]).ok()?.to_owned();
    let text = decode_zlib_text(&data[nul + 2..])?;
    Some((keyword, text))
}

fn parse_international_text_chunk(data: &[u8]) -> Option<(String, String)> {
    let keyword_end = data.iter().position(|&byte| byte == 0)?;
    if keyword_end == 0 || keyword_end > 79 {
        return None;
    }
    let keyword = std::str::from_utf8(&data[..keyword_end]).ok()?.to_owned();
    let tail = data.get(keyword_end + 1..)?;
    if tail.len() < 2 || tail[1] != 0 {
        // Unknown compression method.
        return None;
    }
    let compressed = tail[0] != 0;
    // Skip the compression flag/method byte pair, the language tag, and the
    // translated keyword; the remainder is the text.
    let mut cursor = keyword_end + 3;
    for _ in 0..2 {
        let end = data.get(cursor..)?.iter().position(|&byte| byte == 0)?;
        cursor += end + 1;
    }
    let text_bytes = data.get(cursor..)?;
    let text = if compressed {
        decode_zlib_text(text_bytes)?
    } else {
        std::str::from_utf8(text_bytes).ok()?.to_owned()
    };
    Some((keyword, text))
}

fn decode_zlib_text(compressed: &[u8]) -> Option<String> {
    use std::io::Read as _;

    let mut decoder = flate2::read::ZlibDecoder::new(compressed);
    let mut text = String::new();
    decoder.read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests;
