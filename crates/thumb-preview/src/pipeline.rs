use crate::io::binary_reader::{RemoteRangeReader, RemoteWindowSource};
use crate::pipeline_memory::{
    read_full_with_prefix_with_budget, should_fallback_to_temp_file, BufferedInput,
};
use crate::{encoded::passthrough_encoded_image, image_generic, jpeg, pdf, raw, video};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::{ObjectKey, ObjectRef};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use std::io;
use std::path::Path;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const JPEG_HEADER_PROBE_BYTES: u64 = 64 * 1024;
const ENCODED_IMAGE_HEADER_PROBE_BYTES: u64 = 128 * 1024;
const RAW_MIME_EXTENSION_HINTS: &[(&str, &str)] = &[
    ("image/x-adobe-dng", "dng"),
    ("image/x-canon-cr2", "cr2"),
    ("image/x-nikon-nef", "nef"),
    ("image/x-nikon-nrw", "nrw"),
    ("image/x-sony-arw", "arw"),
    ("image/x-olympus-orf", "orf"),
    ("image/x-panasonic-rw2", "rw2"),
    ("image/x-canon-cr3", "cr3"),
    ("image/x-fuji-raf", "raf"),
    ("image/x-sigma-x3f", "x3f"),
];

/// Per-rendition input limits for the backend thumbnail decoder. Zero disables direct tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectThumbnailLimits {
    /// Maximum width and height in pixels before resizing (default 512 each).
    pub max_edge_px: u32,
    /// `image` decoder allocation budget in bytes (default 8 MiB), not total RAM.
    pub max_alloc_bytes: u64,
}

impl Default for DirectThumbnailLimits {
    fn default() -> Self {
        Self {
            max_edge_px: 512,
            max_alloc_bytes: 8 * 1024 * 1024,
        }
    }
}

struct FileMemoryReservations {
    decoded_pixels: Option<image_generic::GenericDecodeReservation>,
    input: Option<MemoryBudgetPermit>,
    budget: Arc<MemoryBudget>,
}

/// Fetches thumbnails in order of preference:
///
/// 1. the backend's direct thumbnail API, when the capability exists
/// 2. embedded preview extraction
/// 3. decoding from a partial read
/// 4. decoding the whole file
pub struct ThumbnailPipeline;

/// Revision observed alongside the length, never inferred from a display path.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Revision {
    pub mtime: Option<std::time::SystemTime>,
    pub etag: Option<String>,
}

/// Provenance of the size used by decoders that seek through remote ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSize {
    /// Just observed, even if the metadata did not provide a length.
    Current(Option<u64>, Revision),
    /// Catalog metadata was found; refresh it before using the length as EOF.
    Cached,
    /// No metadata was available for ranges; thumbnail generation may download the whole file.
    Unavailable,
}

fn cancellation_error() -> BackendError {
    BackendError::Internal(Box::new(io::Error::new(
        io::ErrorKind::Interrupted,
        "thumbnail generation canceled",
    )))
}

fn ensure_not_cancelled(cancel_token: &CancellationToken) -> Result<(), BackendError> {
    if cancel_token.is_cancelled() {
        Err(cancellation_error())
    } else {
        Ok(())
    }
}

fn raw_extension_hint(file_path: &Path, content_type: Option<&str>) -> Option<&'static str> {
    if file_path.extension().is_some() {
        return None;
    }
    // Exact TIFF-based RAW MIME types select existing parsers; generic RAW MIME is ambiguous.
    let media_type = content_type?.split(';').next()?.trim();
    RAW_MIME_EXTENSION_HINTS
        .iter()
        .find_map(|(mime, extension)| media_type.eq_ignore_ascii_case(mime).then_some(*extension))
}

fn raw_support_error(file_path: &Path, extension_hint: Option<&str>) -> Option<BackendError> {
    if !raw::supports_any_raw_thumbnails() {
        return Some(BackendError::Unsupported {
            operation: "raw thumbnail generation without raw feature",
        });
    }
    let extension = match file_path.extension() {
        Some(extension) => extension.to_str(),
        None => extension_hint,
    };
    let Some(extension) = extension else {
        return Some(BackendError::Unsupported {
            operation: "raw extension unsupported",
        });
    };
    if !raw::supports_raw_extension(extension) {
        return Some(BackendError::Unsupported {
            operation: "raw extension unsupported",
        });
    }
    None
}

impl ThumbnailPipeline {
    #[tracing::instrument(
        skip(backend, hint, cancel_token),
        fields(path = %object.display_path, max_dimension = hint.max_dimension)
    )]
    /// Tries each pipeline stage in order through the backend adapter.
    pub async fn generate(
        backend: Arc<dyn BackendAdapter>,
        object: &ObjectRef,
        source_size: SourceSize,
        direct_limits: DirectThumbnailLimits,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, BackendError> {
        ensure_not_cancelled(cancel_token)?;
        let file_type = classify_for_local_path(Path::new(&object.display_path), content_type);
        // Keep document and video metadata generation intact. When the original
        // already fits the header probe, a separate rendition buys little.
        let probe_size = match file_type {
            Some(MediaFormat::Jpeg) => JPEG_HEADER_PROBE_BYTES,
            Some(MediaFormat::Image | MediaFormat::ModernImage | MediaFormat::Raw) => {
                ENCODED_IMAGE_HEADER_PROBE_BYTES
            }
            _ => 0,
        };
        if probe_size != 0
            && direct_limits.max_edge_px != 0
            && direct_limits.max_alloc_bytes != 0
            && !matches!(source_size, SourceSize::Current(Some(size), _) if size <= probe_size)
            && backend.capabilities().can_direct_thumbnail
        {
            let direct = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(cancellation_error()),
                result = backend.get_thumbnail(object, hint.clone()) => result,
            };
            ensure_not_cancelled(cancel_token)?;
            match direct {
                Ok(data) => {
                    let edge = hint.max_dimension;
                    let decoded = tokio::task::spawn_blocking(move || {
                        image_generic::decode_direct(data, edge, direct_limits)
                    })
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                    ensure_not_cancelled(cancel_token)?;
                    if let Some(tile) = decoded {
                        return Ok(tile);
                    }
                }
                Err(BackendError::Unsupported { .. }) => {}
                Err(e) => return Err(e),
            }
        }

        let input_context = ImageInputContext {
            backend: backend.as_ref(),
            object,
            hint,
            content_type,
            cancel_token,
        };

        match file_type {
            Some(MediaFormat::Jpeg) => {
                // Read only the head for EXIF thumbnail extraction.
                let header_data = read_partial(
                    backend.as_ref(),
                    object,
                    0,
                    JPEG_HEADER_PROBE_BYTES,
                    cancel_token,
                )
                .await?;
                if let Some(result) =
                    jpeg::extract_embedded_jpeg_thumbnail(&header_data, hint.max_dimension)
                {
                    return Ok(result);
                }
                // Small JPEGs are passed through without decoding.
                if let Some((width, height)) = jpeg::jpeg_dimensions(&header_data) {
                    if width <= hint.max_dimension && height <= hint.max_dimension {
                        let full_data = match input_context
                            .complete(header_data, JPEG_HEADER_PROBE_BYTES, "jpeg passthrough")
                            .await?
                        {
                            CompleteImageInput::Buffered(data) => data,
                            CompleteImageInput::Generated(result) => return Ok(result),
                        };
                        ensure_not_cancelled(cancel_token)?;
                        return Ok(ThumbnailResult {
                            data: full_data.into_data(),
                            format: ImageFormat::Jpeg,
                            width,
                            height,
                            source: ThumbnailSource::OriginalEncoded,
                            duration_secs: None,
                            page_count: None,
                        });
                    }
                }
                // No EXIF thumbnail and a large JPEG: decode in memory (no temp file).
                let full_data = match input_context
                    .complete(header_data, JPEG_HEADER_PROBE_BYTES, "jpeg decode")
                    .await?
                {
                    CompleteImageInput::Buffered(data) => data,
                    CompleteImageInput::Generated(result) => return Ok(result),
                };
                let hint = hint.clone();
                decode_in_memory(full_data, hint, cancel_token).await
            }
            Some(MediaFormat::Image | MediaFormat::ModernImage) => {
                let header_data = read_partial(
                    backend.as_ref(),
                    object,
                    0,
                    ENCODED_IMAGE_HEADER_PROBE_BYTES,
                    cancel_token,
                )
                .await?;
                // If the header probe allows passthrough, read everything and return it as is.
                if let Some(info) = image_generic::probe_passthrough_candidate(&header_data, hint) {
                    let full_data = match input_context
                        .complete(
                            header_data,
                            ENCODED_IMAGE_HEADER_PROBE_BYTES,
                            "encoded image passthrough",
                        )
                        .await?
                    {
                        CompleteImageInput::Buffered(data) => data,
                        CompleteImageInput::Generated(result) => return Ok(result),
                    };
                    ensure_not_cancelled(cancel_token)?;
                    return Ok(passthrough_encoded_image(
                        full_data.into_data(),
                        info,
                        ThumbnailSource::OriginalEncoded,
                    ));
                }
                // Otherwise decode in memory (no temp file).
                let full_data = match input_context
                    .complete(
                        header_data,
                        ENCODED_IMAGE_HEADER_PROBE_BYTES,
                        "encoded image decode",
                    )
                    .await?
                {
                    CompleteImageInput::Buffered(data) => data,
                    CompleteImageInput::Generated(result) => return Ok(result),
                };
                let hint = hint.clone();
                decode_in_memory(full_data, hint, cancel_token).await
            }
            Some(MediaFormat::Raw) => {
                let file_path = Path::new(&object.display_path);
                let extension_hint = raw_extension_hint(file_path, content_type);
                if let Some(error) = raw_support_error(file_path, extension_hint) {
                    return Err(error);
                }
                if let Some(result) = raw::extract_raw_thumbnail_from_backend(
                    backend,
                    object,
                    extension_hint,
                    hint.max_dimension,
                    cancel_token,
                )
                .await?
                {
                    return Ok(result);
                }
                Err(BackendError::Unsupported {
                    operation: "raw embedded preview missing",
                })
            }
            Some(kind @ (MediaFormat::Pdf | MediaFormat::Video)) => {
                require_media_decoder(kind)?;
                if let Some(info) =
                    media_range_info(kind, backend.as_ref(), object, source_size, cancel_token)
                        .await?
                {
                    let result = remote_media(
                        backend,
                        object,
                        info,
                        kind,
                        Some(hint.max_dimension),
                        cancel_token,
                    )
                    .await?;
                    return media_thumbnail_result(kind, result.1, cancel_token);
                }
                generate_from_downloaded_temp_path(
                    backend.as_ref(),
                    object,
                    hint,
                    content_type,
                    cancel_token,
                )
                .await
            }
            None => Err(BackendError::Unsupported {
                operation: "thumbnail for unknown file type",
            }),
        }
    }

    /// Metadata probes never download the full object as a fallback.
    pub async fn extract_pdf_page_count(
        backend: Arc<dyn BackendAdapter>,
        object: &ObjectRef,
        source_size: SourceSize,
        cancel_token: &CancellationToken,
    ) -> Result<Option<u32>, BackendError> {
        Ok(
            Self::probe(MediaFormat::Pdf, backend, object, source_size, cancel_token)
                .await?
                .and_then(|n| n.try_into().ok()),
        )
    }

    pub async fn extract_video_duration(
        backend: Arc<dyn BackendAdapter>,
        object: &ObjectRef,
        source_size: SourceSize,
        cancel_token: &CancellationToken,
    ) -> Result<Option<u64>, BackendError> {
        Self::probe(
            MediaFormat::Video,
            backend,
            object,
            source_size,
            cancel_token,
        )
        .await
    }

    async fn probe(
        kind: MediaFormat,
        backend: Arc<dyn BackendAdapter>,
        object: &ObjectRef,
        source_size: SourceSize,
        cancel_token: &CancellationToken,
    ) -> Result<Option<u64>, BackendError> {
        ensure_not_cancelled(cancel_token)?;
        let Some(info) =
            media_range_info(kind, backend.as_ref(), object, source_size, cancel_token).await?
        else {
            return Ok(None);
        };
        Ok(
            remote_media(backend, object, info, kind, None, cancel_token)
                .await?
                .0,
        )
    }

    /// Generates a local thumbnail, waiting for shared memory capacity when needed.
    pub async fn generate_from_path(
        file_path: &Path,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, BackendError> {
        generate_file_with_budget(
            file_path.to_path_buf(),
            None,
            hint.clone(),
            content_type.map(str::to_owned),
            cancel_token.clone(),
            MediaInput::Local,
            MemoryBudget::global(),
        )
        .await
    }

    fn generate_file_with_reservation(
        file_path: &Path,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
        input: MediaInput<'_>,
        reservations: FileMemoryReservations,
    ) -> Result<ThumbnailResult, BackendError> {
        let FileMemoryReservations {
            decoded_pixels,
            input: input_permit,
            budget,
        } = reservations;
        ensure_not_cancelled(cancel_token)?;
        let file_type = classify_for_local_path(file_path, content_type);
        match file_type {
            Some(MediaFormat::Jpeg) => local_thumbnail_result(
                jpeg::extract_jpeg_thumbnail_from_path_with_budget(
                    file_path,
                    hint.max_dimension,
                    input_permit,
                    &budget,
                ),
                "jpeg thumbnail generation failed",
                cancel_token,
            ),
            Some(MediaFormat::Image | MediaFormat::ModernImage) => local_thumbnail_result(
                image_generic::image_path_with_memory_reservations(
                    file_path,
                    hint,
                    cancel_token,
                    input,
                    decoded_pixels,
                    input_permit,
                    &budget,
                ),
                "image thumbnail generation failed",
                cancel_token,
            ),
            Some(MediaFormat::Raw) => {
                let extension_hint = raw_extension_hint(file_path, content_type);
                if let Some(error) = raw_support_error(file_path, extension_hint) {
                    return Err(error);
                }

                let result = raw::extract_raw_thumbnail_with_hint(
                    file_path,
                    extension_hint,
                    hint.max_dimension,
                    cancel_token,
                );
                if let Some(thumbnail) = result {
                    return Ok(thumbnail);
                }
                ensure_not_cancelled(cancel_token)?;
                Err(BackendError::Unsupported {
                    operation: "raw embedded preview missing",
                })
            }
            Some(kind @ (MediaFormat::Video | MediaFormat::Pdf)) => {
                require_media_decoder(kind)?;
                let edge = hint.max_dimension;
                let (_, thumbnail) =
                    decode_local_media(kind, file_path, Some(edge), cancel_token, input);
                media_thumbnail_result(kind, thumbnail, cancel_token)
            }
            None => {
                // Unknown formats are still tried with the `image` crate for local files.
                local_thumbnail_result(
                    image_generic::image_path_with_memory_reservations(
                        file_path,
                        hint,
                        cancel_token,
                        input,
                        decoded_pixels,
                        input_permit,
                        &budget,
                    ),
                    "image thumbnail generation failed",
                    cancel_token,
                )
            }
        }
    }
}

fn classify_content_type(content_type: Option<&str>) -> Option<MediaFormat> {
    let media_type = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    match media_type.as_str() {
        "image/jpeg" | "image/jpg" | "image/pjpeg" | "image/x-jpeg" | "application/x-jpg"
        | "application/x-jpeg" => Some(MediaFormat::Jpeg),
        "application/pdf"
        | "application/x-pdf"
        | "application/acrobat"
        | "text/pdf"
        | "text/x-pdf" => Some(MediaFormat::Pdf),
        "application/vnd.ms-photo" | "application/x-jpeg-xr" => Some(MediaFormat::Image),
        _ if is_raw_content_type(&media_type) => Some(MediaFormat::Raw),
        _ if media_type.starts_with("video/") => Some(MediaFormat::Video),
        _ if media_type.starts_with("image/") => Some(MediaFormat::Image),
        _ => None,
    }
}

fn classify_for_local_path(file_path: &Path, content_type: Option<&str>) -> Option<MediaFormat> {
    let by_extension = MediaFormat::from_path(file_path);
    // RAW extensions win over MIME so DNG is not treated as image/tiff.
    if by_extension == Some(MediaFormat::Raw) {
        return by_extension;
    }
    classify_content_type(content_type).or(by_extension)
}

fn is_raw_content_type(media_type: &str) -> bool {
    let Some(subtype) = media_type
        .strip_prefix("image/")
        .or_else(|| media_type.strip_prefix("application/"))
    else {
        return false;
    };
    matches!(
        subtype,
        "x-canon-cr2"
            | "x-canon-cr3"
            | "x-nikon-nef"
            | "x-nikon-nrw"
            | "x-sony-arw"
            | "x-fuji-raf"
            | "x-olympus-orf"
            | "x-panasonic-rw2"
            | "x-adobe-dng"
            | "x-sigma-x3f"
            | "x-raw"
    )
}

enum CompleteImageInput {
    Buffered(BufferedInput),
    Generated(ThumbnailResult),
}

struct ImageInputContext<'a> {
    backend: &'a dyn BackendAdapter,
    object: &'a ObjectRef,
    hint: &'a ThumbnailHint,
    content_type: Option<&'a str>,
    cancel_token: &'a CancellationToken,
}

impl ImageInputContext<'_> {
    async fn complete(
        &self,
        prefix: Vec<u8>,
        requested_prefix_len: u64,
        operation: &'static str,
    ) -> Result<CompleteImageInput, BackendError> {
        let budget = MemoryBudget::global();
        match read_full_with_prefix_with_budget(
            self.backend,
            self.object,
            prefix,
            requested_prefix_len as usize,
            operation,
            &budget,
        )
        .await
        {
            Ok(data) => Ok(CompleteImageInput::Buffered(data)),
            Err(error) if should_fallback_to_temp_file(&error) => {
                generate_from_downloaded_temp_path(
                    self.backend,
                    self.object,
                    self.hint,
                    self.content_type,
                    self.cancel_token,
                )
                .await
                .map(CompleteImageInput::Generated)
            }
            Err(error) => Err(error),
        }
    }
}

async fn read_partial(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    offset: u64,
    length: u64,
    cancel_token: &CancellationToken,
) -> Result<Vec<u8>, BackendError> {
    ensure_not_cancelled(cancel_token)?;
    let handle = backend
        .read(
            object,
            Some(ByteRange {
                offset,
                length: Some(length),
            }),
        )
        .await?;

    let invalid_range = || {
        BackendError::Internal(Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "backend returned an unexpected thumbnail range",
        )))
    };
    let declared_length = handle.content_length;
    if handle.content_range.as_ref().is_some_and(|range| {
        range.offset != offset
            || range
                .length
                .is_some_and(|range_length| range_length > length)
    }) || declared_length.is_some_and(|range_length| range_length > length)
    {
        return Err(invalid_range());
    }

    let capacity =
        usize::try_from(length).map_err(|error| BackendError::Internal(Box::new(error)))?;
    let mut data = Vec::with_capacity(capacity);
    let reader = handle.stream;
    reader
        .take(length.saturating_add(1))
        .read_to_end(&mut data)
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    ensure_not_cancelled(cancel_token)?;

    let actual_length = data.len() as u64;
    if actual_length > length || declared_length.is_some_and(|expected| expected != actual_length) {
        return Err(invalid_range());
    }

    Ok(data)
}

async fn decode_in_memory(
    data: BufferedInput,
    hint: ThumbnailHint,
    cancel_token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    decode_in_memory_with_budget(data, hint, cancel_token, MemoryBudget::global()).await
}

async fn decode_in_memory_with_budget(
    data: BufferedInput,
    hint: ThumbnailHint,
    cancel_token: &CancellationToken,
    budget: Arc<MemoryBudget>,
) -> Result<ThumbnailResult, BackendError> {
    ensure_not_cancelled(cancel_token)?;
    let requested = image_generic::generic_decode_reservation_bytes_from_data(&data.data, &hint)
        .map_err(|_| BackendError::Unsupported {
            operation: "thumbnail decoded pixel allocation exceeds memory budget",
        })?;
    let reservation = match requested {
        Some(bytes) => {
            if bytes > budget.cap_bytes() {
                return Err(BackendError::Unsupported {
                    operation: "thumbnail decoded pixel allocation exceeds memory budget",
                });
            }
            // Never wait while holding buffered input: concurrent decodes could
            // otherwise hold each other's headroom.
            let Some(permit) = budget.try_acquire(bytes) else {
                return decode_buffered_input_from_temp_file(
                    data,
                    hint,
                    bytes,
                    cancel_token,
                    budget,
                )
                .await;
            };
            Some(image_generic::GenericDecodeReservation::new(bytes, permit))
        }
        None => None,
    };
    let token = cancel_token.clone();
    tokio::task::spawn_blocking(move || {
        let image = if let Some(reservation) = reservation {
            image_generic::image_bytes_with_reservation(&data.data, &hint, &token, reservation)
        } else {
            image_generic::image_bytes_with_budget(&data.data, &hint, &token, &budget)
        };
        ensure_not_cancelled(&token)?;
        match image {
            Ok(Some(image)) => Ok(image),
            Ok(None) => Err(BackendError::Unsupported {
                operation: "thumbnail generation from in-memory data",
            }),
            Err(_) => Err(BackendError::Unsupported {
                operation: "thumbnail decode memory budget unavailable",
            }),
        }
    })
    .await
    .map_err(|e| BackendError::Internal(Box::new(io::Error::other(e.to_string()))))?
}

async fn decode_buffered_input_from_temp_file(
    data: BufferedInput,
    hint: ThumbnailHint,
    reservation_bytes: usize,
    cancel_token: &CancellationToken,
    budget: Arc<MemoryBudget>,
) -> Result<ThumbnailResult, BackendError> {
    ensure_not_cancelled(cancel_token)?;
    let extension = image::guess_format(&data.data)
        .ok()
        .and_then(|format| format.extensions_str().first().copied())
        .ok_or(BackendError::Unsupported {
            operation: "thumbnail image format unavailable for temporary input",
        })?;
    let owner = tempfile::Builder::new()
        .prefix("iris-thumb-")
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|error| BackendError::Internal(Box::new(error)))?;
    let path = owner.path().to_path_buf();
    let mut writer = tokio::fs::File::from_std(
        owner
            .as_file()
            .try_clone()
            .map_err(|error| BackendError::Internal(Box::new(error)))?,
    );
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(cancellation_error()),
        result = async {
            writer.write_all(&data.data).await?;
            writer.flush().await
        } => result.map_err(|error| BackendError::Internal(Box::new(error)))?,
    }
    drop(data);
    ensure_not_cancelled(cancel_token)?;
    let reservation =
        acquire_generic_decode_reservation(reservation_bytes, Arc::clone(&budget), cancel_token)
            .await?;
    let token = cancel_token.clone();
    tokio::task::spawn_blocking(move || {
        let _owner = owner;
        let result = image_generic::image_path_with_memory_reservations(
            &path,
            &hint,
            &token,
            MediaInput::Temporary,
            Some(reservation),
            None,
            &budget,
        );
        ensure_not_cancelled(&token)?;
        result.ok_or(BackendError::Unsupported {
            operation: "thumbnail generation from in-memory data",
        })
    })
    .await
    .map_err(|error| BackendError::Internal(Box::new(io::Error::other(error.to_string()))))?
}

fn temp_file_for_object(object: &ObjectRef) -> Result<NamedTempFile, BackendError> {
    let extension = Path::new(&object.display_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .unwrap_or("bin");
    tempfile::Builder::new()
        .prefix("iris-thumb-")
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|error| BackendError::Internal(Box::new(error)))
}

async fn stream_to_temp_file(
    mut reader: impl AsyncRead + Unpin,
    temp_file: NamedTempFile,
    cancel_token: &CancellationToken,
) -> Result<NamedTempFile, BackendError> {
    ensure_not_cancelled(cancel_token)?;
    // Keep the owner while the async writer uses a cloned handle. Every early return or
    // dropped future then removes the file, including while an I/O operation is pending.
    let mut file = tokio::fs::File::from_std(
        temp_file
            .as_file()
            .try_clone()
            .map_err(|error| BackendError::Internal(Box::new(error)))?,
    );

    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(cancellation_error()),
        result = async {
            tokio::io::copy(&mut reader, &mut file).await?;
            file.flush().await
        } => result.map_err(|error| BackendError::Internal(Box::new(error)))?,
    }

    Ok(temp_file)
}

fn require_media_decoder(kind: MediaFormat) -> Result<(), BackendError> {
    match kind {
        MediaFormat::Pdf if !pdf::supports_pdf_thumbnails() => Err(BackendError::Unsupported {
            operation: "pdf thumbnail generation without pdf feature",
        }),
        MediaFormat::Video if !video::supports_video_thumbnails() => {
            Err(BackendError::Unsupported {
                operation: "video thumbnail generation without video feature",
            })
        }
        _ => Ok(()),
    }
}

fn media_thumbnail_result(
    kind: MediaFormat,
    thumbnail: Option<ThumbnailResult>,
    cancel: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    let operation = if kind == MediaFormat::Pdf {
        "pdf thumbnail generation failed"
    } else {
        "video thumbnail generation failed"
    };
    local_thumbnail_result(thumbnail, operation, cancel)
}

async fn media_range_info(
    kind: MediaFormat,
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    source_size: SourceSize,
    cancel_token: &CancellationToken,
) -> Result<Option<(u64, Revision)>, BackendError> {
    let supported =
        (kind == MediaFormat::Pdf && pdf::supports_pdf_thumbnails() && !cfg!(target_os = "macos"))
            || (kind == MediaFormat::Video && video::supports_video_thumbnails());
    if !supported || !backend.capabilities().can_range_read {
        return Ok(None);
    }
    Ok(match source_size {
        SourceSize::Current(size, revision) => size.map(|len| (len, revision)),
        SourceSize::Cached => {
            let metadata = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(cancellation_error()),
                result = backend.stat(object) => result,
            };
            match metadata {
                Ok(metadata) => metadata.size.map(|len| {
                    (
                        len,
                        Revision {
                            mtime: metadata.mtime,
                            etag: metadata.etag,
                        },
                    )
                }),
                Err(error) => {
                    tracing::debug!(%error, "could not refresh size for ranged read");
                    None
                }
            }
        }
        SourceSize::Unavailable => None,
    })
}

pub type MediaResult = (Option<u64>, Option<ThumbnailResult>);

/// The desktop installs its worker before starting the runtime. Standalone
/// library users decode directly. Never retry worker failures in the parent.
pub enum MediaInput<'a> {
    Local,
    Temporary,
    Ranges(&'a RemoteWindowSource, &'a ObjectKey, Revision),
}

pub type MediaDecoder =
    fn(MediaFormat, &Path, Option<u32>, &CancellationToken, MediaInput<'_>) -> MediaResult;
pub(crate) static MEDIA_DECODER: std::sync::OnceLock<MediaDecoder> = std::sync::OnceLock::new();
pub fn install_media_decoder(decoder: MediaDecoder) {
    MEDIA_DECODER
        .set(decoder)
        .expect("media decoder already installed");
}

/// Local video and PDF frames and metadata share the same decoder boundary.
/// A worker failure must not trigger an in-process retry in the desktop.
pub fn decode_local_media(
    kind: MediaFormat,
    path: &Path,
    size: Option<u32>,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
) -> MediaResult {
    if cancel.is_cancelled() || !matches!(kind, MediaFormat::Pdf | MediaFormat::Video) {
        return (None, None);
    }
    if let Some(worker) = MEDIA_DECODER.get() {
        return worker(kind, path, size, cancel, input);
    }
    match (kind, size) {
        (MediaFormat::Pdf, Some(edge)) => (None, pdf::extract_pdf_thumbnail(path, edge)),
        (MediaFormat::Video, Some(edge)) => (None, video::extract_video_thumbnail(path, edge)),
        (MediaFormat::Pdf, None) => (pdf::pdf_page_count(path).map(u64::from), None),
        (MediaFormat::Video, None) => (video::extract_video_duration(path, cancel), None),
        _ => (None, None),
    }
}

async fn remote_media(
    backend: Arc<dyn BackendAdapter>,
    object: &ObjectRef,
    (len, revision): (u64, Revision),
    kind: MediaFormat,
    size: Option<u32>,
    cancel: &CancellationToken,
) -> Result<MediaResult, BackendError> {
    let path = object.display_path.clone();
    let key = object.key.clone();
    RemoteWindowSource::decode(backend, object, len, cancel, move |source, token| {
        if let Some(worker) = MEDIA_DECODER.get() {
            worker(
                kind,
                Path::new(&path),
                size,
                &token,
                MediaInput::Ranges(&source, &key, revision),
            )
        } else {
            decode_media_reader(
                kind,
                Path::new(&path),
                size,
                token,
                RemoteRangeReader::new(source),
            )
        }
    })
    .await
}

pub fn decode_media_reader(
    kind: MediaFormat,
    path: &Path,
    size: Option<u32>,
    token: CancellationToken,
    reader: RemoteRangeReader,
) -> MediaResult {
    match (kind, size) {
        #[cfg(feature = "video")]
        (MediaFormat::Video, Some(edge)) => (
            None,
            video::extract_video_thumbnail_from_reader(reader, path, edge, token),
        ),
        #[cfg(feature = "video")]
        (MediaFormat::Video, None) => (
            video::extract_video_duration_from_reader(reader, path, token),
            None,
        ),
        #[cfg(all(feature = "pdf", not(target_os = "macos")))]
        (MediaFormat::Pdf, Some(edge)) => {
            (None, pdf::render_first_page_from_reader(reader, path, edge))
        }
        #[cfg(all(feature = "pdf", not(target_os = "macos")))]
        (MediaFormat::Pdf, None) => (pdf::page_count_from_reader(reader).map(u64::from), None),
        _ => {
            let _ = (path, reader, token);
            (None, None)
        }
    }
}

async fn generate_from_downloaded_temp_path(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    hint: &ThumbnailHint,
    content_type: Option<&str>,
    cancel_token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    ensure_not_cancelled(cancel_token)?;
    let handle = backend.read(object, None).await?;
    let temp_file =
        stream_to_temp_file(handle.stream, temp_file_for_object(object)?, cancel_token).await?;
    generate_from_temp_file(temp_file, hint, content_type, cancel_token).await
}

#[derive(Debug)]
enum FileMemoryPlan {
    EmbeddedJpeg(ThumbnailResult),
    BufferedInput(usize),
    DecodedPixels(usize),
    Streaming,
}

fn plan_file_memory(
    file_path: &Path,
    hint: &ThumbnailHint,
    content_type: Option<&str>,
    budget_cap: usize,
) -> Result<FileMemoryPlan, image_generic::DecodeBudgetRefusal> {
    match classify_for_local_path(file_path, content_type) {
        Some(MediaFormat::Jpeg) => Ok(
            match jpeg::path_memory_plan(file_path, hint.max_dimension) {
                jpeg::JpegPathMemoryPlan::Embedded(thumbnail) => {
                    FileMemoryPlan::EmbeddedJpeg(thumbnail)
                }
                jpeg::JpegPathMemoryPlan::BufferedInput(bytes) if bytes <= budget_cap => {
                    FileMemoryPlan::BufferedInput(bytes)
                }
                jpeg::JpegPathMemoryPlan::BufferedInput(_)
                | jpeg::JpegPathMemoryPlan::Streaming => FileMemoryPlan::Streaming,
            },
        ),
        Some(MediaFormat::Image | MediaFormat::ModernImage) | None => Ok(
            match image_generic::path_memory_plan(file_path, hint, budget_cap)? {
                image_generic::ImagePathMemoryPlan::BufferedInput(bytes) => {
                    FileMemoryPlan::BufferedInput(bytes)
                }
                image_generic::ImagePathMemoryPlan::DecodedPixels(bytes) => {
                    FileMemoryPlan::DecodedPixels(bytes)
                }
                image_generic::ImagePathMemoryPlan::Streaming => FileMemoryPlan::Streaming,
            },
        ),
        Some(_) => Ok(FileMemoryPlan::Streaming),
    }
}

async fn generate_file_with_budget(
    file_path: std::path::PathBuf,
    owner: Option<NamedTempFile>,
    hint: ThumbnailHint,
    content_type: Option<String>,
    cancel_token: CancellationToken,
    input: MediaInput<'static>,
    budget: Arc<MemoryBudget>,
) -> Result<ThumbnailResult, BackendError> {
    ensure_not_cancelled(&cancel_token)?;
    let probe_path = file_path.clone();
    let probe_hint = hint.clone();
    let probe_content_type = content_type.clone();
    let budget_cap = budget.cap_bytes();
    let plan = tokio::task::spawn_blocking(move || {
        plan_file_memory(
            &probe_path,
            &probe_hint,
            probe_content_type.as_deref(),
            budget_cap,
        )
    })
    .await
    .map_err(|error| BackendError::Internal(Box::new(io::Error::other(error.to_string()))))?
    .map_err(|_| BackendError::Unsupported {
        operation: "thumbnail decoded pixel allocation exceeds memory budget",
    })?;
    ensure_not_cancelled(&cancel_token)?;
    let (reservation, input_permit) = match plan {
        FileMemoryPlan::EmbeddedJpeg(thumbnail) => return Ok(thumbnail),
        FileMemoryPlan::BufferedInput(bytes) => {
            match acquire_budget_permit(
                bytes,
                Arc::clone(&budget),
                &cancel_token,
                "thumbnail media input exceeds memory budget",
                "thumbnail media input memory unavailable",
            )
            .await
            {
                Ok(permit) => (None, Some(permit)),
                Err(_) if bytes > budget.cap_bytes() && !cancel_token.is_cancelled() => {
                    (None, None)
                }
                Err(error) => return Err(error),
            }
        }
        FileMemoryPlan::DecodedPixels(bytes) => (
            Some(
                acquire_generic_decode_reservation(bytes, Arc::clone(&budget), &cancel_token)
                    .await?,
            ),
            None,
        ),
        FileMemoryPlan::Streaming => (None, None),
    };
    ensure_not_cancelled(&cancel_token)?;
    let reservations = FileMemoryReservations {
        decoded_pixels: reservation,
        input: input_permit,
        budget: Arc::clone(&budget),
    };

    tokio::task::spawn_blocking(move || {
        // Keep temporary input alive until the synchronous decoder has finished.
        let _owner = owner;
        ThumbnailPipeline::generate_file_with_reservation(
            &file_path,
            &hint,
            content_type.as_deref(),
            &cancel_token,
            input,
            reservations,
        )
    })
    .await
    .map_err(|error| BackendError::Internal(Box::new(io::Error::other(error.to_string()))))?
}

async fn acquire_budget_permit(
    bytes: usize,
    budget: Arc<MemoryBudget>,
    cancel_token: &CancellationToken,
    oversized_operation: &'static str,
    unavailable_operation: &'static str,
) -> Result<MemoryBudgetPermit, BackendError> {
    if bytes > budget.cap_bytes() {
        return Err(BackendError::Unsupported {
            operation: oversized_operation,
        });
    }
    let permit = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(cancellation_error()),
        permit = budget.acquire(bytes) => permit,
    }
    .ok_or(BackendError::Unsupported {
        operation: unavailable_operation,
    })?;
    Ok(permit)
}

async fn acquire_generic_decode_reservation(
    bytes: usize,
    budget: Arc<MemoryBudget>,
    cancel_token: &CancellationToken,
) -> Result<image_generic::GenericDecodeReservation, BackendError> {
    let permit = acquire_budget_permit(
        bytes,
        budget,
        cancel_token,
        "thumbnail decoded pixel allocation exceeds memory budget",
        "thumbnail decoded pixel memory unavailable",
    )
    .await?;
    Ok(image_generic::GenericDecodeReservation::new(bytes, permit))
}

async fn generate_from_temp_file(
    temp_file: NamedTempFile,
    hint: &ThumbnailHint,
    content_type: Option<&str>,
    cancel_token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    generate_file_with_budget(
        temp_file.path().to_path_buf(),
        Some(temp_file),
        hint.clone(),
        content_type.map(str::to_owned),
        cancel_token.clone(),
        MediaInput::Temporary,
        MemoryBudget::global(),
    )
    .await
}

fn local_thumbnail_result(
    thumbnail: Option<ThumbnailResult>,
    operation: &'static str,
    cancel_token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    if let Some(thumbnail) = thumbnail {
        return Ok(thumbnail);
    }
    ensure_not_cancelled(cancel_token)?;
    Err(BackendError::Internal(Box::new(io::Error::other(
        operation,
    ))))
}

#[cfg(test)]
mod tests;
