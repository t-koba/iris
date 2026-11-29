//! Iris-owned facade for JPEG XR previews.
//!
//! Iris used to patch a vendored copy of the `jpegxr` crate so that it built
//! with newer libclang and released its C decoder when initialization failed.
//! There is no vendored C decoder here: released `jxr` 0.5.2 is a pure-Rust,
//! MIT OR Apache-2.0 codec. This crate keeps the `jpegxr` name and version
//! used by Iris dependents, maps the source format to a jxr output format
//! without narrowing the preview format set, and counts decode sessions so a
//! failed decode cannot silently leak the work it started.
//!
//! The resource ceilings are supplied by the caller through [`DecodeLimits`];
//! Iris preview policy owns the numbers, this facade only enforces them before
//! `jxr` allocates output samples.

use jxr::{
    AlphaHandling, AnnexABitDepth, AnnexAPixelFormat, BackendRequest, ChannelLayout, ColorFormat,
    DecodeRequest, ImageInfo, JxrError, JxrErrorKind, JxrView, PixelFormat, SampleFormat,
};

pub use jxr::DecodeLimits;
pub use jxr::{DecodeLimits as Limits, JxrError as Error};

/// Parse-time and decode-time sessions started and finished by this facade.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SessionCounts {
    started: usize,
    finished: usize,
}

thread_local! {
    static SESSIONS: std::cell::Cell<SessionCounts> =
        const { std::cell::Cell::new(SessionCounts { started: 0, finished: 0 }) };
}

struct SessionGuard;

impl SessionGuard {
    fn start() -> Self {
        SESSIONS.with(|counts| {
            let current = counts.get();
            counts.set(SessionCounts {
                started: current.started.saturating_add(1),
                finished: current.finished,
            });
        });
        Self
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        SESSIONS.with(|counts| {
            let current = counts.get();
            counts.set(SessionCounts {
                started: current.started,
                finished: current.finished.saturating_add(1),
            });
        });
    }
}

/// Started and finished decode sessions on the current thread.
///
/// Both parsing and decoding are counted: an invalid header may fail before a
/// decoder exists, but it still must not leave an unfinished session behind.
#[must_use]
pub fn decoder_counts() -> (u64, u64) {
    SESSIONS.with(|counts| {
        let counts = counts.get();
        (counts.started as u64, counts.finished as u64)
    })
}

/// Color organization of the bytes returned by [`DecodedPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Luma,
    Rgb,
    Cmyk,
}

/// Sample representation of the bytes returned by [`DecodedPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleDepth {
    Bit1,
    Eight,
    Sixteen,
    ThirtyTwoF,
    Rgb555,
    Rgb565,
    Rgb101010,
}

/// Description of the tightly addressed sample buffer in a preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelInfo {
    pub width: u32,
    pub height: u32,
    pub channels: usize,
    pub bits_per_pixel: usize,
    pub color: Color,
    pub depth: SampleDepth,
    pub has_alpha: bool,
    pub premultiplied_alpha: bool,
    pub bgr: bool,
}

/// Decoded samples in host byte order, with one `stride`-byte row per scanline.
#[derive(Debug)]
pub struct DecodedPreview {
    pub info: PixelInfo,
    pub stride: usize,
    pub samples: Vec<u8>,
}

/// A parsed, borrowed JPEG XR image. Parsing allocates no output samples.
pub struct Preview<'a> {
    view: JxrView<'a>,
}

impl<'a> Preview<'a> {
    /// Parse a raw codestream or an Annex-A file, failing closed on bad input.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, JxrError> {
        let _session = SessionGuard::start();
        Ok(Self {
            view: JxrView::parse(bytes)?,
        })
    }

    /// Dimensions declared by the header, before any output allocation.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        self.view.info().dimensions()
    }

    /// Decode the whole image into preview bytes, subject to `limits`.
    ///
    /// The limits are checked before jxr plans or allocates output. The CPU
    /// backend is explicit so a future GPU feature cannot change preview bytes.
    pub fn decode(&self, limits: DecodeLimits) -> Result<DecodedPreview, JxrError> {
        let _session = SessionGuard::start();
        let info = self.view.info();
        let (width, height) = info.dimensions();
        limits.check_dimensions(width, height)?;
        limits.check_components(info.primary.color_format.component_count().unwrap_or(0))?;
        limits.check_tiles(info.tiles.tile_count()?)?;
        limits.check_compressed_bytes(self.view.bytes().len())?;

        let output = output_format(info)?;
        let descriptor = pixel_info(info, output)?;
        let request = DecodeRequest::new(output)
            .with_limits(limits)
            .with_alpha(AlphaHandling::Preserve)
            .with_backend(BackendRequest::Cpu);
        let image = self.view.decoder().decode(&request)?;
        image.validate_layout()?;
        if image.planes.len() != 1 || image.format != output {
            return Err(JxrError::new(
                JxrErrorKind::InternalInvariant,
                "single interleaved JPEG XR preview plane",
            ));
        }
        let plane = image.planes[0];
        if plane.width != width
            || plane.height != height
            || usize::from(plane.channels) != descriptor.channels
        {
            return Err(JxrError::new(
                JxrErrorKind::InternalInvariant,
                "JPEG XR preview plane geometry",
            ));
        }
        let tight_row = output.row_bytes(width)?;
        if plane.row_stride_bytes < tight_row {
            return Err(JxrError::new(
                JxrErrorKind::InternalInvariant,
                "JPEG XR preview row stride",
            ));
        }
        let mut bytes = native_bytes(image.samples);
        let stride = plane.row_stride_bytes;
        let end = stride
            .checked_mul(height as usize)
            .ok_or_else(|| JxrError::arithmetic("JPEG XR preview byte extent"))?;
        let start = plane.byte_offset;
        if start
            .checked_add(end)
            .is_none_or(|total| total > bytes.len())
        {
            return Err(JxrError::new(
                JxrErrorKind::InternalInvariant,
                "JPEG XR preview plane range",
            ));
        }
        // `native_bytes` has already produced one host-order buffer. Trim the
        // validated plane range in place instead of cloning it into a second
        // full-frame allocation.
        bytes.drain(..start);
        bytes.truncate(end);
        Ok(DecodedPreview {
            info: PixelInfo {
                width,
                height,
                ..descriptor
            },
            stride,
            samples: bytes,
        })
    }
}

fn unsupported(operation: &'static str) -> JxrError {
    JxrError::new(JxrErrorKind::Unsupported, operation)
}

/// Choose the closest lossless output format for the source, including the
/// 1-bit, 8-bit, 16-bit, packed and floating-point formats Iris previews used
/// with the old decoder.
fn output_format(info: &ImageInfo) -> Result<PixelFormat, JxrError> {
    if let Some(AnnexAPixelFormat::Known(annex)) = info.metadata.annex_a_pixel_format {
        let packed = match annex.bit_depth {
            AnnexABitDepth::Rgb555 => Some(PixelFormat::Rgb555),
            AnnexABitDepth::Rgb565 => Some(PixelFormat::Rgb565),
            AnnexABitDepth::Rgb101010 => Some(PixelFormat::Rgb101010),
            _ => None,
        };
        if let Some(format) = packed {
            return Ok(format);
        }
    }
    let layout = match info.primary.color_format {
        ColorFormat::Luma => {
            if info.alpha_mode == jxr::AlphaMode::None {
                ChannelLayout::Luma
            } else {
                ChannelLayout::LumaAlpha
            }
        }
        ColorFormat::Rgb | ColorFormat::Yuv(_) => {
            if info.alpha_mode == jxr::AlphaMode::None {
                ChannelLayout::Rgb
            } else {
                ChannelLayout::Rgba
            }
        }
        ColorFormat::Cmyk | ColorFormat::CmykDirect | ColorFormat::YuvK => {
            if info.alpha_mode == jxr::AlphaMode::None {
                ChannelLayout::Cmyk
            } else {
                ChannelLayout::Cmyka
            }
        }
        _ => return Err(unsupported("JPEG XR preview color format")),
    };
    match info.primary.sample_format {
        SampleFormat::Bit1 => Ok(PixelFormat::BitPacked(ChannelLayout::Luma)),
        SampleFormat::Unsigned { bits: 8 } => Ok(PixelFormat::U8(layout)),
        SampleFormat::Unsigned { bits: 10 } if layout == ChannelLayout::Rgb => {
            Ok(PixelFormat::Rgb101010)
        }
        SampleFormat::Unsigned { bits: 16 } => Ok(PixelFormat::U16(layout)),
        // jxr converts half, single and fixed-point sources to F32, which the
        // Iris tone mapper already understands.
        SampleFormat::Float16
        | SampleFormat::Float32
        | SampleFormat::FixedPoint { .. }
        | SampleFormat::Signed { .. } => Ok(PixelFormat::F32(layout)),
        _ => Err(unsupported("JPEG XR preview sample format")),
    }
}

fn pixel_info(info: &ImageInfo, output: PixelFormat) -> Result<PixelInfo, JxrError> {
    let color = match info.primary.color_format {
        ColorFormat::Luma => Color::Luma,
        ColorFormat::Rgb | ColorFormat::Yuv(_) => Color::Rgb,
        ColorFormat::Cmyk | ColorFormat::CmykDirect | ColorFormat::YuvK => Color::Cmyk,
        _ => return Err(unsupported("JPEG XR preview color format")),
    };
    let (depth, bits_per_pixel): (SampleDepth, usize) = match output {
        PixelFormat::BitPacked(_) => (SampleDepth::Bit1, 1),
        PixelFormat::U8(_) => (SampleDepth::Eight, 8),
        PixelFormat::U16(_) => (SampleDepth::Sixteen, 16),
        PixelFormat::F32(_) => (SampleDepth::ThirtyTwoF, 32),
        PixelFormat::Rgb555 => (SampleDepth::Rgb555, 16),
        PixelFormat::Rgb565 => (SampleDepth::Rgb565, 16),
        PixelFormat::Rgb101010 => (SampleDepth::Rgb101010, 32),
        _ => return Err(unsupported("JPEG XR preview output format")),
    };
    let channels = usize::from(output.channel_count());
    // jxr converts a BGR source into the requested RGB output layout, so the
    // returned bytes are never BGR-ordered even when the file declares BGRA.
    let bgr = matches!(
        output.channel_layout(),
        Some(ChannelLayout::Bgr | ChannelLayout::Bgra)
    );
    Ok(PixelInfo {
        width: info.width,
        height: info.height,
        channels,
        bits_per_pixel: bits_per_pixel
            .checked_mul(channels)
            .ok_or_else(|| JxrError::arithmetic("JPEG XR preview bits per pixel"))?,
        color,
        depth,
        has_alpha: output.has_alpha(),
        premultiplied_alpha: info.premultiplied_alpha,
        bgr,
    })
}

fn native_bytes(samples: jxr::DecodedSamples) -> Vec<u8> {
    fn flatten<T: Copy, const N: usize>(values: Vec<T>, bytes: fn(T) -> [u8; N]) -> Vec<u8> {
        let mut out = Vec::with_capacity(values.len() * N);
        for value in values {
            out.extend_from_slice(&bytes(value));
        }
        out
    }
    match samples {
        // Byte formats need no conversion: move jxr's own allocation forward.
        jxr::DecodedSamples::BitPacked(values) | jxr::DecodedSamples::U8(values) => values,
        jxr::DecodedSamples::U16(values) => flatten(values, u16::to_le_bytes),
        jxr::DecodedSamples::I16(values) => flatten(values, i16::to_le_bytes),
        jxr::DecodedSamples::I32(values) => flatten(values, i32::to_le_bytes),
        jxr::DecodedSamples::F16(values) => flatten(values, u16::to_le_bytes),
        jxr::DecodedSamples::F32(values) => flatten(values, f32::to_le_bytes),
        jxr::DecodedSamples::Rgb555(values) | jxr::DecodedSamples::Rgb565(values) => {
            flatten(values, u16::to_le_bytes)
        }
        jxr::DecodedSamples::Rgb101010(values) | jxr::DecodedSamples::Rgbe(values) => {
            flatten(values, u32::to_le_bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../thumb-preview/tests/fixtures/panel-hdr.jxr");

    #[test]
    fn invalid_input_fails_closed_without_leaving_a_session() {
        let (started_before, finished_before) = decoder_counts();
        assert!(Preview::parse(&[0; 2]).is_err());
        let (started_after, finished_after) = decoder_counts();
        assert!(
            started_after > started_before,
            "invalid input was not counted"
        );
        assert_eq!(
            started_after - started_before,
            finished_after - finished_before
        );
    }

    #[test]
    fn fixture_decodes_f32_rgba_and_balances_sessions() {
        let (started_before, finished_before) = decoder_counts();
        let preview = Preview::parse(FIXTURE).expect("fixture header");
        assert_eq!(preview.dimensions(), (3440, 1440));
        let decoded = preview
            .decode(DecodeLimits {
                max_width: 65_535,
                max_height: 65_535,
                max_pixels: 128_000_000,
                ..DecodeLimits::default()
            })
            .expect("fixture decode");
        assert_eq!(decoded.info.depth, SampleDepth::ThirtyTwoF);
        assert_eq!(decoded.info.color, Color::Rgb);
        assert_eq!(decoded.info.channels, 4);
        assert_eq!(decoded.info.bits_per_pixel, 128);
        assert!(decoded.info.has_alpha);
        assert!(!decoded.info.premultiplied_alpha);
        assert_eq!(decoded.samples.len(), decoded.stride * 1440);
        let mut hash: u64 = 0xcbf29ce484222325;
        for &byte in &decoded.samples {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        assert_eq!(hash, 0x050a86b184ada325, "pinned fixture preview bytes");
        let (started_after, finished_after) = decoder_counts();
        assert_eq!(
            started_after - started_before,
            finished_after - finished_before
        );
    }

    #[test]
    fn lossless_eight_sixteen_and_one_bit_sources_keep_their_format() {
        use jxr::{EncodeRequest, PixelFormat, SourceImage, SourceSamples};

        let encode = |format, samples: SourceSamples<'_>| {
            let image = SourceImage::new(16, 16, format, samples).expect("source image");
            jxr::encode(&image, &EncodeRequest::lossless()).expect("encode")
        };
        let limits = || DecodeLimits {
            max_width: 65_535,
            max_height: 65_535,
            max_pixels: 128_000_000,
            ..DecodeLimits::default()
        };

        let u8_bytes = vec![128; 16 * 16 * 3];
        let encoded = encode(
            PixelFormat::U8(ChannelLayout::Rgb),
            SourceSamples::U8(&u8_bytes),
        );
        let preview = Preview::parse(&encoded)
            .expect("u8 header")
            .decode(limits())
            .expect("u8 decode");
        assert_eq!(preview.info.depth, SampleDepth::Eight);
        assert_eq!(preview.info.color, Color::Rgb);
        assert_eq!(preview.info.channels, 3);
        assert_eq!(preview.samples, u8_bytes);

        let u16_samples = vec![0x1234; 16 * 16 * 3];
        let encoded = encode(
            PixelFormat::U16(ChannelLayout::Rgb),
            SourceSamples::U16(&u16_samples),
        );
        let preview = Preview::parse(&encoded)
            .expect("u16 header")
            .decode(limits())
            .expect("u16 decode");
        assert_eq!(preview.info.depth, SampleDepth::Sixteen);
        assert_eq!(preview.info.bits_per_pixel, 48);
        assert_eq!(
            preview.samples,
            u16_samples
                .iter()
                .flat_map(|value| u16::to_le_bytes(*value))
                .collect::<Vec<_>>()
        );

        let packed = vec![0b1010_1010; 2 * 16];
        let encoded = encode(
            PixelFormat::BitPacked(ChannelLayout::Luma),
            SourceSamples::BitPacked(&packed),
        );
        let preview = Preview::parse(&encoded)
            .expect("bit-packed header")
            .decode(limits())
            .expect("bit decode");
        assert_eq!(preview.info.depth, SampleDepth::Bit1);
        assert_eq!(preview.info.channels, 1);
        assert_eq!(preview.info.bits_per_pixel, 1);
        assert_eq!(preview.stride, 2);
    }

    #[test]
    fn bgra_source_is_returned_as_rgba_without_a_stale_bgr_flag() {
        use jxr::{EncodeRequest, PixelFormat, SourceImage, SourceSamples};

        // Blue, green, red, alpha in the source. jxr converts it to the
        // requested RGBA output, so the facade must not ask Iris to swap R/B.
        let bgra = [10, 20, 30, 255];
        let samples: Vec<u8> = bgra.repeat(16 * 16);
        let image = SourceImage::new(
            16,
            16,
            PixelFormat::U8(ChannelLayout::Bgra),
            SourceSamples::U8(&samples),
        )
        .expect("source image");
        let encoded = jxr::encode(&image, &EncodeRequest::lossless()).expect("encode");
        let preview = Preview::parse(&encoded)
            .expect("header")
            .decode(DecodeLimits {
                max_width: 65_535,
                max_height: 65_535,
                max_pixels: 128_000_000,
                ..DecodeLimits::default()
            })
            .expect("decode");
        assert!(!preview.info.bgr);
        assert_eq!(preview.info.channels, 4);
        assert_eq!(&preview.samples[..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn limits_reject_oversized_declarations_before_decode() {
        let preview = Preview::parse(FIXTURE).expect("fixture header");
        let error = preview
            .decode(DecodeLimits {
                max_width: 1024,
                ..DecodeLimits::default()
            })
            .expect_err("width limit");
        assert_eq!(
            error.kind,
            JxrErrorKind::LimitExceeded {
                limit: jxr::LimitKind::Width,
                requested: 3440,
                maximum: 1024,
            }
        );
        let error = preview
            .decode(DecodeLimits {
                max_pixels: 1_000_000,
                ..DecodeLimits::default()
            })
            .expect_err("pixel limit");
        assert_eq!(
            error.kind,
            JxrErrorKind::LimitExceeded {
                limit: jxr::LimitKind::Pixels,
                requested: 3440 * 1440,
                maximum: 1_000_000,
            }
        );
    }
}
