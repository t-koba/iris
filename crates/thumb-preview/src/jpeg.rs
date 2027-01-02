use crate::encoded::probe_encoded_image_path;
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource};
use jpeg_decoder::{Decoder as JpegFastDecoder, PixelFormat};
use std::io::BufReader;
use std::io::Cursor;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use tracing::debug;

const JPEG_EXIF_SCAN_BYTES: usize = 96 * 1024;

/// Tries the embedded thumbnail from the file head first and decodes the whole file only if that fails.
pub fn extract_jpeg_thumbnail_from_path(
    file_path: &Path,
    max_dimension: u32,
) -> Option<ThumbnailResult> {
    extract_jpeg_thumbnail_from_path_with_budget(
        file_path,
        max_dimension,
        None,
        &MemoryBudget::global(),
    )
}

#[derive(Debug)]
pub(crate) enum JpegPathMemoryPlan {
    Embedded(ThumbnailResult),
    BufferedInput(usize),
    Streaming,
}

pub(crate) fn path_memory_plan(file_path: &Path, max_dimension: u32) -> JpegPathMemoryPlan {
    if let Some(head) = read_head(file_path, JPEG_EXIF_SCAN_BYTES) {
        if let Some(thumbnail) = extract_embedded_jpeg_thumbnail(&head, max_dimension) {
            return JpegPathMemoryPlan::Embedded(thumbnail);
        }
    }
    if probe_encoded_image_path(file_path).is_some_and(|info| {
        info.format == ImageFormat::Jpeg
            && info.width <= max_dimension
            && info.height <= max_dimension
    }) {
        if let Ok(bytes) = crate::io::media_size(file_path) {
            return JpegPathMemoryPlan::BufferedInput(bytes);
        }
    }
    JpegPathMemoryPlan::Streaming
}

pub(crate) fn extract_jpeg_thumbnail_from_path_with_budget(
    file_path: &Path,
    max_dimension: u32,
    input_permit: Option<MemoryBudgetPermit>,
    budget: &Arc<MemoryBudget>,
) -> Option<ThumbnailResult> {
    if let Some(head) = read_head(file_path, JPEG_EXIF_SCAN_BYTES) {
        if let Some(result) = extract_embedded_jpeg_thumbnail(&head, max_dimension) {
            debug!("extracted EXIF thumbnail from head scan");
            return Some(result);
        }
    }

    if let Some(info) = probe_encoded_image_path(file_path) {
        if info.format == ImageFormat::Jpeg
            && info.width <= max_dimension
            && info.height <= max_dimension
        {
            let bytes = match input_permit {
                Some(permit) => crate::io::read_media_with_permit(file_path, &permit)
                    .ok()
                    .map(|bytes| (bytes, Some(permit))),
                None => crate::io::read_media_with_budget(file_path, budget)
                    .ok()
                    .map(|input| {
                        let (bytes, permit) = input.into_parts();
                        (bytes, Some(permit))
                    }),
            };
            if let Some((bytes, permit)) = bytes {
                let result = existing_jpeg_thumbnail(
                    bytes,
                    info.width,
                    info.height,
                    ThumbnailSource::OriginalEncoded,
                );
                drop(permit);
                return Some(result);
            }
        }
    }

    decode_and_resize_from_path_fast_jpeg(file_path, max_dimension)
}

pub fn extract_embedded_jpeg_thumbnail(data: &[u8], max_dimension: u32) -> Option<ThumbnailResult> {
    // Exif offsets are relative to the TIFF header, which starts after the
    // "Exif\0\0" identifier inside the APP1 segment.
    let tiff_data = jpeg_segments(data).find_map(|(marker, payload)| {
        (marker == 0xE1 && payload.starts_with(b"Exif\0\0")).then(|| &payload[6..])
    })?;

    extract_exif_thumbnail(tiff_data, max_dimension)
}

/// Marker segments before the scan data, as `(marker, payload after the length field)`.
fn jpeg_segments(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut i = if data.starts_with(&[0xFF, 0xD8]) {
        2
    } else {
        data.len()
    };
    std::iter::from_fn(move || {
        while i + 1 < data.len() {
            if data[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < data.len() && data[i] == 0xFF {
                i += 1;
            }
            let marker = *data.get(i)?;
            i += 1;
            // Standalone markers carry no length.
            if matches!(marker, 0x01 | 0xD0..=0xD9) {
                continue;
            }
            if marker == 0xDA || i + 1 >= data.len() {
                return None;
            }
            let segment_len = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
            if segment_len < 2 || i + segment_len > data.len() {
                return None;
            }
            let payload = &data[i + 2..i + segment_len];
            i += segment_len;
            return Some((marker, payload));
        }
        None
    })
}

/// Reads the dimensions from the SOF marker.
pub fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    jpeg_segments(data).find_map(|(marker, payload)| {
        if !is_sof_marker(marker) || payload.len() < 5 {
            return None;
        }
        let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
        let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
        (width > 0 && height > 0).then_some((width, height))
    })
}

/// First `Long` value of the first field carrying `tag`, skipping fields whose
/// value is not a Long (malformed EXIF may repeat a tag with another type).
fn exif_long_value<'a>(
    fields: impl Iterator<Item = &'a exif::Field>,
    tag: exif::Tag,
) -> Option<u32> {
    fields
        .filter(|field| field.tag == tag)
        .find_map(|field| match field.value {
            exif::Value::Long(ref values) => values.first().copied(),
            _ => None,
        })
}

fn extract_exif_thumbnail(tiff_data: &[u8], max_dimension: u32) -> Option<ThumbnailResult> {
    let exif_data = exif::Reader::new().read_raw(tiff_data.to_vec()).ok()?;
    // The embedded preview is stored unrotated; the primary IFD's Orientation
    // describes how it must be displayed.
    let container_orientation = exif_field_orientation(&exif_data);
    let offset = exif_long_value(exif_data.fields(), exif::Tag::JPEGInterchangeFormat)?;
    let length = exif_long_value(exif_data.fields(), exif::Tag::JPEGInterchangeFormatLength)?;
    let start = offset as usize;
    let end = start.checked_add(length as usize)?;
    let thumb_data = tiff_data.get(start..end)?;
    if !thumb_data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let (width, height) = jpeg_dimensions(thumb_data)?;
    fit_existing_or_resize_jpeg(
        thumb_data.to_vec(),
        width,
        height,
        max_dimension,
        ThumbnailSource::EmbeddedPreview,
        ThumbnailSource::EmbeddedPreview,
        container_orientation,
    )
}

fn existing_jpeg_thumbnail(
    data: Vec<u8>,
    width: u32,
    height: u32,
    source: ThumbnailSource,
) -> ThumbnailResult {
    ThumbnailResult {
        data,
        format: ImageFormat::Jpeg,
        width,
        height,
        source,
        duration_secs: None,
        page_count: None,
    }
}

pub(crate) fn fit_existing_or_resize_jpeg(
    data: Vec<u8>,
    width: u32,
    height: u32,
    max_dimension: u32,
    passthrough_source: ThumbnailSource,
    resize_source: ThumbnailSource,
    container_orientation: Option<image::metadata::Orientation>,
) -> Option<ThumbnailResult> {
    // Passthrough keeps the encoded bytes: safe only when no rotation is
    // needed, i.e. the bytes' own EXIF (if any, which the viewer honors) or
    // the container declares no transform. A bare embedded preview under a
    // rotated container must be decoded and re-encoded upright instead.
    let effective_orientation = jpeg_bytes_orientation(&data).or(container_orientation);
    if width <= max_dimension
        && height <= max_dimension
        && matches!(
            effective_orientation,
            None | Some(image::metadata::Orientation::NoTransforms)
        )
    {
        return Some(existing_jpeg_thumbnail(
            data,
            width,
            height,
            passthrough_source,
        ));
    }

    let mut resized = decode_and_resize_fast_jpeg(&data, max_dimension, container_orientation)?;
    resized.source = resize_source;
    Some(resized)
}

/// Orientation declared by a JPEG's own APP1 EXIF segment, if present.
fn jpeg_bytes_orientation(data: &[u8]) -> Option<image::metadata::Orientation> {
    let tiff_data = jpeg_segments(data).find_map(|(marker, payload)| {
        (marker == 0xE1 && payload.starts_with(b"Exif\0\0")).then(|| &payload[6..])
    })?;
    let exif = exif::Reader::new().read_raw(tiff_data.to_vec()).ok()?;
    exif_field_orientation(&exif)
}

fn is_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
    )
}

fn decode_and_resize_fast_jpeg(
    data: &[u8],
    max_dimension: u32,
    container_orientation: Option<image::metadata::Orientation>,
) -> Option<ThumbnailResult> {
    decode_and_resize_fast(Cursor::new(data), max_dimension, container_orientation)
}

fn decode_and_resize_from_path_fast_jpeg(
    file_path: &Path,
    max_dimension: u32,
) -> Option<ThumbnailResult> {
    decode_and_resize_fast(
        BufReader::new(crate::io::open_media(file_path).ok()?),
        max_dimension,
        None,
    )
}

/// Orientation tag of parsed EXIF fields, if present and valid.
fn exif_field_orientation(exif: &exif::Exif) -> Option<image::metadata::Orientation> {
    let value = exif
        .fields()
        .find(|field| field.tag == exif::Tag::Orientation)
        .and_then(|field| field.value.get_uint(0))?;
    let value = u8::try_from(value).ok()?;
    image::metadata::Orientation::from_exif(value)
}

/// Orientation recorded in the decoder's APP1 segment, if any.
fn exif_orientation<R: std::io::Read>(
    decoder: &JpegFastDecoder<R>,
) -> Option<image::metadata::Orientation> {
    let exif = exif::Reader::new()
        .read_raw(decoder.exif_data()?.to_vec())
        .ok()?;
    exif_field_orientation(&exif)
}

/// Decodes at the smallest DCT scale that still covers `max_dimension`, then resizes and
/// applies the effective orientation (the bytes' own EXIF wins over the container's).
fn decode_and_resize_fast(
    reader: impl std::io::Read,
    max_dimension: u32,
    container_orientation: Option<image::metadata::Orientation>,
) -> Option<ThumbnailResult> {
    let mut decoder = JpegFastDecoder::new(reader);
    // Refuse declared geometry past the shared preview ceiling before any
    // scaled decoding, like the other preview decoders. `read_info` parses
    // headers only, and before `scale` the reported size is the declared
    // size; the buffer limit then bounds the scaled output itself.
    decoder.read_info().ok()?;
    let declared = decoder.info()?;
    if !crate::modern_image::preview_dimensions_supported(
        u32::from(declared.width),
        u32::from(declared.height),
    ) {
        return None;
    }
    decoder.set_max_decoding_buffer_size(
        usize::try_from(crate::modern_image::PREVIEW_MAX_PIXELS)
            .unwrap_or(usize::MAX)
            .saturating_mul(4),
    );
    let req = max_dimension.min(u16::MAX as u32) as u16;
    let _ = decoder.scale(req, req).ok()?;
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    let mut decoded = dynamic_from_fast_pixels(
        info.width as u32,
        info.height as u32,
        info.pixel_format,
        pixels,
    )?;
    // Bake the EXIF orientation into the pixels: the re-encoded thumbnail
    // carries no EXIF, so portrait photos would otherwise display sideways.
    decoded.apply_orientation(
        exif_orientation(&decoder)
            .or(container_orientation)
            .unwrap_or(image::metadata::Orientation::NoTransforms),
    );
    let icc_profile = decoder.icc_profile();
    finalize_fast_decoded_image(decoded, max_dimension, icc_profile.as_deref())
}

fn finalize_fast_decoded_image(
    decoded: image::DynamicImage,
    max_dimension: u32,
    icc_profile: Option<&[u8]>,
) -> Option<ThumbnailResult> {
    let resized = if decoded.width() > max_dimension || decoded.height() > max_dimension {
        decoded.thumbnail(max_dimension, max_dimension)
    } else {
        decoded
    };

    let (w, h) = (resized.width(), resized.height());
    let encoded = match icc_profile {
        Some(profile) if !profile.is_empty() => {
            let mut rgb = resized.to_rgb8();
            crate::image_generic::apply_embedded_icc_to_srgb(&mut rgb, Some(profile));
            encode_thumbnail_jpeg_fast(&image::DynamicImage::ImageRgb8(rgb))?
        }
        _ => encode_thumbnail_jpeg_fast(&resized)?,
    };

    Some(ThumbnailResult {
        data: encoded,
        format: ImageFormat::Jpeg,
        width: w,
        height: h,
        source: ThumbnailSource::PartialDecode,
        duration_secs: None,
        page_count: None,
    })
}

fn dynamic_from_fast_pixels(
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    pixels: Vec<u8>,
) -> Option<image::DynamicImage> {
    match pixel_format {
        PixelFormat::L8 => {
            let img = image::GrayImage::from_raw(width, height, pixels)?;
            Some(image::DynamicImage::ImageLuma8(img))
        }
        PixelFormat::RGB24 => {
            let img = image::RgbImage::from_raw(width, height, pixels)?;
            Some(image::DynamicImage::ImageRgb8(img))
        }
        PixelFormat::CMYK32 => {
            let rgb = cmyk_to_rgb(&pixels);
            let img = image::RgbImage::from_raw(width, height, rgb)?;
            Some(image::DynamicImage::ImageRgb8(img))
        }
        PixelFormat::L16 => {
            if !pixels.len().is_multiple_of(2) {
                return None;
            }
            let gray: Vec<u8> = pixels
                .as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| chunk[0])
                .collect();
            let img = image::GrayImage::from_raw(width, height, gray)?;
            Some(image::DynamicImage::ImageLuma8(img))
        }
    }
}

fn cmyk_to_rgb(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len().saturating_sub(input.len() / 4));

    for pixel in input.as_chunks::<4>().0 {
        let c = pixel[0] as f32 / 255.0;
        let m = pixel[1] as f32 / 255.0;
        let y = pixel[2] as f32 / 255.0;
        let k = pixel[3] as f32 / 255.0;

        let c = c * (1.0 - k) + k;
        let m = m * (1.0 - k) + k;
        let y = y * (1.0 - k) + k;

        output.push(((1.0 - c) * 255.0) as u8);
        output.push(((1.0 - m) * 255.0) as u8);
        output.push(((1.0 - y) * 255.0) as u8);
    }

    output
}

fn encode_thumbnail_jpeg_fast(img: &image::DynamicImage) -> Option<Vec<u8>> {
    // Thumbnails favor speed; preview quality is handled by the preview pipeline.
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 60);
    encoder.encode_image(img).ok()?;
    Some(out)
}

fn read_head(path: &Path, max_len: usize) -> Option<Vec<u8>> {
    let mut file = crate::io::open_media(path).ok()?;
    let mut buf = vec![0u8; max_len];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JPEG whose APP1 Exif segment carries `thumbnail` as its only IFD0 entry pair.
    fn jpeg_with_exif_thumbnail(thumbnail: &[u8], orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        let thumbnail_offset = 8 + 2 + 3 * 12 + 4;
        for (tag, value) in [
            (0x0112u16, u32::from(orientation)),
            (0x0201, thumbnail_offset as u32),
            (0x0202, thumbnail.len() as u32),
        ] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&4u16.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(thumbnail);

        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    fn encoded_jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut bytes)
            .encode_image(&image)
            .expect("encode test JPEG");
        bytes
    }

    #[test]
    fn embedded_exif_thumbnail_is_read_through_the_tiff_slice() {
        let thumbnail = encoded_jpeg(16, 16);
        let result = extract_embedded_jpeg_thumbnail(&jpeg_with_exif_thumbnail(&thumbnail, 1), 256)
            .expect("embedded preview");
        assert_eq!(result.source, ThumbnailSource::EmbeddedPreview);
        assert_eq!((result.width, result.height), (16, 16));
        assert_eq!(result.data, thumbnail);
    }

    /// SOF8 segment declaring `width`x`height` with three 1x1 components and
    /// no scan data: enough for the header-only `read_info` probe.
    fn jpeg_declaring(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0];
        bytes.extend_from_slice(&17u16.to_be_bytes());
        bytes.push(8);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(3);
        for id in [1u8, 2, 3] {
            bytes.extend_from_slice(&[id, 0x11, 0]);
        }
        bytes
    }

    /// Reader that records any read starting at or past `limit` bytes and
    /// fails it, so a test can prove decoding stopped at the header instead
    /// of merely failing later on missing scan data.
    struct HeaderBoundedReader {
        inner: std::io::Cursor<Vec<u8>>,
        limit: u64,
        exceeded: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl std::io::Read for HeaderBoundedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let position = self.inner.position();
            if position >= self.limit {
                self.exceeded.set(true);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "read past header",
                ));
            }
            let allowed = (self.limit - position) as usize;
            let take = buf.len().min(allowed);
            self.inner.read(&mut buf[..take])
        }
    }

    fn decode_header_only(width: u16, height: u16) -> (Option<ThumbnailResult>, bool) {
        let header = jpeg_declaring(width, height);
        let exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
        let reader = HeaderBoundedReader {
            limit: header.len() as u64,
            inner: std::io::Cursor::new(header),
            exceeded: exceeded.clone(),
        };
        let result = decode_and_resize_fast(reader, 512, None);
        (result, exceeded.get())
    }

    #[test]
    fn oversized_declared_jpeg_is_refused_before_scan_decode() {
        // 65535x65535 exceeds the shared 128M-pixel preview ceiling despite
        // fitting each edge. Both outcomes are `None` (the fixture has no
        // scan), so the reader bound is what proves up-front refusal: with
        // the guard removed the decoder proceeds into scan decoding and
        // reads past the header.
        let (result, exceeded) = decode_header_only(65535, 65535);
        assert!(result.is_none());
        assert!(!exceeded, "decoder read past the SOF header");
    }

    #[test]
    fn embedded_thumbnail_applies_container_orientation() {
        // Outer JPEG carries Orientation 6 in its primary IFD; the embedded
        // 24x16 preview is stored unrotated and has no EXIF of its own. Even
        // though it fits the requested size, passthrough would display it
        // sideways, so extraction must return the rotated (16x24) preview.
        let outer = jpeg_with_exif_thumbnail(&encoded_jpeg(24, 16), 6);
        let result = extract_embedded_jpeg_thumbnail(&outer, 512).expect("embedded preview");
        assert_eq!((result.width, result.height), (16, 24));
        assert_eq!(result.source, ThumbnailSource::EmbeddedPreview);
    }

    #[test]
    fn fast_jpeg_applies_embedded_icc_profile() {
        let image = image::RgbImage::from_pixel(32, 16, image::Rgb([200, 50, 50]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode solid jpeg");
        let tagged = crate::test_fixtures::jpeg_with_icc_profile(
            bytes.clone(),
            &crate::test_fixtures::display_p3_icc_profile(),
        );
        let center = |data: &[u8]| {
            let decoded = image::load_from_memory(data)
                .expect("decode fast result")
                .to_rgb8();
            *decoded.get_pixel(decoded.width() / 2, decoded.height() / 2)
        };
        let control = center(
            &decode_and_resize_fast_jpeg(&bytes, 512, None)
                .expect("untagged fast decode")
                .data,
        );
        let result = center(
            &decode_and_resize_fast_jpeg(&tagged, 512, None)
                .expect("tagged fast decode")
                .data,
        );
        assert!(
            result[0] > control[0] + 5 && result[1] < control[1],
            "embedded P3 profile not applied on fast path: tagged {result:?} vs control {control:?}"
        );
    }

    #[test]
    fn fast_jpeg_applies_exif_orientation() {
        // Stored pixels: left half red, right half blue.
        let image = image::RgbImage::from_fn(32, 16, |x, _| {
            if x < 16 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode halves jpeg");

        // Orientation 2 (flip horizontal): the halves swap sides.
        let flipped = crate::test_fixtures::jpeg_with_orientation(bytes.clone(), 2);
        let result = decode_and_resize_fast_jpeg(&flipped, 512, None).expect("flipped decode");
        let decoded = image::load_from_memory(&result.data)
            .expect("decode flipped result")
            .to_rgb8();
        let left = decoded.get_pixel(2, 8);
        let right = decoded.get_pixel(29, 8);
        assert!(
            left[2] > left[0],
            "left half should be blue after flip: {left:?}"
        );
        assert!(
            right[0] > right[2],
            "right half should be red after flip: {right:?}"
        );

        // Orientation 6 (rotate 90 clockwise): dimensions swap.
        let rotated = crate::test_fixtures::jpeg_with_orientation(bytes, 6);
        let result = decode_and_resize_fast_jpeg(&rotated, 512, None).expect("rotated decode");
        assert_eq!((result.width, result.height), (16, 32));
    }

    #[test]
    fn within_ceiling_declared_jpeg_reaches_scan_decode() {
        // Control for the bound above: the same header shape within the
        // ceiling passes the guard and only fails when scan decoding reads
        // past the header for data that is not there.
        let (result, exceeded) = decode_header_only(64, 64);
        assert!(result.is_none());
        assert!(exceeded, "decoder did not reach scan decoding");
    }

    #[test]
    fn embedded_preview_preflight_avoids_whole_file_admission() {
        let thumbnail = encoded_jpeg(16, 16);
        let mut source = jpeg_with_exif_thumbnail(&thumbnail, 1);
        source.resize(JPEG_EXIF_SCAN_BYTES * 2 + 1, 0);
        let file = tempfile::Builder::new()
            .suffix(".jpg")
            .tempfile()
            .expect("temporary JPEG");
        std::fs::write(file.path(), source).expect("write JPEG");
        let budget = Arc::new(MemoryBudget::new(JPEG_EXIF_SCAN_BYTES * 2));

        let plan = path_memory_plan(file.path(), 256);
        let JpegPathMemoryPlan::Embedded(thumbnail) = plan else {
            panic!("embedded thumbnail should avoid whole-file admission");
        };
        assert_eq!(thumbnail.source, ThumbnailSource::EmbeddedPreview);
        assert_eq!((thumbnail.width, thumbnail.height), (16, 16));
        assert_eq!(budget.allocated_bytes(), 0);

        let result = extract_jpeg_thumbnail_from_path_with_budget(file.path(), 256, None, &budget)
            .expect("embedded preview remains available above the whole-file cap");
        assert_eq!(result.source, ThumbnailSource::EmbeddedPreview);
        assert_eq!(budget.allocated_bytes(), 0);
    }
}
