//! Decoders for formats which are not handled by `image`'s normal reader.
//!
//! Keep the dispatch signature-based so remote objects work even when their
//! name or Content-Type is missing or incorrect.

use image::DynamicImage;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

mod jpeg2000;

use jpeg2000::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModernFormat {
    Avif,
    Jpeg2000,
    JpegXr,
    JpegXl,
    Heic,
}

pub(crate) fn decode_path_with_budget(
    path: &Path,
    max_dimension: u32,
    input_permit: Option<MemoryBudgetPermit>,
    budget: &Arc<MemoryBudget>,
) -> Option<DynamicImage> {
    if !path_requires_full_input(path) {
        return None;
    }
    match input_permit {
        Some(permit) => {
            let data = crate::io::read_media_with_permit(path, &permit).ok()?;
            decode_bytes(&data, max_dimension)
        }
        None => {
            let data = crate::io::read_media_with_budget(path, budget).ok()?;
            decode_bytes(&data, max_dimension)
        }
    }
}

pub(crate) fn path_requires_full_input(path: &Path) -> bool {
    if MediaFormat::from_path(path) == Some(MediaFormat::ModernImage) {
        return true;
    }
    let Ok(mut file) = crate::io::open_media(path) else {
        return false;
    };
    let mut header = [0u8; 64 * 1024];
    let Ok(length) = file.read(&mut header) else {
        return false;
    };
    detect(&header[..length]).is_some()
}

pub(crate) fn decode_bytes(data: &[u8], max_dimension: u32) -> Option<DynamicImage> {
    match detect(data)? {
        ModernFormat::Avif => decode_avif(data),
        ModernFormat::Jpeg2000 => decode_jpeg2000(data),
        ModernFormat::JpegXr => decode_jpeg_xr(data),
        ModernFormat::JpegXl => decode_jpeg_xl(data),
        ModernFormat::Heic => decode_heic(data, max_dimension),
    }
}

pub(crate) fn ffmpeg_extension(data: &[u8]) -> Option<&'static str> {
    match detect(data) {
        Some(ModernFormat::Avif) => Some("avif"),
        Some(ModernFormat::Jpeg2000) => Some("jp2"),
        Some(ModernFormat::JpegXr) => Some("jxr"),
        Some(ModernFormat::JpegXl) => Some("jxl"),
        Some(ModernFormat::Heic) => Some("heic"),
        None => None,
    }
}

fn detect(data: &[u8]) -> Option<ModernFormat> {
    if is_avif_container(data) {
        return Some(ModernFormat::Avif);
    }
    if data.starts_with(&[0xff, 0x4f, 0xff, 0x51])
        || data.starts_with(&[0, 0, 0, 12, b'j', b'P', b' ', b' ', 13, 10, 0x87, 10])
    {
        return Some(ModernFormat::Jpeg2000);
    }
    if data.starts_with(&[0xff, 0x0a])
        || data.starts_with(&[0, 0, 0, 12, b'J', b'X', b'L', b' ', 13, 10, 0x87, 10])
    {
        return Some(ModernFormat::JpegXl);
    }
    // JPEG XR uses a little-endian TIFF-like header. The bundled decoder only
    // accepts `II`; a big-endian `MM` signature is not a supported JPEG XR file
    // and must not be handed to the native decoder.
    if data.starts_with(&[b'I', b'I', 0xbc, 0x01]) {
        return Some(ModernFormat::JpegXr);
    }
    if is_heic_container(data) {
        return Some(ModernFormat::Heic);
    }
    None
}

fn is_heic_container(data: &[u8]) -> bool {
    // Major and compatible brands used by HEVC-based HEIF still images.
    // `mif1`/`msf1` alone are generic, so require an HEVC-specific brand.
    has_ftyp_brand(
        data,
        &[
            *b"heic", *b"heix", *b"hevc", *b"hevx", *b"heim", *b"heis", *b"hevm", *b"hevs",
        ],
    )
}

fn is_avif_container(data: &[u8]) -> bool {
    has_ftyp_brand(data, &[*b"avif", *b"avis"])
}

fn has_ftyp_brand(data: &[u8], expected: &[[u8; 4]]) -> bool {
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return false;
    }

    let (box_size, brand_offset) = match u32::from_be_bytes([data[0], data[1], data[2], data[3]]) {
        0 => (data.len(), 8),
        1 if data.len() >= 24 => {
            let large_size = u64::from_be_bytes([
                data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
            ]);
            let Ok(box_size) = usize::try_from(large_size) else {
                return false;
            };
            (box_size, 16)
        }
        1 => return false,
        size => (size as usize, 8),
    };
    let box_end = box_size.min(data.len());
    if box_end < brand_offset + 8 {
        return false;
    }

    let major = &data[brand_offset..brand_offset + 4];
    if expected.iter().any(|brand| major == brand) {
        return true;
    }

    // Skip the 4-byte minor version between the major and compatible brands.
    data[brand_offset + 8..box_end]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|brand| expected.iter().any(|expected| brand == expected))
}

// Rare legacy decoders stay out of hot preview text in the fat-LTO
// single-codegen-unit release build. The JPEG 2000 decoder stays in line:
// marking it cold regressed paired JPEG latency in exact-SHA CI.
#[cold]
#[inline(never)]
fn decode_avif(data: &[u8]) -> Option<DynamicImage> {
    // The bounded native parser accepts one still av01 item. AVIS movie
    // containers are refused here; `image_generic` then falls back to ffmpeg
    // (via the still-detected `avif` extension) or the OS API for them.
    avif_rust::parse_native_info(data, &avif_limits(data.len())).ok()?;
    let decoded = avif_rust::image_from_bytes(data).ok()?;
    let width = u32::try_from(decoded.width).ok()?;
    let height = u32::try_from(decoded.height).ok()?;
    image::RgbaImage::from_raw(width, height, decoded.rgba).map(DynamicImage::ImageRgba8)
}

#[cold]
#[inline(never)]
fn decode_jpeg_xl(data: &[u8]) -> Option<DynamicImage> {
    use image::ImageDecoder;

    let mut decoder = jxl_oxide::integration::JxlDecoder::new(Cursor::new(data)).ok()?;
    let (width, height) = decoder.dimensions();
    jxl_preallocation_allowed(width, height, decoder.total_bytes()).ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(JXL_MAX_ALLOC_BYTES);
    decoder.set_limits(limits).ok()?;
    DynamicImage::from_decoder(decoder).ok()
}

// These are Iris preview policy ceilings. heif-oxide still enforces its own
// per-picture HEVC cap, so `max_pixels` cannot raise that format limit.
fn heic_limits() -> heif_oxide::Limits {
    let mut limits = heif_oxide::Limits::default();
    limits.max_pixels = 100_000_000;
    limits.max_grid_tiles = 1024;
    limits.max_item_payload_bytes = 256 * 1024 * 1024;
    limits.max_picture_memory_bytes = 512 * 1024 * 1024;
    limits
}

#[cold]
#[inline(never)]
fn decode_heic(data: &[u8], max_dimension: u32) -> Option<DynamicImage> {
    let limits = heic_limits();
    if let Ok(Some(thumbnail)) =
        heif_oxide::decode_thumbnail_with(data, max_dimension.max(1), &limits)
    {
        if let Some(image) = heic_to_dynamic(thumbnail) {
            return Some(image);
        }
    }

    let decoded = heif_oxide::decode_bytes_with(data, &limits).ok()?;
    heic_to_dynamic(decoded)
}

fn heic_to_dynamic(decoded: heif_oxide::DecodedImage) -> Option<DynamicImage> {
    let rgba = image::RgbaImage::from_raw(decoded.width, decoded.height, decoded.to_rgba8())?;
    Some(DynamicImage::ImageRgba8(rgba))
}

// Preview policy ceilings shared by the preview decoders (modern formats and
// the ffmpeg keyframe fallback): check the declared dimensions before a decode
// path allocates for them. The dimension cap is also jxrlib's intrinsic 16-bit
// truncation limit.
pub(crate) const PREVIEW_MAX_DIMENSION: u32 = 65_535;
pub(crate) const PREVIEW_MAX_PIXELS: u64 = 128_000_000;

// 1 GiB bounds the JXL output buffer regardless of the pixel format declared
// by the header. jxl-oxide scratch is limited separately below; neither limit
// is a guarantee about total process memory.
const JXL_MAX_ALLOC_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum JxlPreallocationRejection {
    Dimensions,
    OutputBuffer,
}

// Keep the two header-only guards together so each can be tested with metadata
// alone, without allocating a decoded image.
fn jxl_preallocation_allowed(
    width: u32,
    height: u32,
    total_bytes: u64,
) -> Result<(), JxlPreallocationRejection> {
    if !preview_dimensions_supported(width, height) {
        return Err(JxlPreallocationRejection::Dimensions);
    }
    // `image` allocates the output buffer from total_bytes() without consulting
    // Limits::max_alloc, and high-bit-depth pixels can need 16 bytes each.
    if total_bytes > JXL_MAX_ALLOC_BYTES {
        return Err(JxlPreallocationRejection::OutputBuffer);
    }
    Ok(())
}

pub(crate) fn preview_dimensions_supported(width: u32, height: u32) -> bool {
    width != 0
        && height != 0
        && width <= PREVIEW_MAX_DIMENSION
        && height <= PREVIEW_MAX_DIMENSION
        && u64::from(width)
            .checked_mul(u64::from(height))
            .is_some_and(|pixels| pixels <= PREVIEW_MAX_PIXELS)
}

/// AVIF preview ceilings: the shared geometry caps plus HEIF-sized metadata
/// budgets, because the container parser reads untrusted box sizes. The bounded
/// parse checks the `ispe` declaration, so oversized images are rejected before
/// the decoder allocates pixel buffers.
fn avif_limits(input_bytes: usize) -> avif_rust::NativeDecodeLimits {
    avif_rust::NativeDecodeLimits::new(
        input_bytes,
        PREVIEW_MAX_DIMENSION as usize,
        PREVIEW_MAX_DIMENSION as usize,
        PREVIEW_MAX_PIXELS as usize,
        (PREVIEW_MAX_PIXELS as usize).saturating_mul(16),
        256 * 1024 * 1024,
        32 * 1024 * 1024,
        4096,
        4096,
        1024,
        8,
        1024,
    )
}

#[cold]
#[inline(never)]
fn decode_jpeg_xr(data: &[u8]) -> Option<DynamicImage> {
    use jpegxr::{Color, SampleDepth};

    // Parsing is header-only. Iris checks the declared size before asking the
    // facade to allocate decoded samples; the facade repeats the same ceilings
    // through jxr's DecodeLimits so both layers fail closed.
    let preview = jpegxr::Preview::parse(data).ok()?;
    let (width, height) = preview.dimensions();
    if !preview_dimensions_supported(width, height) {
        return None;
    }
    let limits = jpegxr::DecodeLimits {
        max_width: PREVIEW_MAX_DIMENSION,
        max_height: PREVIEW_MAX_DIMENSION,
        max_pixels: PREVIEW_MAX_PIXELS,
        ..jpegxr::DecodeLimits::default()
    };
    let decoded = preview.decode(limits).ok()?;

    let info = decoded.info;
    let pixels = decoded.samples;
    let stride = decoded.stride;
    let plane = Plane {
        data: &pixels,
        width,
        height,
        stride,
    };
    let mut rgba = match info.depth {
        SampleDepth::Bit1 => unpack_monochrome(&pixels, width, height, stride),
        SampleDepth::Rgb555 => map_pixels(plane, 2, |px| Some(rgb16(px, false))),
        SampleDepth::Rgb565 => map_pixels(plane, 2, |px| Some(rgb16(px, true))),
        SampleDepth::Rgb101010 => map_pixels(plane, 4, rgb101010),
        SampleDepth::Eight => unpack_channels(plane, &info, 1, |s| s[0], |s| s[0]),
        SampleDepth::Sixteen => {
            let to_u8 =
                |s: &[u8]| ((u32::from(u16::from_le_bytes([s[0], s[1]])) + 128) / 257) as u8;
            unpack_channels(plane, &info, 2, to_u8, to_u8)
        }
        SampleDepth::ThirtyTwoF if matches!(info.color, Color::Rgb | Color::Luma) => {
            let value = |s: &[u8]| f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
            // scRGB is linear and may exceed 1.0. Reinhard keeps HDR highlights visible.
            let tone_map = |s: &[u8]| {
                let linear = value(s).max(0.0);
                ((linear / (1.0 + linear)).powf(1.0 / 2.2) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            let alpha = |s: &[u8]| (value(s).clamp(0.0, 1.0) * 255.0) as u8;
            unpack_channels(plane, &info, 4, tone_map, alpha)
        }
        _ => None,
    }?;

    if info.premultiplied_alpha {
        unpremultiply_rgba(&mut rgba);
    }

    image::RgbaImage::from_raw(width, height, rgba).map(DynamicImage::ImageRgba8)
}

fn unpack_monochrome(data: &[u8], width: u32, height: u32, stride: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?,
    );
    for row in data.chunks_exact(stride).take(height as usize) {
        for x in 0..width as usize {
            let value = if row[x / 8] & (0x80 >> (x % 8)) == 0 {
                0
            } else {
                255
            };
            out.extend_from_slice(&[value, value, value, 255]);
        }
    }
    Some(out)
}

/// Decoded pixel rows as copied out of the decoder.
#[derive(Clone, Copy)]
struct Plane<'a> {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
}

/// Converts every `bytes_per_pixel`-wide pixel of each row to RGBA.
fn map_pixels(
    Plane {
        data,
        width,
        height,
        stride,
    }: Plane<'_>,
    bytes_per_pixel: usize,
    mut convert: impl FnMut(&[u8]) -> Option<[u8; 4]>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(
        (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?,
    );
    for row in data.chunks_exact(stride).take(height as usize) {
        for px in row.chunks_exact(bytes_per_pixel).take(width as usize) {
            out.extend_from_slice(&convert(px)?);
        }
    }
    Some(out)
}

fn rgb16(px: &[u8], rgb565: bool) -> [u8; 4] {
    let value = u16::from_le_bytes([px[0], px[1]]);
    let (r5, g, b5, gbits) = if rgb565 {
        ((value >> 11) & 31, (value >> 5) & 63, value & 31, 63)
    } else {
        ((value >> 10) & 31, (value >> 5) & 31, value & 31, 31)
    };
    [
        ((r5 * 255 + 15) / 31) as u8,
        ((g * 255 + gbits / 2) / gbits) as u8,
        ((b5 * 255 + 15) / 31) as u8,
        255,
    ]
}

fn rgb101010(px: &[u8]) -> Option<[u8; 4]> {
    let value = u32::from_le_bytes(px.try_into().ok()?);
    let scale = |component: u32| ((component * 255 + 511) / 1023) as u8;
    Some([
        scale((value >> 20) & 0x3ff),
        scale((value >> 10) & 0x3ff),
        scale(value & 0x3ff),
        255,
    ])
}

/// Gray, RGB(A) or CMYK(A) pixels whose channels are `unit` bytes wide; `color` and `alpha`
/// convert one channel to 8 bits.
fn unpack_channels(
    plane: Plane<'_>,
    info: &jpegxr::PixelInfo,
    unit: usize,
    color: impl Fn(&[u8]) -> u8,
    alpha: impl Fn(&[u8]) -> u8,
) -> Option<Vec<u8>> {
    use jpegxr::Color;
    let channels = info.channels;
    if channels == 0 || channels > 5 {
        return None;
    }
    let bytes_per_pixel = info.bits_per_pixel.checked_add(7)? / 8;
    map_pixels(plane, bytes_per_pixel, |px| {
        let channel = |index: usize| px.get(index * unit..(index + 1) * unit);
        let c = |index: usize| channel(index).map(&color);
        Some(match info.color {
            Color::Luma => {
                let y = c(0)?;
                let a = if info.has_alpha && channels >= 2 {
                    channel(1).map(&alpha)?
                } else {
                    255
                };
                [y, y, y, a]
            }
            Color::Rgb if channels >= 3 => {
                let (r, b) = if info.bgr { (2, 0) } else { (0, 2) };
                let a = if info.has_alpha {
                    channel(channels - 1).map(&alpha)?
                } else {
                    255
                };
                [c(r)?, c(1)?, c(b)?, a]
            }
            Color::Cmyk if channels >= 4 => {
                let k = 255 - u16::from(c(3)?);
                let convert =
                    |component: u8| (((255 - u16::from(component)) * k + 127) / 255) as u8;
                let a = if info.has_alpha && channels >= 5 {
                    channel(4).map(&alpha)?
                } else {
                    255
                };
                [convert(c(0)?), convert(c(1)?), convert(c(2)?), a]
            }
            _ => return None,
        })
    })
}

fn unpremultiply_rgba(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = pixel[3] as u32;
        if alpha == 0 || alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests;
