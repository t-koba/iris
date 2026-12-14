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
/// No-hydration policy: on Windows, Cloud Files placeholders with a
/// recall-on-open or recall-on-data-access flag in enumeration data miss
/// without opening the source. Stat-visible recall-on-data-access remains a
/// fallback; pinned intent does not clear either recall signal. Explicit opens
/// still use the backend adapter read path.
pub(crate) fn load_verified_in(base: &Path, source: &Path, max_dimension: u32) -> Option<Vec<u8>> {
    // Skip recognized Cloud Files placeholders before opening source bytes.
    #[cfg(windows)]
    if super::thumbnail_bridge::source_is_cloud_placeholder(source) {
        return None;
    }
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
mod tests {
    use super::*;
    use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailSource};

    fn write_source(dir: &Path, name: &str, contents: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn current_mtime_secs(path: &Path) -> u64 {
        source_mtime_secs(&std::fs::metadata(path).unwrap()).unwrap()
    }

    fn expected_revision(path: &Path) -> (SystemTime, u64) {
        (
            std::fs::metadata(path).unwrap().modified().unwrap(),
            std::fs::metadata(path).unwrap().len(),
        )
    }

    /// Builds a minimal PNG carrying the given text chunks via the same
    /// `png` crate the store path uses.
    fn build_png(width: u32, height: u32, text_chunks: &[(&str, &str)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            for (keyword, text) in text_chunks {
                encoder
                    .add_text_chunk((*keyword).to_owned(), (*text).to_owned())
                    .unwrap();
            }
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&vec![200u8; (width * height * 4) as usize])
                .unwrap();
        }
        bytes
    }

    fn jpeg_thumbnail(width: u32, height: u32) -> ThumbnailResult {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([9, 80, 200, 255]));
        let mut data = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 70)
            .encode_image(&image)
            .unwrap();
        ThumbnailResult {
            data,
            format: ImageFormat::Jpeg,
            width,
            height,
            source: ThumbnailSource::FullDecode,
            duration_secs: None,
            page_count: None,
        }
    }

    /// Writes a real image source with known pixel dimensions so the
    /// header-based natural-size publish rule can be exercised.
    fn write_image_source(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
        let path = dir.join(name);
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 120, 200, 255]));
        image.save(&path).unwrap();
        path
    }

    #[test]
    fn md5_matches_rfc1321_known_answer() {
        // RFC 1321 test suite vector.
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn size_class_bucketing_matches_standard_sizes() {
        assert_eq!(size_class_dir(0), "normal");
        assert_eq!(size_class_dir(1), "normal");
        assert_eq!(size_class_dir(128), "normal");
        assert_eq!(size_class_dir(129), "large");
        assert_eq!(size_class_dir(256), "large");
        assert_eq!(size_class_dir(257), "x-large");
        assert_eq!(size_class_dir(512), "x-large");
        assert_eq!(size_class_dir(513), "xx-large");
        assert_eq!(size_class_dir(1024), "xx-large");
        assert_eq!(size_class_dir(5000), "xx-large");
        // Exact bucket only: a 200px request never resolves into `normal`.
        assert_ne!(size_class_dir(200), "normal");
    }

    #[test]
    fn thumbnail_path_uses_md5_uri_filename_in_class_dir() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo with space.jpg", b"data");
        let base = temp.path().join("cache");

        for (dimension, class) in [
            (64, "normal"),
            (200, "large"),
            (400, "x-large"),
            (900, "xx-large"),
        ] {
            let path = shared_thumbnail_path_in(&base, &source, dimension).unwrap();
            assert_eq!(
                path.parent().unwrap(),
                base.join("thumbnails").join(class),
                "dimension {dimension}"
            );
            let file_name = path.file_name().unwrap().to_str().unwrap();
            assert!(file_name.ends_with(".png"), "{file_name}");
            let stem = file_name.strip_suffix(".png").unwrap();
            assert_eq!(stem.len(), 32, "{file_name}");
            assert!(
                stem.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "lowercase hex: {file_name}"
            );
            let uri = source_uri(&source).unwrap();
            assert_eq!(file_name, format!("{}.png", md5_hex(uri.as_bytes())));
        }
    }

    #[test]
    fn source_uri_percent_encodes_special_chars() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "a b# тревога.jpg", b"data");
        let uri = source_uri(&source).unwrap();
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(!uri.contains(' '), "{uri}");
        assert!(uri.contains("%20"), "{uri}");
        assert!(!uri.contains('#'), "{uri}");
        assert!(uri.contains("%23"), "{uri}");
        // No literal non-ASCII bytes leak into the URI.
        assert!(uri.is_ascii(), "{uri}");
    }

    #[test]
    fn verified_hit_returns_bytes_for_matching_entry() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let uri = source_uri(&source).unwrap();
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &uri),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (THUMB_SIZE_KEY, "11"),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert_eq!(load_verified_in(&base, &source, 200).unwrap(), png);
    }

    #[test]
    fn size_chunk_absent_still_hits() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let uri = source_uri(&source).unwrap();
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &uri),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert_eq!(load_verified_in(&base, &source, 200).unwrap(), png);
    }

    #[test]
    fn wrong_uri_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let other = write_source(temp.path(), "other.jpg", b"other-bytes");
        let base = temp.path().join("cache");
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &source_uri(&other).unwrap()),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn stale_mtime_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let stale = current_mtime_secs(&source) + 3600;
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &source_uri(&source).unwrap()),
                (THUMB_MTIME_KEY, &stale.to_string()),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn size_mismatch_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &source_uri(&source).unwrap()),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (THUMB_SIZE_KEY, "999999"),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn absent_mtime_chunk_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let png = build_png(256, 256, &[(THUMB_URI_KEY, &source_uri(&source).unwrap())]);
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn missing_cache_file_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_source_misses_despite_valid_entry() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let uri = source_uri(&source).unwrap();
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &uri),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (THUMB_SIZE_KEY, "11"),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&source).is_ok() {
            // Running with elevated privileges (e.g. root): open succeeds
            // despite the permission bits, so the regression cannot trigger.
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        assert!(load_verified_in(&base, &source, 200).is_none());
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fifo_source_misses_without_blocking_on_open() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("pipe.jpg");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let base = temp.path().join("cache");
        let uri = source_uri(&fifo).unwrap();
        let fifo_metadata = std::fs::metadata(&fifo).unwrap();
        assert!(!fifo_metadata.is_file());
        let mtime = source_mtime_secs(&fifo_metadata).unwrap().to_string();
        let size = fifo_metadata.len().to_string();
        let png = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, &uri),
                (THUMB_MTIME_KEY, &mtime),
                (THUMB_SIZE_KEY, &size),
            ],
        );
        let path = shared_thumbnail_path_in(&base, &fifo, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &png).unwrap();

        // Bound this regression: a blocking `File::open` on a writer-less
        // FIFO never returns, which would hang the whole test process.
        // Running the loader on a helper thread with a `recv_timeout`
        // deadline turns the regression into a prompt failure instead; a
        // blocked helper thread dies with the test process at exit.
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_base = base.clone();
        let thread_fifo = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(load_verified_in(&thread_base, &thread_fifo, 200));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(result) => assert!(result.is_none()),
            Err(_) => {
                panic!("load_verified_in blocked on a writerless FIFO (blocking open regression)")
            }
        }
    }

    #[test]
    fn missing_source_misses_without_cache_access() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("cache");
        let missing = temp.path().join("gone.jpg");

        assert!(shared_thumbnail_path_in(&base, &missing, 200).is_none());
        assert!(load_verified_in(&base, &missing, 200).is_none());
    }

    #[test]
    fn non_png_cache_content_misses() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not a png at all").unwrap();

        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn store_then_load_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 600);
        let base = temp.path().join("cache");
        let generated = jpeg_thumbnail(256, 128);
        let (mtime, size) = expected_revision(&source);

        assert!(store_generated_in(
            &base, &source, 200, &generated, mtime, size
        ));
        let loaded = load_verified_in(&base, &source, 200).unwrap();
        let stored = std::fs::read(shared_thumbnail_path_in(&base, &source, 200).unwrap()).unwrap();
        assert_eq!(loaded, stored);
        // The stored entry is a PNG carrying the required metadata chunks.
        let chunks = read_png_text_chunks(&stored).unwrap();
        assert_eq!(
            chunks.get(THUMB_URI_KEY).unwrap(),
            &source_uri(&source).unwrap()
        );
        assert_eq!(
            chunks.get(THUMB_MTIME_KEY).unwrap(),
            &current_mtime_secs(&source).to_string()
        );
        assert_eq!(
            chunks.get(THUMB_SIZE_KEY).unwrap(),
            &std::fs::metadata(&source).unwrap().len().to_string()
        );
        let decoded = image::load_from_memory(&stored).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (256, 128));
    }

    #[test]
    fn store_replaces_stale_entry() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 600);
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            build_png(64, 64, &[(THUMB_URI_KEY, "file:///stale")]),
        )
        .unwrap();

        let (mtime, size) = expected_revision(&source);
        assert!(store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(256, 128),
            mtime,
            size
        ));
        load_verified_in(&base, &source, 200).unwrap();
    }
    #[test]
    fn undersized_entry_does_not_satisfy_a_larger_request() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let uri = source_uri(&source).unwrap();
        // Metadata is fully valid, but the rendition is only 32px.
        let png = build_png(
            32,
            32,
            &[
                (THUMB_URI_KEY, uri.as_str()),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (
                    THUMB_SIZE_KEY,
                    &std::fs::metadata(&source).unwrap().len().to_string(),
                ),
            ],
        );
        std::fs::write(&path, png).unwrap();
        assert!(load_verified_in(&base, &source, 200).is_none());
    }

    #[test]
    fn small_rendition_is_not_published_to_the_shared_class() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 800);
        let base = temp.path().join("cache");
        let (mtime, size) = expected_revision(&source);
        // 96px rendition from a large source for a `normal`-class request:
        // it passes the old `bound * 3 / 4` threshold but must not be
        // published as a valid `normal` (128) entry.
        assert!(!store_generated_in(
            &base,
            &source,
            64,
            &jpeg_thumbnail(96, 96),
            mtime,
            size
        ));
        assert!(!shared_thumbnail_path_in(&base, &source, 64)
            .unwrap()
            .exists());
    }

    #[test]
    fn changed_source_revision_is_not_certified() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_source(temp.path(), "photo.jpg", b"image-bytes");
        let base = temp.path().join("cache");
        let (mtime, size) = expected_revision(&source);
        // The revision captured before decoding no longer matches the file
        // (source replaced while decoding): nothing may be published.
        assert!(!store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(240, 120),
            mtime,
            size + 1
        ));
        // Same-size rewrite within the same second: sub-second mtime
        // difference must still refuse (seconds truncation is only for
        // the serialized Thumb::MTime chunk).
        assert!(!store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(240, 120),
            mtime + std::time::Duration::from_millis(1),
            size
        ));
        assert!(!shared_thumbnail_path_in(&base, &source, 200)
            .unwrap()
            .exists());
    }
    #[test]
    fn publish_never_downgrades_an_existing_entry() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 800);
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (mtime, size) = expected_revision(&source);
        let uri = source_uri(&source).unwrap();
        // A valid-for-current-revision oversized entry: its metadata matches
        // the live source exactly, only the rendition is larger than the
        // class bound.
        let existing = build_png(
            320,
            320,
            &[
                (THUMB_URI_KEY, uri.as_str()),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (THUMB_SIZE_KEY, &size.to_string()),
            ],
        );
        std::fs::write(&path, &existing).unwrap();
        // A 512px rendition is larger pre-fit but fits to 256px, smaller than
        // the stored 320px entry: the downgrade guard compares fitted sizes.
        assert!(!store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(512, 512),
            mtime,
            size
        ));
        assert_eq!(std::fs::read(&path).unwrap(), existing);
    }
    #[test]
    fn stale_larger_entry_is_replaceable() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 600);
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Larger, but for another revision (wrong URI): must not block.
        let stale = build_png(512, 512, &[(THUMB_URI_KEY, "file:///other")]);
        std::fs::write(&path, &stale).unwrap();
        let (mtime, size) = expected_revision(&source);
        assert!(store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(256, 128),
            mtime,
            size
        ));
        let loaded = load_verified_in(&base, &source, 200).unwrap();
        assert_ne!(loaded, stale);
    }
    #[test]
    fn corrupt_larger_entry_is_replaceable() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 800, 600);
        let base = temp.path().join("cache");
        let path = shared_thumbnail_path_in(&base, &source, 200).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (mtime, size) = expected_revision(&source);
        let uri = source_uri(&source).unwrap();
        // Valid metadata at 256px, but truncated before any pixel data:
        // undecodable, so it must not block repair.
        let mut corrupt = build_png(
            256,
            256,
            &[
                (THUMB_URI_KEY, uri.as_str()),
                (THUMB_MTIME_KEY, &current_mtime_secs(&source).to_string()),
                (THUMB_SIZE_KEY, &size.to_string()),
            ],
        );
        // Truncate relative to the IDAT chunk so every text chunk survives:
        // metadata parsing still returns the matching fields while decoding
        // fails — exactly the regression shape the decode guard protects.
        let idat = corrupt
            .windows(4)
            .position(|window| window == b"IDAT")
            .expect("built PNG has an IDAT chunk");
        // Cut exactly at the IDAT chunk boundary (its length field starts
        // 4 bytes before the type): the chunk walker ends cleanly after
        // the text chunks, while no pixel data remains to decode.
        corrupt.truncate(idat - 4);
        let chunks = read_png_text_chunks(&corrupt).unwrap();
        assert_eq!(chunks.get(THUMB_URI_KEY).unwrap(), &uri);
        assert!(image::load_from_memory(&corrupt).is_err());
        std::fs::write(&path, &corrupt).unwrap();
        assert!(store_generated_in(
            &base,
            &source,
            200,
            &jpeg_thumbnail(256, 128),
            mtime,
            size
        ));
        load_verified_in(&base, &source, 200).unwrap();
    }

    #[test]
    fn oversized_rendition_is_published_fitted_to_the_class() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 1600, 1200);
        let base = temp.path().join("cache");
        let (mtime, size) = expected_revision(&source);

        // 1200px rendition for a 1200px request (`xx-large`, bound 1024):
        // stored fitted, never oversized.
        assert!(store_generated_in(
            &base,
            &source,
            1200,
            &jpeg_thumbnail(1200, 1200),
            mtime,
            size
        ));
        let path = shared_thumbnail_path_in(&base, &source, 1200).unwrap();
        assert_eq!(
            path.parent().unwrap(),
            base.join("thumbnails").join("xx-large")
        );
        assert!(path.exists());
        let stored = std::fs::read(&path).unwrap();
        let decoded = image::load_from_memory(&stored).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1024, 1024));
    }

    #[test]
    fn naturally_small_source_is_published_at_its_own_size() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "small.png", 100, 100);
        let base = temp.path().join("cache");
        let (mtime, size) = expected_revision(&source);

        // The source cannot do better than 100px in the `normal` (128) class.
        assert!(store_generated_in(
            &base,
            &source,
            100,
            &jpeg_thumbnail(100, 100),
            mtime,
            size
        ));
        let path = shared_thumbnail_path_in(&base, &source, 100).unwrap();
        assert!(path.exists());
        let stored = std::fs::read(&path).unwrap();
        let decoded = image::load_from_memory(&stored).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (100, 100));
        load_verified_in(&base, &source, 100).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn natural_source_max_misses_writerless_fifo_without_blocking() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("pipe.png");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let metadata = std::fs::metadata(&fifo).unwrap();
        assert!(!metadata.is_file());
        let expected_mtime = metadata.modified().unwrap();
        let expected_size = metadata.len();

        // Bound this regression the same way as
        // `fifo_source_misses_without_blocking_on_open`: a blocking open on a
        // writerless FIFO never returns, which would hang the whole test
        // process. Running the probe on a helper thread with a
        // `recv_timeout` deadline turns the regression into a prompt failure
        // instead; a blocked helper thread dies with the test process at exit.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(natural_source_max(&fifo, expected_mtime, expected_size));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(result) => assert!(result.is_none()),
            Err(_) => {
                panic!("natural_source_max blocked on a writerless FIFO (blocking open regression)")
            }
        }
    }

    #[test]
    fn natural_source_max_returns_natural_size_for_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 320, 200);
        let (mtime, size) = expected_revision(&source);

        assert_eq!(natural_source_max(&source, mtime, size), Some(320));
    }

    #[test]
    fn natural_source_max_rejects_changed_revision() {
        let temp = tempfile::tempdir().unwrap();
        let source = write_image_source(temp.path(), "photo.png", 320, 200);
        let (mtime, size) = expected_revision(&source);

        // Size changed since the decoded revision: not the same file.
        assert!(natural_source_max(&source, mtime, size + 1).is_none());
        // Same-size rewrite at a different instant: sub-second mtime
        // differences still refuse.
        assert!(
            natural_source_max(&source, mtime + std::time::Duration::from_millis(1), size,)
                .is_none()
        );
    }
}
