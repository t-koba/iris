#[cfg(feature = "video")]
use ffmpeg_next::format::context::Input;
#[cfg(not(feature = "video"))]
use iris_core_domain::types::thumbnail::ThumbnailResult;
#[cfg(feature = "video")]
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource};
#[cfg(feature = "video")]
use std::io::{Cursor, Read, Seek, Write};
use std::path::Path;
#[cfg(feature = "video")]
use std::sync::{Once, OnceLock};
use tokio_util::sync::CancellationToken;
#[cfg(feature = "video")]
use tracing::debug;

#[cfg(feature = "video")]
static FFMPEG_INIT: Once = Once::new();
#[cfg(feature = "video")]
static FFMPEG_INIT_OK: OnceLock<bool> = OnceLock::new();

/// Largest first-plane size kept in the per-thread decoded-frame cache.
/// Frames above this are dropped after use so a thread never retains
/// outsized buffers for huge sources.
#[cfg(feature = "video")]
const MAX_CACHED_FRAME_PLANE_BYTES: usize = 16 * 1024 * 1024;

#[cfg(feature = "video")]
thread_local! {
    /// Decoded frame retained between extracts on this thread. Keeping its
    /// buffers allocated makes repeated thumbnail extraction independent of
    /// allocator state left by earlier work in the process: freed frame
    /// buffers are re-faulted from fresh pages on every extract whenever
    /// the heap happens to trim them, which costs as much as the decode.
    static DECODED_FRAME_CACHE: std::cell::RefCell<Option<ffmpeg_next::frame::Video>> =
        const { std::cell::RefCell::new(None) };
    /// Last swscale context, reused while its conversion geometry matches.
    static SCALER_CACHE: std::cell::RefCell<Option<CachedScaler>> =
        const { std::cell::RefCell::new(None) };
    /// Last opened video decoder, reused while the stream configuration
    /// matches. Opening a decoder allocates its internal frame pools and
    /// codec state; freeing and re-creating them on every extract re-faults
    /// those pages whenever the heap does not retain them.
    static DECODER_CACHE: std::cell::RefCell<Option<CachedDecoder>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "video")]
fn ensure_ffmpeg_init() -> bool {
    FFMPEG_INIT.call_once(|| {
        let ok = ffmpeg_next::init().is_ok();
        let _ = FFMPEG_INIT_OK.set(ok);
    });

    FFMPEG_INIT_OK.get().copied().unwrap_or(false)
}

/// Preview policy for a decoded keyframe: a frame whose header declares more
/// than the shared ceilings is refused before the decoder allocates it.
/// Undeclared (0) dimensions are left to the decoder.
#[cfg(feature = "video")]
fn keyframe_dimensions_supported(width: u32, height: u32) -> bool {
    width == 0 || height == 0 || crate::modern_image::preview_dimensions_supported(width, height)
}

/// Largest size within `max_dim` that keeps the aspect ratio.
#[cfg(feature = "video")]
fn fit_dimensions(src_w: u32, src_h: u32, max_dim: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (max_dim, max_dim);
    }
    if src_w <= max_dim && src_h <= max_dim {
        return (src_w, src_h);
    }
    let scale = (max_dim as f64 / src_w as f64).min(max_dim as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f64 * scale).round() as u32).max(1);
    (dst_w, dst_h)
}

/// Uses the first keyframe.
#[cfg(feature = "video")]
pub fn extract_video_thumbnail(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
    let input = open_path(file_path)?;
    let duration_secs = duration_from_input(&input);
    extract_keyframe(input, max_dimension, duration_secs)
}

#[cfg(feature = "video")]
fn open_path(file_path: &Path) -> Option<Input> {
    open_reader(
        crate::io::open_media(file_path).ok()?,
        file_path,
        CancellationToken::new(),
    )
}

#[cfg(feature = "video")]
pub(crate) fn extract_video_thumbnail_from_reader(
    reader: impl Read + Seek + Send + 'static,
    path: &Path,
    max_dimension: u32,
    cancel_token: CancellationToken,
) -> Option<ThumbnailResult> {
    let input = open_reader(reader, path, cancel_token)?;
    let duration_secs = duration_from_input(&input);
    extract_keyframe(input, max_dimension, duration_secs)
}

/// Reads demux metadata without decoding a thumbnail or opening secondary inputs.
#[cfg(feature = "video")]
pub fn extract_video_duration(file_path: &Path, cancel_token: &CancellationToken) -> Option<u64> {
    if cancel_token.is_cancelled() {
        return None;
    }
    extract_video_duration_from_reader(
        crate::io::open_media(file_path).ok()?,
        file_path,
        cancel_token.clone(),
    )
}

#[cfg(not(feature = "video"))]
pub fn extract_video_duration(_file_path: &Path, _cancel_token: &CancellationToken) -> Option<u64> {
    None
}

#[cfg(feature = "video")]
pub(crate) fn extract_video_duration_from_reader(
    reader: impl Read + Seek + Send + 'static,
    path: &Path,
    cancel_token: CancellationToken,
) -> Option<u64> {
    let input = open_reader(reader, path, cancel_token.clone())?;
    input.streams().best(ffmpeg_next::media::Type::Video)?;
    if cancel_token.is_cancelled() {
        return None;
    }
    duration_from_input(&input)
}

#[cfg(feature = "video")]
fn open_reader(
    reader: impl Read + Seek + Send + 'static,
    path: &Path,
    cancel_token: CancellationToken,
) -> Option<Input> {
    use ffmpeg_next::format::{context::StreamIo, input_from_stream_with_interrupt};

    if cancel_token.is_cancelled() || !ensure_ffmpeg_init() {
        return None;
    }
    let stream = StreamIo::from_read_seek(reader).ok()?;
    let filename_hint = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!("video.{extension}"));
    // Only the supplied object is in scope. Do not let a demuxer open secondary URLs.
    let mut options = ffmpeg_next::Dictionary::new();
    options.set("protocol_whitelist", "");
    input_from_stream_with_interrupt(stream, filename_hint.as_deref(), Some(options), move || {
        cancel_token.is_cancelled()
    })
    .ok()
}

#[cfg(feature = "video")]
fn duration_from_input(input: &Input) -> Option<u64> {
    let duration = input.duration();
    (duration > 0).then(|| duration as u64 / ffmpeg_next::ffi::AV_TIME_BASE as u64)
}

/// FFmpeg's mature still-image codecs are a fallback for variants which a
/// format-specific decoder cannot represent (notably HDR JPEG XR and uncommon HEIF).
#[cfg(feature = "video")]
pub fn extract_still_thumbnail(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
    extract_keyframe(open_path(file_path)?, max_dimension, None)
}

#[cfg(feature = "video")]
pub fn extract_still_thumbnail_from_bytes(
    data: &[u8],
    extension: &str,
    max_dimension: u32,
) -> Option<ThumbnailResult> {
    let suffix = format!(".{extension}");
    let mut file = tempfile::Builder::new()
        .prefix("iris-image-decode-")
        .suffix(&suffix)
        .tempfile()
        .ok()?;
    file.write_all(data).ok()?;
    file.flush().ok()?;
    extract_still_thumbnail(file.path(), max_dimension)
}

#[cfg(feature = "video")]
pub const fn supports_video_thumbnails() -> bool {
    true
}

#[cfg(not(feature = "video"))]
pub fn extract_still_thumbnail(_file_path: &Path, _max_dimension: u32) -> Option<ThumbnailResult> {
    None
}

#[cfg(not(feature = "video"))]
pub fn extract_still_thumbnail_from_bytes(
    _data: &[u8],
    _extension: &str,
    _max_dimension: u32,
) -> Option<ThumbnailResult> {
    None
}

#[cfg(not(feature = "video"))]
pub fn extract_video_thumbnail(_file_path: &Path, _max_dimension: u32) -> Option<ThumbnailResult> {
    None
}

#[cfg(not(feature = "video"))]
pub const fn supports_video_thumbnails() -> bool {
    false
}

#[cfg(feature = "video")]
#[cold]
#[inline(never)]
fn preview_threading_config() -> ffmpeg_next::codec::threading::Config {
    let mut threading =
        ffmpeg_next::codec::threading::Config::kind(ffmpeg_next::codec::threading::Type::Frame);
    threading.count = 1;
    threading
}

#[cfg(feature = "video")]
#[cold]
#[inline(never)]
fn restrict_mpeg_threading(context: &mut ffmpeg_next::codec::context::Context) {
    // The MPEG-1/2 decoder can write out of bounds when slice threading
    // processes picture data from codec extradata. Frame-only mode avoids that
    // path; keep the common video path on FFmpeg's default threading.
    if !matches!(
        context.id(),
        ffmpeg_next::codec::Id::MPEG1VIDEO | ffmpeg_next::codec::Id::MPEG2VIDEO
    ) {
        return;
    }
    context.set_threading(preview_threading_config());
}

/// Largest frame size (in pixels) whose decoder may be retained per thread.
#[cfg(feature = "video")]
const MAX_CACHED_DECODER_PIXELS: u64 = 1920 * 1080;
/// Largest extradata size retained in a cached decoder key.
#[cfg(feature = "video")]
const MAX_CACHED_DECODER_EXTRADATA_BYTES: usize = 64 * 1024;

#[cfg(feature = "video")]
struct CachedDecoder {
    key: DecoderKey,
    decoder: ffmpeg_next::codec::decoder::Video,
}

/// Every decode-relevant `AVCodecParameters` scalar plus the extradata
/// bytes. A decoder is opened from the full parameter set, so reuse is
/// only sound when the whole set matches: two streams can share codec,
/// dimensions and extradata yet differ in pixel format or codec tag
/// (for example uncompressed RGB24 vs BGR24 captures).
#[cfg(feature = "video")]
#[derive(PartialEq, Eq)]
struct DecoderKey {
    codec_type: std::ffi::c_int,
    codec_id: std::ffi::c_int,
    codec_tag: u32,
    format: std::ffi::c_int,
    bits_per_coded_sample: std::ffi::c_int,
    bits_per_raw_sample: std::ffi::c_int,
    profile: std::ffi::c_int,
    level: std::ffi::c_int,
    width: std::ffi::c_int,
    height: std::ffi::c_int,
    sample_aspect_ratio: (std::ffi::c_int, std::ffi::c_int),
    framerate: (std::ffi::c_int, std::ffi::c_int),
    field_order: std::ffi::c_int,
    color_range: std::ffi::c_int,
    color_primaries: std::ffi::c_int,
    color_transfer: std::ffi::c_int,
    color_space: std::ffi::c_int,
    chroma_location: std::ffi::c_int,
    video_delay: std::ffi::c_int,
    // `AVCodecParameters.alpha_mode` exists only in FFmpeg 8.1+ headers, where
    // `avcodec_parameters_to_context` copies it into the decoder; older
    // libavcodec has no such input, so the key stays 0 there.
    alpha_mode: i64,
    extradata: Vec<u8>,
}

/// Cache key read from raw codec parameters. Returns `None` when the stream
/// configuration is unknown or above the retention bounds, keeping the
/// caller on the always-create path.
#[cfg(feature = "video")]
fn cached_decoder_key(params: &ffmpeg_next::codec::Parameters) -> Option<DecoderKey> {
    // SAFETY: params owns a live AVCodecParameters for the open stream; the
    // fields are read by value without retaining the pointer.
    unsafe {
        let raw = &*params.as_ptr();
        let width = raw.width;
        let height = raw.height;
        if width <= 0
            || height <= 0
            || u64::try_from(width).ok()? * u64::try_from(height).ok()? > MAX_CACHED_DECODER_PIXELS
        {
            return None;
        }
        // Stream-level coded side data is deep-copied into the decoder
        // context on open; it is not compared field-by-field here, so such
        // streams stay on the always-create path.
        if raw.nb_coded_side_data != 0 {
            return None;
        }
        let extradata_size = usize::try_from(raw.extradata_size).ok()?;
        if extradata_size > MAX_CACHED_DECODER_EXTRADATA_BYTES {
            return None;
        }
        let extradata = if extradata_size == 0 {
            Vec::new()
        } else {
            if raw.extradata.is_null() {
                return None;
            }
            std::slice::from_raw_parts(raw.extradata.cast::<u8>(), extradata_size).to_vec()
        };
        Some(DecoderKey {
            codec_type: raw.codec_type as std::ffi::c_int,
            codec_id: raw.codec_id as std::ffi::c_int,
            codec_tag: raw.codec_tag,
            format: raw.format,
            bits_per_coded_sample: raw.bits_per_coded_sample,
            bits_per_raw_sample: raw.bits_per_raw_sample,
            profile: raw.profile,
            level: raw.level,
            width,
            height,
            sample_aspect_ratio: (raw.sample_aspect_ratio.num, raw.sample_aspect_ratio.den),
            framerate: (raw.framerate.num, raw.framerate.den),
            field_order: raw.field_order as std::ffi::c_int,
            color_range: raw.color_range as std::ffi::c_int,
            color_primaries: raw.color_primaries as std::ffi::c_int,
            color_transfer: raw.color_trc as std::ffi::c_int,
            color_space: raw.color_space as std::ffi::c_int,
            chroma_location: raw.chroma_location as std::ffi::c_int,
            video_delay: raw.video_delay,
            alpha_mode: {
                #[cfg(iris_ffmpeg_alpha_mode)]
                {
                    raw.alpha_mode as i64
                }
                #[cfg(not(iris_ffmpeg_alpha_mode))]
                {
                    0
                }
            },
            extradata,
        })
    }
}

#[cfg(feature = "video")]
fn take_cached_decoder(key: &Option<DecoderKey>) -> Option<ffmpeg_next::codec::decoder::Video> {
    let key = key.as_ref()?;
    let cached = DECODER_CACHE
        .try_with(|cache| cache.borrow_mut().take())
        .ok()
        .flatten()?;
    if cached.key == *key {
        let mut decoder = cached.decoder;
        decoder.flush();
        Some(decoder)
    } else {
        None
    }
}

#[cfg(feature = "video")]
fn extract_keyframe(
    mut ictx: Input,
    max_dimension: u32,
    duration_secs: Option<u64>,
) -> Option<ThumbnailResult> {
    let video_stream_index = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)?
        .index();

    let codec_params = ictx.stream(video_stream_index)?.parameters();
    let decoder_key = cached_decoder_key(&codec_params);

    let mut decoder = match take_cached_decoder(&decoder_key) {
        Some(decoder) => decoder,
        None => {
            let mut context =
                ffmpeg_next::codec::context::Context::from_parameters(codec_params).ok()?;
            restrict_mpeg_threading(&mut context);
            context.decoder().video().ok()?
        }
    };

    // The shared decoders reject oversized declarations; the fallback must not
    // allocate the frame they refused. Header dimensions are known once the
    // decoder is open, and 0 means the stream has not declared them yet.
    if !keyframe_dimensions_supported(decoder.width(), decoder.height()) {
        return None;
    }

    let mut frame = DECODED_FRAME_CACHE
        .try_with(|cache| cache.borrow_mut().take())
        .ok()
        .flatten()
        .unwrap_or_else(ffmpeg_next::frame::Video::empty);

    for (stream, packet) in ictx.packets() {
        if stream.index() != video_stream_index {
            continue;
        }

        decoder.send_packet(&packet).ok()?;

        if decoder.receive_frame(&mut frame).is_ok() {
            let src_w = frame.width();
            let src_h = frame.height();

            debug!("extracted keyframe {}x{}", src_w, src_h);

            let (dst_w, dst_h) = fit_dimensions(src_w, src_h, max_dimension);

            // Resize and convert the pixel format in one swscale pass.
            let rgb_frame = scale_to_rgb24(&frame, dst_w, dst_h)?;

            // Repack rows when the stride includes padding.
            let stride = rgb_frame.stride(0);
            let actual_w = rgb_frame.width() as usize;
            let actual_h = rgb_frame.height() as usize;
            let row_bytes = actual_w * 3; // RGB24 = 3 bytes per pixel
            let plane = rgb_frame.data(0);

            let pixels = if stride == row_bytes {
                plane[..row_bytes * actual_h].to_vec()
            } else {
                let mut buf = Vec::with_capacity(row_bytes * actual_h);
                for y in 0..actual_h {
                    let start = y * stride;
                    buf.extend_from_slice(&plane[start..start + row_bytes]);
                }
                buf
            };

            if frame.data(0).len() <= MAX_CACHED_FRAME_PLANE_BYTES {
                let _ = DECODED_FRAME_CACHE.try_with(|cache| {
                    *cache.borrow_mut() = Some(frame);
                });
            }
            if let Some(key) = decoder_key {
                let _ = DECODER_CACHE.try_with(|cache| {
                    *cache.borrow_mut() = Some(CachedDecoder { key, decoder });
                });
            }

            let img = image::RgbImage::from_raw(actual_w as u32, actual_h as u32, pixels)?;

            let mut jpeg_buf = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut jpeg_buf, image::ImageFormat::Jpeg)
                .ok()?;

            return Some(ThumbnailResult {
                data: jpeg_buf.into_inner(),
                format: ImageFormat::Jpeg,
                width: actual_w as u32,
                height: actual_h as u32,
                source: ThumbnailSource::PartialDecode,
                duration_secs,
                page_count: None,
            });
        }
    }

    None
}

// AVPixelFormat has the C int ABI on supported toolchains. Keep the decoded
// AVFrame.format as an integer: constructing a Rust enum for an unknown value
// would be undefined behavior, and the high-level Pixel conversion may panic.
#[cfg(feature = "video")]
const _: () = {
    assert!(std::mem::size_of::<std::ffi::c_int>() == 4);
    assert!(std::mem::size_of::<ffmpeg_next::ffi::AVPixelFormat>() == 4);
};

#[cfg(feature = "video")]
unsafe extern "C" {
    // These aliases preserve the C ABI while accepting raw pixel-format IDs.
    // Ask the linked library about support before context creation: some FFmpeg
    // versions assert in sws_getContext for unknown IDs rather than returning null.
    #[link_name = "sws_isSupportedInput"]
    fn sws_is_supported_input_raw(format: std::ffi::c_int) -> std::ffi::c_int;

    #[link_name = "sws_getContext"]
    fn sws_get_context_raw(
        src_w: std::ffi::c_int,
        src_h: std::ffi::c_int,
        src_format: std::ffi::c_int,
        dst_w: std::ffi::c_int,
        dst_h: std::ffi::c_int,
        dst_format: std::ffi::c_int,
        flags: std::ffi::c_int,
        src_filter: *mut ffmpeg_next::ffi::SwsFilter,
        dst_filter: *mut ffmpeg_next::ffi::SwsFilter,
        param: *const f64,
    ) -> *mut ffmpeg_next::ffi::SwsContext;
}

#[cfg(feature = "video")]
struct Scaler(std::ptr::NonNull<ffmpeg_next::ffi::SwsContext>);

#[cfg(feature = "video")]
impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: this guard uniquely owns the context returned by sws_getContext.
        unsafe { ffmpeg_next::ffi::sws_freeContext(self.0.as_ptr()) };
    }
}

#[cfg(feature = "video")]
struct CachedScaler {
    src_w: std::ffi::c_int,
    src_h: std::ffi::c_int,
    src_format: std::ffi::c_int,
    dst_w: std::ffi::c_int,
    dst_h: std::ffi::c_int,
    scaler: Scaler,
}

#[cfg(feature = "video")]
fn scale_to_rgb24(
    frame: &ffmpeg_next::frame::Video,
    dst_w: u32,
    dst_h: u32,
) -> Option<ffmpeg_next::frame::Video> {
    use ffmpeg_next::ffi;
    use std::{ffi::c_int, ptr};

    let dst_width = c_int::try_from(dst_w).ok()?;
    let dst_height = c_int::try_from(dst_h).ok()?;
    // SWS_BILINEAR from libswscale/swscale.h; ffmpeg-sys-next does not
    // expose this C macro consistently across target headers.
    const SWS_BILINEAR: c_int = 2;

    // SAFETY: frame owns a live AVFrame supplied by the decoder. Its source
    // format is read only as a C int, never converted to a Rust pixel enum.
    // The destination is allocated as known RGB24, and both frames remain alive
    // throughout the synchronous sws_scale call. FFmpeg's support query rejects
    // unknown/unsupported IDs; null and allocation/scale errors fail closed.
    unsafe {
        let src = &*frame.as_ptr();
        if src.width <= 0 || src.height <= 0 || dst_width <= 0 || dst_height <= 0 {
            return None;
        }
        if sws_is_supported_input_raw(src.format) <= 0 {
            return None;
        }
        let key = (src.width, src.height, src.format, dst_width, dst_height);
        let cached = SCALER_CACHE
            .try_with(|cache| cache.borrow_mut().take())
            .ok()
            .flatten();
        let scaler = match cached {
            Some(entry)
                if (
                    entry.src_w,
                    entry.src_h,
                    entry.src_format,
                    entry.dst_w,
                    entry.dst_h,
                ) == key =>
            {
                entry.scaler
            }
            Some(_) | None => Scaler(ptr::NonNull::new(sws_get_context_raw(
                key.0,
                key.1,
                key.2,
                key.3,
                key.4,
                ffi::AVPixelFormat::AV_PIX_FMT_RGB24 as c_int,
                SWS_BILINEAR,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            ))?),
        };

        let mut rgb = ffmpeg_next::frame::Video::empty();
        rgb.set_format(ffmpeg_next::format::Pixel::RGB24);
        rgb.set_width(dst_w);
        rgb.set_height(dst_h);
        if ffi::av_frame_get_buffer(rgb.as_mut_ptr(), 32) < 0 {
            return None;
        }
        let dst = &mut *rgb.as_mut_ptr();
        let rows = ffi::sws_scale(
            scaler.0.as_ptr(),
            src.data.as_ptr().cast(),
            src.linesize.as_ptr(),
            0,
            src.height,
            dst.data.as_ptr(),
            dst.linesize.as_ptr(),
        );
        let _ = SCALER_CACHE.try_with(|cache| {
            *cache.borrow_mut() = Some(CachedScaler {
                src_w: key.0,
                src_h: key.1,
                src_format: key.2,
                dst_w: key.3,
                dst_h: key.4,
                scaler,
            });
        });
        (rows == dst_height).then_some(rgb)
    }
}

#[cfg(test)]
#[cfg(feature = "video")]
mod tests {
    use super::*;

    fn initialized_yuv420p() -> ffmpeg_next::frame::Video {
        let mut frame = ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 4, 4);
        // Limited-range YUV red, including padding in each allocated plane.
        frame.data_mut(0).fill(81);
        frame.data_mut(1).fill(90);
        frame.data_mut(2).fill(240);
        frame
    }

    #[test]
    fn scale_yuv420p_to_rgb24() {
        let frame = initialized_yuv420p();
        let rgb = scale_to_rgb24(&frame, 2, 2).expect("YUV420P should scale to RGB24");
        assert_eq!(rgb.format(), ffmpeg_next::format::Pixel::RGB24);
        assert_eq!((rgb.width(), rgb.height()), (2, 2));
        for y in 0..2 {
            let start = y * rgb.stride(0);
            for pixel in rgb.data(0)[start..start + 6].as_chunks::<3>().0 {
                assert!(pixel[0] >= 252 && pixel[1] <= 2 && pixel[2] <= 2);
            }
        }
    }

    #[test]
    fn scale_unknown_pixel_format_returns_none() {
        let mut frame = initialized_yuv420p();
        // SAFETY: AVFrame.format is an integer, not a Rust enum. The owned
        // frame remains allocated, but its format ID is deliberately unknown.
        unsafe { (*frame.as_mut_ptr()).format = i32::MAX };
        assert!(scale_to_rgb24(&frame, 2, 2).is_none());
    }

    #[test]
    fn mpeg2_preview_excludes_slice_threading() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mpeg2-32x24.avi");
        let input = open_path(&path).expect("MPEG-2 fixture opens");
        let codec_params = input
            .streams()
            .best(ffmpeg_next::media::Type::Video)
            .expect("video stream")
            .parameters();
        let requested = preview_threading_config();
        assert_eq!(requested.kind, ffmpeg_next::codec::threading::Type::Frame);
        assert_eq!(requested.count, 1);
        let mut context = ffmpeg_next::codec::context::Context::from_parameters(codec_params)
            .expect("MPEG-2 parameters load");
        restrict_mpeg_threading(&mut context);
        let decoder = context.decoder().video().expect("MPEG-2 decoder opens");
        assert_ne!(
            decoder.threading().kind,
            ffmpeg_next::codec::threading::Type::Slice
        );
        drop(decoder);
        drop(input);

        let thumbnail = extract_video_thumbnail(&path, 32).expect("MPEG-2 preview");
        let preview = image::load_from_memory(&thumbnail.data).expect("JPEG preview");
        assert_eq!((preview.width(), preview.height()), (32, 24));
    }

    #[test]
    fn alternating_streams_reuse_decoders_safely() {
        // Same thread, alternating codecs/dimensions: the cached decoder
        // must never serve a stream whose parameters differ from its key.
        let mpeg2 = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mpeg2-32x24.avi");
        let mpeg4 = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red-blue-32x16.mp4");
        let mut previous: Vec<ThumbnailResult> = Vec::new();
        for round in 0..2 {
            let first = extract_video_thumbnail(&mpeg2, 32).expect("MPEG-2 preview");
            let second = extract_video_thumbnail(&mpeg4, 32).expect("MPEG-4 preview");
            assert_eq!((first.width, first.height), (32, 24), "round {round}");
            assert_eq!((second.width, second.height), (32, 16), "round {round}");
            if round == 1 {
                assert_eq!(first.data, previous[0].data);
                assert_eq!(second.data, previous[1].data);
            } else {
                previous = vec![first, second];
            }
        }
    }

    #[test]
    fn keyframe_dimensions_follow_the_preview_policy() {
        assert!(keyframe_dimensions_supported(1920, 1080));
        assert!(keyframe_dimensions_supported(0, 0));
        assert!(!keyframe_dimensions_supported(
            crate::modern_image::PREVIEW_MAX_DIMENSION + 1,
            1
        ));
        assert!(!keyframe_dimensions_supported(65_535, 65_535));
    }

    #[test]
    fn test_fit_dimensions_landscape() {
        assert_eq!(fit_dimensions(1920, 1080, 256), (256, 144));
    }

    #[test]
    fn test_fit_dimensions_portrait() {
        assert_eq!(fit_dimensions(1080, 1920, 256), (144, 256));
    }

    #[test]
    fn test_fit_dimensions_square() {
        assert_eq!(fit_dimensions(1000, 1000, 256), (256, 256));
    }

    #[test]
    fn test_fit_dimensions_already_small() {
        assert_eq!(fit_dimensions(100, 50, 256), (100, 50));
    }
}
