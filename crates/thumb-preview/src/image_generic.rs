use crate::encoded::{
    can_passthrough_encoded_image, passthrough_encoded_image, probe_encoded_image_bytes,
    probe_encoded_image_path, EncodedImageInfo,
};
use crate::pipeline::{MediaInput, MEDIA_DECODER};
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// A decoder panic rejects only this preview; it cannot unwind into the file browser.
fn contain_decoder_panic<T>(decode: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)).unwrap_or(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodeBudgetRefusal;

struct DecodedGenericImage {
    image: image::DynamicImage,
    icc_profile: Option<Vec<u8>>,
    _permit: Option<MemoryBudgetPermit>,
}

pub(crate) struct GenericDecodeReservation {
    bytes: usize,
    permit: MemoryBudgetPermit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImagePathMemoryPlan {
    BufferedInput(usize),
    DecodedPixels(usize),
    Streaming,
}

impl GenericDecodeReservation {
    pub(crate) fn new(bytes: usize, permit: MemoryBudgetPermit) -> Self {
        Self { bytes, permit }
    }
}

/// Standard formats go through `image`; AVIF, JPEG 2000/XR/XL and HEIC use the shared decoders.
/// The image is fully decoded, resized and re-encoded as JPEG.
pub fn extract_image_thumbnail(file_path: &Path, hint: &ThumbnailHint) -> Option<ThumbnailResult> {
    image_path(
        file_path,
        hint,
        &CancellationToken::new(),
        MediaInput::Local,
    )
}

pub(crate) fn image_path(
    file_path: &Path,
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
) -> Option<ThumbnailResult> {
    image_path_with_reservation(file_path, hint, cancel, input, None)
}

pub(crate) fn image_path_with_reservation(
    file_path: &Path,
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
    reservation: Option<GenericDecodeReservation>,
) -> Option<ThumbnailResult> {
    image_path_with_memory_reservations(
        file_path,
        hint,
        cancel,
        input,
        reservation,
        None,
        &MemoryBudget::global(),
    )
}

pub(crate) fn image_path_with_memory_reservations(
    file_path: &Path,
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
    reservation: Option<GenericDecodeReservation>,
    input_permit: Option<MemoryBudgetPermit>,
    budget: &Arc<MemoryBudget>,
) -> Option<ThumbnailResult> {
    contain_decoder_panic(|| {
        extract_image_thumbnail_inner(
            file_path,
            hint,
            cancel,
            input,
            reservation,
            input_permit,
            budget,
        )
    })
}

fn extract_image_thumbnail_inner(
    file_path: &Path,
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
    reservation: Option<GenericDecodeReservation>,
    input_permit: Option<MemoryBudgetPermit>,
    budget: &Arc<MemoryBudget>,
) -> Option<ThumbnailResult> {
    let mut input_permit = input_permit;
    if let Some(info) = probe_encoded_image_path(file_path) {
        if can_passthrough_encoded_image(&info, hint.max_dimension, &hint.preferred_formats) {
            let bytes = match input_permit.take() {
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
                let thumbnail =
                    passthrough_encoded_image(bytes, info, ThumbnailSource::OriginalEncoded);
                drop(permit);
                return Some(thumbnail);
            }
        }
    }

    match decode_generic_image_path_with_reservation(file_path, Some(budget), reservation) {
        Ok(Some(decoded)) => {
            let DecodedGenericImage {
                image,
                icc_profile,
                _permit,
            } = decoded;
            return encode_resized_image(
                image,
                icc_profile.as_deref(),
                hint.max_dimension,
                Some(file_path),
            );
        }
        Err(_) => return None,
        Ok(None) => {}
    }
    debug!(
        "generic image decode failed for {:?}, trying modern image decoders",
        file_path
    );

    if let Some(img) = crate::modern_image::decode_path_with_budget(
        file_path,
        hint.max_dimension,
        input_permit,
        budget,
    ) {
        return encode_resized_image(img, None, hint.max_dimension, Some(file_path));
    }

    still_fallback(file_path, hint.max_dimension, cancel, input)
}

fn still_fallback(
    path: &Path,
    edge: u32,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
) -> Option<ThumbnailResult> {
    if !cfg!(any(feature = "video", target_os = "macos", windows))
        || cancel.is_cancelled()
        || !path.is_file()
    {
        return None;
    }
    if let Some(worker) = MEDIA_DECODER.get() {
        return worker(
            iris_core_domain::media::MediaFormat::Image,
            path,
            Some(edge),
            cancel,
            input,
        )
        .1;
    }
    decode_native_still(path, edge)
}

/// Called in the desktop worker only after the shared image decoders declined.
pub fn decode_native_still(path: &Path, edge: u32) -> Option<ThumbnailResult> {
    crate::video::extract_still_thumbnail(path, edge).or_else(|| native_decode(path, edge))
}

/// OS-native decoding: ImageIO on macOS, WIC on Windows, `None` on Linux.
fn native_decode(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
    #[cfg(target_os = "macos")]
    {
        macos_imageio::decode_with_imageio(file_path, max_dimension)
    }
    #[cfg(target_os = "windows")]
    {
        windows_wic::decode_with_wic(file_path, max_dimension)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (file_path, max_dimension);
        None
    }
}

pub fn extract_image_thumbnail_from_bytes(
    data: &[u8],
    hint: &ThumbnailHint,
) -> Option<ThumbnailResult> {
    image_bytes(data, hint, &CancellationToken::new())
}

pub(crate) fn image_bytes(
    data: &[u8],
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
) -> Option<ThumbnailResult> {
    image_bytes_with_budget(data, hint, cancel, &MemoryBudget::global())
        .ok()
        .flatten()
}

pub(crate) fn image_bytes_with_budget(
    data: &[u8],
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    budget: &Arc<MemoryBudget>,
) -> Result<Option<ThumbnailResult>, DecodeBudgetRefusal> {
    image_bytes_inner(data, hint, cancel, Some(budget), None)
}

pub(crate) fn image_bytes_with_reservation(
    data: &[u8],
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    reservation: GenericDecodeReservation,
) -> Result<Option<ThumbnailResult>, DecodeBudgetRefusal> {
    image_bytes_inner(data, hint, cancel, None, Some(reservation))
}

fn image_bytes_inner(
    data: &[u8],
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    budget: Option<&Arc<MemoryBudget>>,
    reservation: Option<GenericDecodeReservation>,
) -> Result<Option<ThumbnailResult>, DecodeBudgetRefusal> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_image_thumbnail_from_bytes_inner(data, hint, cancel, budget, reservation)
    }))
    .unwrap_or(Ok(None))
}

fn extract_image_thumbnail_from_bytes_inner(
    data: &[u8],
    hint: &ThumbnailHint,
    cancel: &CancellationToken,
    budget: Option<&Arc<MemoryBudget>>,
    reservation: Option<GenericDecodeReservation>,
) -> Result<Option<ThumbnailResult>, DecodeBudgetRefusal> {
    if let Some(info) = probe_passthrough_candidate(data, hint) {
        return Ok(Some(passthrough_encoded_image(
            data.to_vec(),
            info,
            ThumbnailSource::OriginalEncoded,
        )));
    }

    if let Some(decoded) = decode_generic_image_bytes_with_reservation(data, budget, reservation)? {
        let DecodedGenericImage {
            image,
            icc_profile,
            _permit,
        } = decoded;
        return Ok(encode_resized_image(
            image,
            icc_profile.as_deref(),
            hint.max_dimension,
            None,
        ));
    }

    if let Some(image) = crate::modern_image::decode_bytes(data, hint.max_dimension) {
        return Ok(encode_resized_image(image, None, hint.max_dimension, None));
    }

    let Some(extension) = crate::modern_image::ffmpeg_extension(data) else {
        return Ok(None);
    };
    Ok(still_from_bytes(
        data,
        extension,
        hint.max_dimension,
        cancel,
    ))
}

/// Share a single parent-owned file between FFmpeg and the OS fallback.
pub fn still_from_bytes(
    data: &[u8],
    extension: &str,
    edge: u32,
    cancel: &CancellationToken,
) -> Option<ThumbnailResult> {
    use std::io::Write;
    if cancel.is_cancelled() || !cfg!(any(feature = "video", target_os = "macos", windows)) {
        return None;
    }
    let mut file = tempfile::Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile()
        .ok()?;
    file.write_all(data).ok()?;
    file.flush().ok()?;
    still_fallback(file.path(), edge, cancel, MediaInput::Temporary)
}

pub fn probe_passthrough_candidate(data: &[u8], hint: &ThumbnailHint) -> Option<EncodedImageInfo> {
    let info = probe_encoded_image_bytes(data)?;
    can_passthrough_encoded_image(&info, hint.max_dimension, &hint.preferred_formats)
        .then_some(info)
}

/// Reader limits for the generic `image` decoders: the crate-default allocation
/// budget plus the shared preview per-edge ceiling, so a decoder that consults
/// its limits refuses oversized declarations before allocating pixel buffers.
fn generic_image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(crate::modern_image::PREVIEW_MAX_DIMENSION);
    limits.max_image_height = Some(crate::modern_image::PREVIEW_MAX_DIMENSION);
    limits
}

fn decoded_pixel_reservation_bytes(
    decoded_bytes: u64,
    orientation: image::metadata::Orientation,
) -> Result<usize, DecodeBudgetRefusal> {
    let copies_for_orientation = matches!(
        orientation,
        image::metadata::Orientation::Rotate90
            | image::metadata::Orientation::Rotate270
            | image::metadata::Orientation::Rotate90FlipH
            | image::metadata::Orientation::Rotate270FlipH
    );
    decoded_bytes
        .checked_mul(if copies_for_orientation { 2 } else { 1 })
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or(DecodeBudgetRefusal)
}

/// Decodes with the container's declared EXIF orientation baked into the
/// pixels. Re-encoded thumbnails carry no EXIF, so without this portrait
/// phone/camera photos would display sideways even though passthrough
/// originals (which keep their EXIF) rotate correctly in the viewer.
fn decode_applied_orientation<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
    limits: &mut image::Limits,
    budget: Option<&Arc<MemoryBudget>>,
    reservation: Option<GenericDecodeReservation>,
) -> Result<Option<DecodedGenericImage>, DecodeBudgetRefusal> {
    use image::ImageDecoder as _;
    let Ok(mut decoder) = reader.into_decoder() else {
        return if reservation.is_some() {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    let decoded_bytes = decoder.total_bytes();
    // `ImageReader::decode` refuses buffers past its allocation budget before
    // decoding; `into_decoder` alone does not, so keep that format-specific check.
    if limits.reserve(decoded_bytes).is_err() {
        return if budget.is_some() || reservation.is_some() {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let reservation_bytes = decoded_pixel_reservation_bytes(decoded_bytes, orientation)?;
    let had_reservation = reservation.is_some();
    let permit = match reservation {
        Some(reservation) => {
            if reservation_bytes > reservation.bytes {
                return Err(DecodeBudgetRefusal);
            }
            Some(reservation.permit)
        }
        // Synchronous entry points cannot wait; the async pipeline passes a held reservation.
        None => match budget {
            Some(budget) => Some(
                budget
                    .try_acquire(reservation_bytes)
                    .ok_or(DecodeBudgetRefusal)?,
            ),
            None => None,
        },
    };
    let icc_profile = decoder.icc_profile().ok().flatten();
    let Ok(mut image) = image::DynamicImage::from_decoder(decoder) else {
        return if had_reservation {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    image.apply_orientation(orientation);
    Ok(Some(DecodedGenericImage {
        image,
        icc_profile,
        _permit: permit,
    }))
}

/// Upper bound on embedded ICC profiles parsed for preview rendering.
/// Display profiles are far smaller; the cap bounds parse cost on
/// untrusted renditions before `moxcms` sees the bytes.
const MAX_EMBEDDED_ICC_BYTES: usize = 1024 * 1024;

/// Re-expresses `rgb` from its embedded ICC profile as sRGB, the untagged
/// space every downstream consumer assumes. Absent, oversized or unparsable
/// profiles (and any transform failure) leave the pixels untouched, so a
/// malformed profile degrades to today's untagged rendering.
pub(crate) fn apply_embedded_icc_to_srgb(rgb: &mut image::RgbImage, profile: Option<&[u8]>) {
    let Some(profile) = profile.filter(|p| !p.is_empty() && p.len() <= MAX_EMBEDDED_ICC_BYTES)
    else {
        return;
    };
    let Ok(source) = moxcms::ColorProfile::new_from_slice(profile) else {
        return;
    };
    transform_rgb_profile_to_srgb(rgb, &source);
}

fn transform_rgb_profile_to_srgb(rgb: &mut image::RgbImage, source: &moxcms::ColorProfile) {
    let Ok(transform) = source.create_transform_8bit(
        moxcms::Layout::Rgb,
        &moxcms::ColorProfile::new_srgb(),
        moxcms::Layout::Rgb,
        moxcms::TransformOptions::default(),
    ) else {
        return;
    };
    let src = rgb.as_raw().clone();
    let mut dst = vec![0u8; src.len()];
    if transform.transform(&src, &mut dst).is_err() {
        return;
    }
    for (pixel, converted) in rgb.pixels_mut().zip(dst.as_chunks::<3>().0) {
        pixel.0 = [converted[0], converted[1], converted[2]];
    }
}

/// Computes the exact generic decoder output reservation without allocating pixels.
pub(crate) fn path_memory_plan(
    file_path: &Path,
    hint: &ThumbnailHint,
    budget_cap: usize,
) -> Result<ImagePathMemoryPlan, DecodeBudgetRefusal> {
    if let Some(info) = probe_encoded_image_path(file_path) {
        if can_passthrough_encoded_image(&info, hint.max_dimension, &hint.preferred_formats) {
            if let Ok(bytes) = crate::io::media_size(file_path) {
                if bytes <= budget_cap {
                    return Ok(ImagePathMemoryPlan::BufferedInput(bytes));
                }
                if let Some(bytes) =
                    generic_decode_reservation_bytes_for_decode_from_path(file_path)?
                {
                    return Ok(ImagePathMemoryPlan::DecodedPixels(bytes));
                }
                return Ok(ImagePathMemoryPlan::Streaming);
            }
        }
    }

    if let Some(bytes) = generic_decode_reservation_bytes_for_decode_from_path(file_path)? {
        return Ok(ImagePathMemoryPlan::DecodedPixels(bytes));
    }
    if crate::modern_image::path_requires_full_input(file_path) {
        return Ok(buffered_input_or_streaming(file_path, budget_cap));
    }
    Ok(ImagePathMemoryPlan::Streaming)
}

fn buffered_input_or_streaming(file_path: &Path, budget_cap: usize) -> ImagePathMemoryPlan {
    crate::io::media_size(file_path)
        .ok()
        .filter(|bytes| *bytes <= budget_cap)
        .map_or(
            ImagePathMemoryPlan::Streaming,
            ImagePathMemoryPlan::BufferedInput,
        )
}

fn generic_decode_reservation_bytes_for_decode_from_path(
    file_path: &Path,
) -> Result<Option<usize>, DecodeBudgetRefusal> {
    let Some(header_reader) = crate::io::image_reader(file_path) else {
        return Ok(None);
    };
    let Ok((width, height)) = header_reader.into_dimensions() else {
        return Ok(None);
    };
    if !crate::modern_image::preview_dimensions_supported(width, height) {
        return Ok(None);
    }
    crate::io::image_reader(file_path)
        .map(generic_decoder_reservation_bytes)
        .unwrap_or(Ok(None))
}

/// Computes the exact generic decoder output reservation without allocating pixels.
pub(crate) fn generic_decode_reservation_bytes_from_data(
    data: &[u8],
    hint: &ThumbnailHint,
) -> Result<Option<usize>, DecodeBudgetRefusal> {
    if probe_passthrough_candidate(data, hint).is_some() {
        return Ok(None);
    }
    let Ok(header_reader) =
        image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
    else {
        return Ok(None);
    };
    let Ok((width, height)) = header_reader.into_dimensions() else {
        return Ok(None);
    };
    if !crate::modern_image::preview_dimensions_supported(width, height) {
        return Ok(None);
    }
    let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
    else {
        return Ok(None);
    };
    generic_decoder_reservation_bytes(reader)
}

fn generic_decoder_reservation_bytes<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
) -> Result<Option<usize>, DecodeBudgetRefusal> {
    use image::ImageDecoder as _;
    let mut reader = reader;
    let mut limits = generic_image_limits();
    reader.limits(limits.clone());
    let Ok(mut decoder) = reader.into_decoder() else {
        return Ok(None);
    };
    let decoded_bytes = decoder.total_bytes();
    if limits.reserve(decoded_bytes).is_err() {
        return Err(DecodeBudgetRefusal);
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    decoded_pixel_reservation_bytes(decoded_bytes, orientation).map(Some)
}

fn decode_generic_image_path_with_reservation(
    file_path: &Path,
    budget: Option<&Arc<MemoryBudget>>,
    reservation: Option<GenericDecodeReservation>,
) -> Result<Option<DecodedGenericImage>, DecodeBudgetRefusal> {
    let held = reservation.is_some();
    let Some(header_reader) = crate::io::image_reader(file_path) else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    let Ok((width, height)) = header_reader.into_dimensions() else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    if !crate::modern_image::preview_dimensions_supported(width, height) {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    }
    let Some(mut reader) = crate::io::image_reader(file_path) else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    let mut limits = generic_image_limits();
    reader.limits(limits.clone());
    decode_applied_orientation(reader, &mut limits, budget, reservation)
}

fn decode_generic_image_bytes_with_reservation(
    data: &[u8],
    budget: Option<&Arc<MemoryBudget>>,
    reservation: Option<GenericDecodeReservation>,
) -> Result<Option<DecodedGenericImage>, DecodeBudgetRefusal> {
    let held = reservation.is_some();
    let Ok(header_reader) =
        image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
    else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    let Ok((width, height)) = header_reader.into_dimensions() else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    if !crate::modern_image::preview_dimensions_supported(width, height) {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    }
    let Ok(mut reader) = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
    else {
        return if held {
            Err(DecodeBudgetRefusal)
        } else {
            Ok(None)
        };
    };
    let mut limits = generic_image_limits();
    reader.limits(limits.clone());
    decode_applied_orientation(reader, &mut limits, budget, reservation)
}

/// Service renditions are untrusted: never pass encoded bytes straight to the cache.
pub(crate) fn decode_direct(
    data: Vec<u8>,
    max_dimension: u32,
    policy: crate::pipeline::DirectThumbnailLimits,
) -> Option<ThumbnailResult> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(policy.max_edge_px);
    limits.max_image_height = Some(policy.max_edge_px);
    limits.max_alloc = Some(policy.max_alloc_bytes);
    reader.limits(limits.clone());
    let decoded = decode_applied_orientation(reader, &mut limits, None, None).ok()??;
    let DecodedGenericImage {
        image: decoded,
        icc_profile,
        _permit,
    } = decoded;
    let mut result = encode_resized_image(decoded, icc_profile.as_deref(), max_dimension, None)?;
    result.source = ThumbnailSource::DirectApi;
    Some(result)
}

fn encode_resized_image(
    img: image::DynamicImage,
    icc_profile: Option<&[u8]>,
    max_dimension: u32,
    file_path: Option<&Path>,
) -> Option<ThumbnailResult> {
    let resized = if img.width() > max_dimension || img.height() > max_dimension {
        crate::fast_thumbnail::thumbnail(&img, max_dimension)
    } else {
        img
    };

    let mut resized = resized.to_rgb8();
    apply_embedded_icc_to_srgb(&mut resized, icc_profile);
    let (w, h) = resized.dimensions();
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 70);
    encoder.encode_image(&resized).ok()?;

    if let Some(file_path) = file_path {
        debug!(
            "generated thumbnail for generic image: {:?} ({}x{})",
            file_path, w, h
        );
    } else {
        debug!(
            "generated thumbnail for in-memory generic image ({}x{})",
            w, h
        );
    }

    Some(ThumbnailResult {
        data: buf,
        format: ImageFormat::Jpeg,
        width: w,
        height: h,
        source: ThumbnailSource::FullDecode,
        duration_secs: None,
        page_count: None,
    })
}

/// ImageIO decoding for formats the `image` crate lacks, such as HEIC/HEIF.
#[cfg(target_os = "macos")]
mod macos_imageio {
    use super::*;
    use std::ffi::CString;
    use std::os::raw::c_void;

    type CFTypeRef = *const c_void;
    type CFURLRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CGImageSourceRef = *const c_void;
    type CGImageRef = *const c_void;
    type CGColorSpaceRef = *const c_void;
    type CGContextRef = *mut c_void;
    type CFIndex = isize;
    type CFAllocatorRef = *const c_void;

    const K_CF_ALLOCATOR_DEFAULT: CFAllocatorRef = std::ptr::null();
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFURLCreateFromFileSystemRepresentation(
            alloc: CFAllocatorRef,
            path: *const u8,
            len: CFIndex,
            is_dir: bool,
        ) -> CFURLRef;
        fn CFDictionaryCreate(
            alloc: CFAllocatorRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFNumberCreate(
            alloc: CFAllocatorRef,
            the_type: CFIndex,
            value_ptr: *const c_void,
        ) -> CFNumberRef;

        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFTypeRef;
    }

    #[link(name = "ImageIO", kind = "framework")]
    extern "C" {
        fn CGImageSourceCreateWithURL(url: CFURLRef, options: CFDictionaryRef) -> CGImageSourceRef;
        fn CGImageSourceCreateThumbnailAtIndex(
            source: CGImageSourceRef,
            index: usize,
            options: CFDictionaryRef,
        ) -> CGImageRef;

        static kCGImageSourceCreateThumbnailFromImageAlways: CFStringRef;
        static kCGImageSourceThumbnailMaxPixelSize: CFStringRef;
        static kCGImageSourceCreateThumbnailWithTransform: CFStringRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGImageGetWidth(image: CGImageRef) -> usize;
        fn CGImageGetHeight(image: CGImageRef) -> usize;
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        fn CGContextDrawImage(ctx: CGContextRef, rect: CGRect, image: CGImageRef);
        fn CGContextRelease(ctx: CGContextRef);
        fn CGColorSpaceRelease(cs: CGColorSpaceRef);
        fn CGImageRelease(image: CGImageRef);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    pub fn decode_with_imageio(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
        let c_path = CString::new(file_path.to_str()?).ok()?;
        unsafe {
            let url = CFURLCreateFromFileSystemRepresentation(
                K_CF_ALLOCATOR_DEFAULT,
                c_path.as_ptr() as *const u8,
                c_path.as_bytes().len() as CFIndex,
                false,
            );
            if url.is_null() {
                debug!("ImageIO: URL creation failed for {:?}", file_path);
                return None;
            }

            let source = CGImageSourceCreateWithURL(url, std::ptr::null());
            CFRelease(url);
            if source.is_null() {
                debug!("ImageIO: source creation failed for {:?}", file_path);
                return None;
            }

            // Options: max pixel size, apply transform, always create a thumbnail.
            let max_px = max_dimension as i32;
            // kCFNumberSInt32Type = 3
            let num = CFNumberCreate(
                K_CF_ALLOCATOR_DEFAULT,
                3,
                &max_px as *const i32 as *const c_void,
            );

            let keys: [CFTypeRef; 3] = [
                kCGImageSourceCreateThumbnailFromImageAlways as CFTypeRef,
                kCGImageSourceThumbnailMaxPixelSize as CFTypeRef,
                kCGImageSourceCreateThumbnailWithTransform as CFTypeRef,
            ];
            let values: [CFTypeRef; 3] = [kCFBooleanTrue, num as CFTypeRef, kCFBooleanTrue];
            let opts = CFDictionaryCreate(
                K_CF_ALLOCATOR_DEFAULT,
                keys.as_ptr(),
                values.as_ptr(),
                3,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );

            let thumb = CGImageSourceCreateThumbnailAtIndex(source, 0, opts);
            CFRelease(opts as CFTypeRef);
            CFRelease(num as CFTypeRef);
            CFRelease(source);

            if thumb.is_null() {
                debug!("ImageIO: thumbnail creation failed for {:?}", file_path);
                return None;
            }

            let w = CGImageGetWidth(thumb);
            let h = CGImageGetHeight(thumb);
            if w == 0 || h == 0 {
                CGImageRelease(thumb);
                return None;
            }

            let bytes_per_row = w * 4;
            let mut pixel_data = vec![0u8; bytes_per_row * h];
            let color_space = CGColorSpaceCreateDeviceRGB();
            let ctx = CGBitmapContextCreate(
                pixel_data.as_mut_ptr() as *mut c_void,
                w,
                h,
                8,
                bytes_per_row,
                color_space,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            CGColorSpaceRelease(color_space);

            if ctx.is_null() {
                CGImageRelease(thumb);
                return None;
            }

            let rect = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: w as f64,
                    height: h as f64,
                },
            };
            CGContextDrawImage(ctx, rect, thumb);
            CGContextRelease(ctx);
            CGImageRelease(thumb);

            let rgba = image::RgbaImage::from_raw(w as u32, h as u32, pixel_data)?;
            let img = image::DynamicImage::ImageRgba8(rgba);

            let mut buf = Vec::new();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 70);
            encoder.encode_image(&img).ok()?;

            debug!(
                "generated thumbnail via macOS ImageIO: {:?} ({}x{})",
                file_path, w, h
            );

            Some(ThumbnailResult {
                data: buf,
                format: ImageFormat::Jpeg,
                width: w as u32,
                height: h as u32,
                source: ThumbnailSource::FullDecode,
                duration_secs: None,
                page_count: None,
            })
        }
    }
}

/// Windows Imaging Component decoding: HEIC (Windows 10 1809+), RAW depending on installed codecs.
/// Uses COM; mind the threading model.
#[cfg(target_os = "windows")]
mod windows_wic {
    use super::*;
    use std::os::raw::c_void;

    type HRESULT = i32;
    type UINT = u32;
    type ULONG = u32;
    type LPCWSTR = *const u16;

    #[repr(C)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // IUnknown vtable
    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
    }

    // IWICImagingFactory vtable (only the entries used).
    #[repr(C)]
    struct IWICImagingFactoryVtbl {
        // IUnknown
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
        // IWICImagingFactory
        create_decoder_from_filename: unsafe extern "system" fn(
            *mut c_void,      // this
            LPCWSTR,          // filename
            *const GUID,      // vendor (NULL)
            u32,              // desired access (GENERIC_READ)
            u32,              // metadata option (0 = default)
            *mut *mut c_void, // out: IWICBitmapDecoder
        ) -> HRESULT,
        _create_decoder_from_stream: *const c_void,
        _create_decoder_from_file_handle: *const c_void,
        _create_component_info: *const c_void,
        _create_decoder: *const c_void,
        _create_encoder: *const c_void,
        _create_palette: *const c_void,
        create_format_converter: unsafe extern "system" fn(
            *mut c_void,      // this
            *mut *mut c_void, // out: IWICFormatConverter
        ) -> HRESULT,
        create_bitmap_scaler: unsafe extern "system" fn(
            *mut c_void,      // this
            *mut *mut c_void, // out: IWICBitmapScaler
        ) -> HRESULT,
    }

    // IWICBitmapDecoder vtable (only the entries used).
    #[repr(C)]
    struct IWICBitmapDecoderVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
        _query_capability: *const c_void,
        _initialize: *const c_void,
        _get_container_format: *const c_void,
        _get_decoder_info: *const c_void,
        _copy_palette: *const c_void,
        _get_metadata_query_reader: *const c_void,
        _get_preview: *const c_void,
        _get_color_contexts: *const c_void,
        _get_thumbnail: *const c_void,
        _get_frame_count: *const c_void,
        get_frame: unsafe extern "system" fn(
            *mut c_void,      // this
            UINT,             // index
            *mut *mut c_void, // out: IWICBitmapFrameDecode
        ) -> HRESULT,
    }

    // IWICBitmapSource vtable, shared by IWICBitmapFrameDecode, IWICFormatConverter and IWICBitmapScaler.
    #[repr(C)]
    struct IWICBitmapSourceVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
        get_size: unsafe extern "system" fn(*mut c_void, *mut UINT, *mut UINT) -> HRESULT,
        _get_pixel_format: *const c_void,
        _get_resolution: *const c_void,
        _copy_palette: *const c_void,
        copy_pixels: unsafe extern "system" fn(
            *mut c_void,   // this
            *const c_void, // rect (NULL = all)
            UINT,          // stride
            UINT,          // buffer size
            *mut u8,       // buffer
        ) -> HRESULT,
    }

    // IWICFormatConverter additional method
    #[repr(C)]
    struct IWICFormatConverterVtbl {
        // IWICBitmapSource (8 entries)
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
        get_size: unsafe extern "system" fn(*mut c_void, *mut UINT, *mut UINT) -> HRESULT,
        _get_pixel_format: *const c_void,
        _get_resolution: *const c_void,
        _copy_palette: *const c_void,
        copy_pixels:
            unsafe extern "system" fn(*mut c_void, *const c_void, UINT, UINT, *mut u8) -> HRESULT,
        // IWICFormatConverter
        initialize: unsafe extern "system" fn(
            *mut c_void, // this
            *mut c_void, // source (IWICBitmapSource)
            *const GUID, // dest format
            u32,         // dither (0 = none)
            *mut c_void, // palette (NULL)
            f64,         // alpha threshold
            u32,         // palette translate (0)
        ) -> HRESULT,
    }

    // IWICBitmapScaler additional method
    #[repr(C)]
    struct IWICBitmapScalerVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> ULONG,
        release: unsafe extern "system" fn(*mut c_void) -> ULONG,
        get_size: unsafe extern "system" fn(*mut c_void, *mut UINT, *mut UINT) -> HRESULT,
        _get_pixel_format: *const c_void,
        _get_resolution: *const c_void,
        _copy_palette: *const c_void,
        copy_pixels:
            unsafe extern "system" fn(*mut c_void, *const c_void, UINT, UINT, *mut u8) -> HRESULT,
        // IWICBitmapScaler
        initialize: unsafe extern "system" fn(
            *mut c_void, // this
            *mut c_void, // source (IWICBitmapSource)
            UINT,        // width
            UINT,        // height
            u32,         // interpolation mode (1 = Fant)
        ) -> HRESULT,
    }

    const CLSID_WIC_IMAGING_FACTORY: GUID = GUID {
        data1: 0xcacaf262,
        data2: 0x9370,
        data3: 0x4615,
        data4: [0xa1, 0x3b, 0x9f, 0x55, 0x39, 0xda, 0x4c, 0x0a],
    };
    const IID_IWIC_IMAGING_FACTORY: GUID = GUID {
        data1: 0xec5ec8a9,
        data2: 0xc395,
        data3: 0x4314,
        data4: [0x9c, 0x77, 0x54, 0xd7, 0xa9, 0x35, 0xff, 0x70],
    };
    const GUID_WIC_PIXEL_FORMAT_32BPP_RGBA: GUID = GUID {
        data1: 0xf5c7ad2d,
        data2: 0x6a8d,
        data3: 0x43dd,
        data4: [0xa7, 0xa8, 0xa2, 0x99, 0x35, 0x26, 0x1a, 0xe9],
    };

    const GENERIC_READ: u32 = 0x80000000;
    const COINIT_MULTITHREADED: u32 = 0;
    const CLSCTX_INPROC_SERVER: u32 = 1;
    const WIC_BITMAP_INTERPOLATION_FANT: u32 = 1;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> HRESULT;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const GUID,
            outer: *mut c_void,
            ctx: u32,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT;
    }

    /// Owns one COM apartment reference for the calling thread. `CoInitializeEx`
    /// increments a per-thread count even when it reports `S_FALSE` (COM was already
    /// initialized), so every non-failing call must be balanced by `CoUninitialize`.
    struct ComApartment;

    impl ComApartment {
        fn init() -> Option<Self> {
            let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) };
            if hr < 0 {
                debug!("WIC: CoInitializeEx failed: 0x{:08x}", hr);
                return None;
            }
            Some(Self)
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }

    /// RAII wrapper that releases the COM object.
    struct ComPtr(*mut c_void);
    impl ComPtr {
        fn vtbl<T>(&self) -> &T {
            unsafe { &**(self.0 as *const *const T) }
        }
        fn as_raw(&self) -> *mut c_void {
            self.0
        }
    }
    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                let vtbl = unsafe { &**(self.0 as *const *const IUnknownVtbl) };
                unsafe { (vtbl.release)(self.0) };
            }
        }
    }

    pub fn decode_with_wic(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
        // The apartment guard outlives every COM object created below.
        let _apartment = ComApartment::init()?;
        unsafe {
            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_WIC_IMAGING_FACTORY,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IWIC_IMAGING_FACTORY,
                &mut factory_raw,
            );
            if hr < 0 {
                debug!("WIC: CoCreateInstance failed: 0x{:08x}", hr);
                return None;
            }
            let factory = ComPtr(factory_raw);

            let wide_path: Vec<u16> = file_path
                .to_str()?
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            let factory_vtbl = factory.vtbl::<IWICImagingFactoryVtbl>();
            let mut decoder_raw: *mut c_void = std::ptr::null_mut();
            let hr = (factory_vtbl.create_decoder_from_filename)(
                factory.as_raw(),
                wide_path.as_ptr(),
                std::ptr::null(),
                GENERIC_READ,
                0,
                &mut decoder_raw,
            );
            if hr < 0 {
                debug!("WIC: CreateDecoderFromFilename failed: 0x{:08x}", hr);
                return None;
            }
            let decoder = ComPtr(decoder_raw);

            let decoder_vtbl = decoder.vtbl::<IWICBitmapDecoderVtbl>();
            let mut frame_raw: *mut c_void = std::ptr::null_mut();
            let hr = (decoder_vtbl.get_frame)(decoder.as_raw(), 0, &mut frame_raw);
            if hr < 0 {
                debug!("WIC: GetFrame failed: 0x{:08x}", hr);
                return None;
            }
            let frame = ComPtr(frame_raw);

            let frame_vtbl = frame.vtbl::<IWICBitmapSourceVtbl>();
            let mut orig_w: UINT = 0;
            let mut orig_h: UINT = 0;
            let hr = (frame_vtbl.get_size)(frame.as_raw(), &mut orig_w, &mut orig_h);
            if hr < 0 || orig_w == 0 || orig_h == 0 {
                return None;
            }

            let (scaled_w, scaled_h) = if orig_w > max_dimension || orig_h > max_dimension {
                let ratio = max_dimension as f64 / orig_w.max(orig_h) as f64;
                (
                    (orig_w as f64 * ratio).round() as u32,
                    (orig_h as f64 * ratio).round() as u32,
                )
            } else {
                (orig_w, orig_h)
            };

            let mut scaler_raw: *mut c_void = std::ptr::null_mut();
            let hr = (factory_vtbl.create_bitmap_scaler)(factory.as_raw(), &mut scaler_raw);
            if hr < 0 {
                return None;
            }
            let scaler = ComPtr(scaler_raw);
            let scaler_vtbl = scaler.vtbl::<IWICBitmapScalerVtbl>();
            let hr = (scaler_vtbl.initialize)(
                scaler.as_raw(),
                frame.as_raw(),
                scaled_w,
                scaled_h,
                WIC_BITMAP_INTERPOLATION_FANT,
            );
            if hr < 0 {
                return None;
            }

            let mut converter_raw: *mut c_void = std::ptr::null_mut();
            let hr = (factory_vtbl.create_format_converter)(factory.as_raw(), &mut converter_raw);
            if hr < 0 {
                return None;
            }
            let converter = ComPtr(converter_raw);
            let converter_vtbl = converter.vtbl::<IWICFormatConverterVtbl>();
            let hr = (converter_vtbl.initialize)(
                converter.as_raw(),
                scaler.as_raw(),
                &GUID_WIC_PIXEL_FORMAT_32BPP_RGBA,
                0,
                std::ptr::null_mut(),
                0.0,
                0,
            );
            if hr < 0 {
                return None;
            }

            let stride = scaled_w * 4;
            let buf_size = stride * scaled_h;
            let mut pixel_data = vec![0u8; buf_size as usize];
            let hr = (converter_vtbl.copy_pixels)(
                converter.as_raw(),
                std::ptr::null(),
                stride,
                buf_size,
                pixel_data.as_mut_ptr(),
            );
            if hr < 0 {
                return None;
            }

            let rgba = image::RgbaImage::from_raw(scaled_w, scaled_h, pixel_data)?;
            let img = image::DynamicImage::ImageRgba8(rgba);
            let mut buf = Vec::new();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 70);
            encoder.encode_image(&img).ok()?;

            debug!(
                "generated thumbnail via Windows WIC: {:?} ({}x{})",
                file_path, scaled_w, scaled_h
            );

            Some(ThumbnailResult {
                data: buf,
                format: ImageFormat::Jpeg,
                width: scaled_w,
                height: scaled_h,
                source: ThumbnailSource::FullDecode,
                duration_secs: None,
                page_count: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_decode_reserves_pixel_memory_until_encoding_finishes() {
        use image::ImageDecoder as _;
        use std::io::Cursor;
        use std::sync::Arc;

        let source = image::DynamicImage::new_rgba8(24, 16);
        let mut bytes = Vec::new();
        source
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode png");
        let required = image::ImageReader::new(Cursor::new(&bytes))
            .with_guessed_format()
            .expect("guess png")
            .into_decoder()
            .expect("png decoder")
            .total_bytes() as usize;
        assert!(required > 1);

        let too_small = Arc::new(MemoryBudget::new(required - 1));
        let hint = ThumbnailHint {
            max_dimension: 8,
            preferred_formats: vec![ImageFormat::Jpeg],
        };
        assert!(matches!(
            image_bytes_with_budget(&bytes, &hint, &CancellationToken::new(), &too_small),
            Err(DecodeBudgetRefusal)
        ));
        assert_eq!(too_small.allocated_bytes(), 0);

        let reservation_bytes = generic_decode_reservation_bytes_from_data(&bytes, &hint)
            .expect("preflight generic decode")
            .expect("png decoder output");
        assert_eq!(reservation_bytes, required);
        let budget = Arc::new(MemoryBudget::new(required));
        let permit = budget.try_acquire(required).expect("held permit");
        let held = decode_generic_image_bytes_with_reservation(
            &bytes,
            None,
            Some(GenericDecodeReservation::new(required, permit)),
        )
        .expect("reserve generic decode")
        .expect("decode png");
        assert_eq!(budget.allocated_bytes(), required);
        assert!(matches!(
            image_bytes_with_budget(&bytes, &hint, &CancellationToken::new(), &budget),
            Err(DecodeBudgetRefusal)
        ));
        drop(held);
        assert_eq!(budget.allocated_bytes(), 0);

        let encoded = image_bytes_with_budget(&bytes, &hint, &CancellationToken::new(), &budget)
            .expect("remote-byte decode budget")
            .expect("encode thumbnail");
        assert_eq!(encoded.format, ImageFormat::Jpeg);
        assert!(encoded.width <= 8 && encoded.height <= 8);
        assert_eq!(budget.allocated_bytes(), 0);

        let file = tempfile::Builder::new()
            .suffix(".png")
            .tempfile()
            .expect("temporary png");
        std::fs::write(file.path(), &bytes).expect("write png");
        let local_budget = Arc::new(MemoryBudget::new(required));
        let local =
            decode_generic_image_path_with_reservation(file.path(), Some(&local_budget), None)
                .expect("local decode budget")
                .expect("decode local png");
        assert_eq!(local_budget.allocated_bytes(), required);
        drop(local);
        assert_eq!(local_budget.allocated_bytes(), 0);
    }

    #[test]
    fn small_png_is_returned_without_reencoding() {
        let image = image::DynamicImage::new_rgba8(24, 16);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");

        let result = extract_image_thumbnail_from_bytes(
            &bytes,
            &ThumbnailHint {
                max_dimension: 64,
                preferred_formats: vec![ImageFormat::Jpeg, ImageFormat::Png],
            },
        )
        .expect("generate thumbnail");

        assert_eq!(result.format, ImageFormat::Png);
        assert_eq!(result.source, ThumbnailSource::OriginalEncoded);
        assert_eq!(result.data, bytes);
        assert_eq!((result.width, result.height), (24, 16));
    }

    #[test]
    fn jxl_decoder_panic_only_fails_its_preview() {
        let malformed = include_bytes!("../fuzz/corpus/image_sniff/jxl_renderer_panic");
        let hint = ThumbnailHint {
            max_dimension: 64,
            preferred_formats: vec![ImageFormat::Jpeg],
        };
        assert!(extract_image_thumbnail_from_bytes(malformed, &hint).is_none());

        let mut valid = Vec::new();
        image::DynamicImage::new_rgb8(4, 3)
            .write_to(
                &mut std::io::Cursor::new(&mut valid),
                image::ImageFormat::Png,
            )
            .expect("encode valid image");
        let result = extract_image_thumbnail_from_bytes(&valid, &hint)
            .expect("a following valid preview still decodes");
        assert_eq!((result.width, result.height), (4, 3));
    }

    #[test]
    fn decodes_avif_from_memory() {
        let image = image::DynamicImage::new_rgb8(18, 12);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Avif,
            )
            .expect("encode avif");

        let result = extract_image_thumbnail_from_bytes(
            &bytes,
            &ThumbnailHint {
                max_dimension: 64,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
        )
        .expect("decode avif thumbnail");

        assert_eq!(result.format, ImageFormat::Jpeg);
        assert_eq!(result.source, ThumbnailSource::FullDecode);
        assert_eq!((result.width, result.height), (18, 12));
    }

    fn solid_color_jpeg(pixel: [u8; 3], width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb(pixel));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode solid jpeg");
        bytes
    }

    fn center_pixel(data: &[u8]) -> image::Rgb<u8> {
        let decoded = image::load_from_memory(data)
            .expect("decode thumbnail")
            .to_rgb8();
        *decoded.get_pixel(decoded.width() / 2, decoded.height() / 2)
    }

    #[test]
    fn embedded_display_p3_profile_remaps_pixel_to_srgb() {
        // A saturated Display P3 red must move when re-expressed in sRGB:
        // the same encoded values decode measurably brighter/redder.
        let mut rgb = image::RgbImage::from_pixel(1, 1, image::Rgb([200, 50, 50]));
        apply_embedded_icc_to_srgb(
            &mut rgb,
            Some(&crate::test_fixtures::display_p3_icc_profile()),
        );
        let converted = rgb.get_pixel(0, 0);
        assert!(
            converted[0] > 200 && converted[1] < 50 && converted[2] < 55,
            "P3 pixel not remapped to sRGB: {converted:?}"
        );
    }

    #[test]
    fn embedded_icc_application_noops_without_a_usable_profile() {
        for profile in [
            None,
            Some(&b"not an icc profile"[..]),
            Some(&vec![0u8; MAX_EMBEDDED_ICC_BYTES + 1][..]),
        ] {
            let mut rgb = image::RgbImage::from_pixel(1, 1, image::Rgb([200, 50, 50]));
            apply_embedded_icc_to_srgb(&mut rgb, profile);
            assert_eq!(
                rgb.get_pixel(0, 0),
                &image::Rgb([200, 50, 50]),
                "unusable profile changed pixels"
            );
        }
    }

    #[test]
    fn generic_jpeg_thumbnail_applies_embedded_icc_profile() {
        let untagged = solid_color_jpeg([200, 50, 50], 24, 16);
        let tagged = crate::test_fixtures::jpeg_with_icc_profile(
            untagged.clone(),
            &crate::test_fixtures::display_p3_icc_profile(),
        );
        let hint = ThumbnailHint {
            max_dimension: 8,
            preferred_formats: vec![ImageFormat::Jpeg],
        };
        let control = extract_image_thumbnail_from_bytes(&untagged, &hint)
            .expect("decode untagged jpeg thumbnail");
        let result = extract_image_thumbnail_from_bytes(&tagged, &hint)
            .expect("decode tagged jpeg thumbnail");
        let control_pixel = center_pixel(&control.data);
        let tagged_pixel = center_pixel(&result.data);
        assert!(
            tagged_pixel[0] > control_pixel[0] + 5 && tagged_pixel[1] < control_pixel[1],
            "embedded P3 profile not applied: tagged {tagged_pixel:?} vs control {control_pixel:?}"
        );
    }

    #[test]
    fn generic_jpeg_thumbnail_applies_exif_orientation() {
        // 24x16 stored pixels with Orientation 6 (rotate 90 clockwise): the
        // re-encoded thumbnail must come out portrait, not landscape.
        let bytes =
            crate::test_fixtures::jpeg_with_orientation(crate::test_fixtures::jpeg(24, 16), 6);
        let result = extract_image_thumbnail_from_bytes(
            &bytes,
            &ThumbnailHint {
                max_dimension: 8,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
        )
        .expect("decode oriented jpeg thumbnail");
        assert_eq!(result.width.max(result.height), 8);
        assert!(
            result.height > result.width,
            "orientation 6 not applied: {}x{}",
            result.width,
            result.height
        );
    }

    #[test]
    fn decodes_png_from_bytes_when_passthrough_does_not_apply() {
        let image = image::DynamicImage::new_rgba8(24, 16);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");

        let result = extract_image_thumbnail_from_bytes(
            &bytes,
            &ThumbnailHint {
                max_dimension: 8,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
        )
        .expect("decode png thumbnail");

        assert_eq!(result.format, ImageFormat::Jpeg);
        assert_eq!(result.source, ThumbnailSource::FullDecode);
        assert!(result.width <= 8 && result.height <= 8);
    }

    /// Past the shared preview edge ceiling the generic decoder refuses the
    /// declared geometry instead of allocating for it. Gated to platforms
    /// without the OS-native fallback, which bounds decoding on its own terms.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn oversized_declared_png_is_not_decoded_from_bytes() {
        let image =
            image::DynamicImage::new_rgba8(crate::modern_image::PREVIEW_MAX_DIMENSION + 1, 1);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");

        let result = extract_image_thumbnail_from_bytes(
            &bytes,
            &ThumbnailHint {
                max_dimension: 64,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
        );

        assert!(result.is_none());
    }
}
