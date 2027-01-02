use super::*;
#[cfg(all(feature = "pdf", not(target_os = "macos")))]
use crate::io::binary_reader::RemoteWindowSource;
use crate::pipeline_memory::read_full_with_budget;
#[cfg(any(feature = "raw-core", feature = "raw-full"))]
use crate::test_fixtures::{cr3_with_jpeg, raf_with_jpeg, rw2_with_jpeg, x3f_with_jpeg};
use crate::test_fixtures::{jpeg, object, temp_path, tiff_with_jpeg, MemoryBackend};
use iris_core_domain::types::error::BackendError;
use std::fs::File;
#[cfg(any(feature = "pdf", feature = "video"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

#[test]
fn classify_raw_by_extension_when_mime_missing() {
    let file_type = classify_for_local_path(Path::new("/tmp/sample.x3f"), None);
    assert!(matches!(file_type, Some(MediaFormat::Raw)));
}

#[test]
fn classify_raw_by_extension_case_insensitive() {
    let file_type = classify_for_local_path(Path::new("/tmp/sample.X3F"), None);
    assert!(matches!(file_type, Some(MediaFormat::Raw)));
}

#[test]
fn classify_all_fr032_raw_extensions() {
    let extensions = [
        "arw", "cr2", "cr3", "dng", "nef", "nrw", "orf", "raf", "rw2", "x3f",
    ];
    for ext in extensions {
        let file = format!("/tmp/sample.{}", ext);
        let file_type = classify_for_local_path(Path::new(&file), None);
        assert!(
            matches!(file_type, Some(MediaFormat::Raw)),
            "not raw: {}",
            ext
        );
    }
}

#[test]
fn classify_nrw_as_raw_and_gate_preview_support_with_raw_features() {
    let file_type = classify_for_local_path(Path::new("/tmp/sample.nrw"), None);
    assert!(matches!(file_type, Some(MediaFormat::Raw)));
    assert_eq!(
        raw::supports_raw_extension("nrw"),
        raw::supports_any_raw_thumbnails()
    );
    assert_eq!(
        raw::supports_raw_extension("NRW"),
        raw::supports_any_raw_thumbnails()
    );
    assert!(matches!(
        classify_content_type(Some("image/x-nikon-nrw")),
        Some(MediaFormat::Raw)
    ));
    assert_eq!(
        raw_extension_hint(Path::new("/tmp/extensionless"), Some("image/x-nikon-nrw")),
        Some("nrw")
    );
}

fn expected_raw_support_error() -> &'static str {
    if raw::supports_any_raw_thumbnails() {
        "raw extension unsupported"
    } else {
        "raw thumbnail generation without raw feature"
    }
}

#[tokio::test]
async fn local_unsupported_raw_inputs_report_feature_or_extension_error() {
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };
    for (path, content_type) in [
        ("/tmp/sample.unknown", Some("image/x-adobe-dng")), // MIME selects RAW; suffix is unsupported.
        ("/tmp/extensionless", Some("image/x-raw")),
    ] {
        let result = ThumbnailPipeline::generate_from_path(
            Path::new(path),
            &hint,
            content_type,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            result,
            Err(BackendError::Unsupported { operation })
                if operation == expected_raw_support_error()
        ));
    }
}

#[test]
fn classify_all_modern_image_extensions() {
    let extensions = [
        "avif", "heic", "heif", "hif", "jp2", "j2k", "j2c", "jpc", "jpf", "jpx", "jpm", "jxr",
        "hdp", "wdp", "jxl",
    ];
    for ext in extensions {
        let file = format!("/tmp/sample.{ext}");
        let file_type = classify_for_local_path(Path::new(&file), None);
        assert!(
            matches!(
                file_type,
                Some(MediaFormat::Image | MediaFormat::ModernImage)
            ),
            "not image: {ext}"
        );
    }
}

#[test]
fn classify_motion_jpeg2000_as_video() {
    assert!(matches!(
        classify_for_local_path(Path::new("/tmp/sample.mj2"), None),
        Some(MediaFormat::Video)
    ));
}

#[test]
fn classify_jpeg_xr_vendor_mime_as_image() {
    assert!(matches!(
        classify_content_type(Some("image/vnd.ms-photo")),
        Some(MediaFormat::Image | MediaFormat::ModernImage)
    ));
}

#[test]
fn classify_content_types_by_media_type_token() {
    for (content_type, expected) in [
        ("IMAGE/JPEG; charset=binary", Some(MediaFormat::Jpeg)),
        ("Application/PDF; charset=utf-8", Some(MediaFormat::Pdf)),
        ("VIDEO/MP4; codecs=avc1", Some(MediaFormat::Video)),
        ("IMAGE/X-NIKON-NEF; name=raw", Some(MediaFormat::Raw)),
        ("application/vnd.ms-photo", Some(MediaFormat::Image)),
        ("application/not-jpeg", None),
        ("application/not-pdf", None),
        ("application/not-video", None),
        ("application/x-not-raw", None),
        ("application/octet-stream; name=photo.jpg", None),
    ] {
        assert_eq!(
            classify_content_type(Some(content_type)),
            expected,
            "unexpected classification for {content_type}"
        );
    }
    assert_eq!(
        classify_for_local_path(Path::new("/tmp/photo.png"), Some("application/not-jpeg"),),
        Some(MediaFormat::Image),
        "an unrelated content type must not override the path extension"
    );
}

#[test]
fn classify_drive_media_mime_types_without_extensions() {
    for (content_type, expected) in [
        ("image/jpeg", MediaFormat::Jpeg),
        ("image/x-adobe-dng", MediaFormat::Raw),
        ("video/mp4", MediaFormat::Video),
        ("application/pdf", MediaFormat::Pdf),
    ] {
        assert_eq!(
            classify_for_local_path(Path::new("/tmp/drive-object"), Some(content_type)),
            Some(expected),
            "unexpected classification for {content_type}"
        );
    }
}
mod video;

#[cfg(feature = "pdf")]
#[tokio::test]
async fn remote_pdf_downloads_if_ranges_or_size_are_unavailable() {
    let object = object("sample.pdf");
    for (disable_range_reads, source_size, expected_stats) in [
        (true, SourceSize::Cached, 0),
        (false, SourceSize::Unavailable, 0),
        (false, SourceSize::Current(None, Default::default()), 1),
        (
            false,
            SourceSize::Cached,
            usize::from(cfg!(not(target_os = "macos"))),
        ),
    ] {
        let backend = Arc::new(MemoryBackend {
            bytes: b"not a PDF".to_vec(),
            disable_range_reads,
            stat_size: Some(None),
            ..MemoryBackend::default()
        });
        let source_size = match source_size {
            SourceSize::Current(..) => SourceSize::Current(
                backend.stat(&object).await.unwrap().size,
                Default::default(),
            ),
            other => other,
        };
        let result = ThumbnailPipeline::generate(
            backend.clone(),
            &object,
            source_size,
            Default::default(),
            &ThumbnailHint {
                max_dimension: 32,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_err()); // The mock PDF is deliberately invalid.
        assert_eq!(backend.stat_calls.load(Ordering::Relaxed), expected_stats);
        assert!(matches!(backend.reads.lock().unwrap().as_slice(), [None]));
        assert_eq!(
            backend.bytes_read.load(Ordering::Relaxed),
            backend.bytes.len()
        );
    }
}

#[cfg(feature = "pdf")]
#[tokio::test]
async fn remote_pdf_page_count_never_downloads_when_ranges_or_size_are_unavailable() {
    for (disable_range_reads, source_size, expected_stats) in [
        (true, SourceSize::Cached, 0),
        (false, SourceSize::Unavailable, 0),
        (false, SourceSize::Current(None, Default::default()), 0),
        (
            false,
            SourceSize::Cached,
            usize::from(cfg!(not(target_os = "macos"))),
        ),
    ] {
        let backend = Arc::new(MemoryBackend {
            disable_range_reads,
            stat_size: Some(None),
            ..MemoryBackend::default()
        });
        let page_count = ThumbnailPipeline::extract_pdf_page_count(
            backend.clone(),
            &object("sample.pdf"),
            source_size,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(page_count, None);
        assert_eq!(backend.stat_calls.load(Ordering::Relaxed), expected_stats);
        assert!(backend.reads.lock().unwrap().is_empty());
    }
}

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
#[tokio::test]
async fn remote_pdf_ranges_use_one_stat_and_the_current_length() {
    let runtime = tokio::runtime::Handle::current();
    let object = object("sample.pdf");
    let bytes = b"%PDF-new";
    let len = bytes.len() as u64;

    // Exercise the size resolver and range adapter without requiring native PDFium.
    for use_current in [true, false] {
        let backend = Arc::new(MemoryBackend {
            bytes: bytes.to_vec(),
            ..MemoryBackend::default()
        });
        let source_size = if use_current {
            SourceSize::Current(
                backend.stat(&object).await.unwrap().size,
                Default::default(),
            )
        } else {
            SourceSize::Cached
        };
        let (current_size, _) = media_range_info(
            MediaFormat::Pdf,
            backend.as_ref(),
            &object,
            source_size,
            &CancellationToken::new(),
        )
        .await
        .expect("resolve source size")
        .expect("current size");
        assert_eq!(current_size, len);

        let reader_backend = backend.clone();
        let object = object.clone();
        let runtime = runtime.clone();
        tokio::task::spawn_blocking(move || {
            let source = RemoteWindowSource::new(
                reader_backend,
                object,
                current_size,
                runtime,
                CancellationToken::new(),
            );
            assert_eq!(source.read(len - 1, 1).unwrap(), b"w");
        })
        .await
        .unwrap();
        assert_eq!(backend.stat_calls.load(Ordering::Relaxed), 1);
        assert!(matches!(
            backend.reads.lock().unwrap().as_slice(),
            [Some(ByteRange { offset: 0, length: Some(length) })] if *length == len
        ));
    }
}

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
#[tokio::test]
async fn remote_pdf_with_no_thumbnail_does_not_fall_back_to_full_download() {
    let mut bytes = b"not a PDF".to_vec();
    bytes.resize(2 * 1024 * 1024, b' ');
    let backend = Arc::new(MemoryBackend {
        bytes,
        ..MemoryBackend::default()
    });
    let result = ThumbnailPipeline::generate(
        backend.clone(),
        &object("sample.pdf"),
        // Catalog sizes are only hints; generation refreshes the source length before seeking.
        SourceSize::Cached,
        Default::default(),
        &ThumbnailHint {
            max_dimension: 32,
            preferred_formats: vec![ImageFormat::Jpeg],
        },
        None,
        &CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(result, Err(BackendError::Internal(error)) if error.to_string() == "pdf thumbnail generation failed")
    );
    assert_eq!(backend.stat_calls.load(Ordering::Relaxed), 1);
    let reads = backend.reads.lock().unwrap();
    assert!(reads
        .iter()
        .all(|range| range.as_ref().is_some_and(|range| {
            range
                .length
                .is_some_and(|length| (1..=256 * 1024).contains(&length))
        })));
    assert!(backend.bytes_read.load(Ordering::Relaxed) < backend.bytes.len());
}

#[tokio::test]
async fn read_partial_rejects_inconsistent_or_oversized_ranges() {
    let token = CancellationToken::new();
    let object = object("image.png");

    let truncated = MemoryBackend {
        bytes: vec![1, 2, 3],
        content_length: Some(Some(4)),
        ..MemoryBackend::default()
    };
    assert!(read_partial(&truncated, &object, 0, 8, &token)
        .await
        .is_err());

    let mismatched = MemoryBackend {
        bytes: vec![1; 8],
        mismatch_range_response: true,
        ..MemoryBackend::default()
    };
    assert!(read_partial(&mismatched, &object, 0, 8, &token)
        .await
        .is_err());

    let bytes_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ignores_range = MemoryBackend {
        bytes: vec![1; 1024],
        bytes_read: bytes_read.clone(),
        content_length: Some(None),
        ignore_range_reads: true,
        ..MemoryBackend::default()
    };
    assert!(read_partial(&ignores_range, &object, 0, 8, &token)
        .await
        .is_err());
    assert_eq!(bytes_read.load(std::sync::atomic::Ordering::Relaxed), 9);
}

#[tokio::test]
async fn generate_does_not_redownload_a_complete_short_remote_probe() {
    let image = image::DynamicImage::new_rgba8(1, 1);
    let mut png_bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");
    let expected_len = png_bytes.len();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: png_bytes,
        reads: reads.clone(),
        content_type: None,
        ..MemoryBackend::default()
    };
    let object = object("image.png");
    let hint = ThumbnailHint {
        max_dimension: 32,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Png],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object,
        SourceSize::Unavailable,
        Default::default(),
        &hint,
        Some("image/png"),
        &CancellationToken::new(),
    )
    .await
    .expect("generate thumbnail from temp file");
    assert_eq!(result.width, 1);
    assert_eq!(result.height, 1);
    assert_eq!(result.data.len(), expected_len);
    let reads = reads.lock().expect("lock reads");
    assert_eq!(reads.len(), 1);
    assert_eq!(
        reads[0].as_ref().and_then(|range| range.length),
        Some(128 * 1024)
    );
}

#[tokio::test]
async fn short_jpeg_probe_with_unknown_response_length_is_complete() {
    let bytes = jpeg(1, 1);
    assert!(bytes.len() < JPEG_HEADER_PROBE_BYTES as usize);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: bytes.clone(),
        reads: reads.clone(),
        content_length: Some(None),
        ..MemoryBackend::default()
    };
    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object("image.jpg"),
        SourceSize::Unavailable,
        Default::default(),
        &ThumbnailHint {
            max_dimension: 32,
            preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
        },
        Some("image/jpeg"),
        &CancellationToken::new(),
    )
    .await
    .expect("a short JPEG is complete at EOF despite unknown STAT size");

    assert_eq!((result.width, result.height), (1, 1));
    assert_eq!(result.data, bytes);
    assert_eq!(result.source, ThumbnailSource::OriginalEncoded);
    let reads = reads.lock().expect("lock reads");
    assert!(matches!(
        reads.as_slice(),
        [Some(ByteRange { offset: 0, length: Some(length) })]
            if *length == JPEG_HEADER_PROBE_BYTES
    ));
}

#[tokio::test]
async fn generate_requests_only_the_tail_after_a_large_remote_probe() {
    let image = image::DynamicImage::new_rgb8(512, 512);
    let mut image_bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut image_bytes),
            image::ImageFormat::Bmp,
        )
        .expect("encode bmp");
    assert!(image_bytes.len() > 128 * 1024);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: image_bytes,
        reads: reads.clone(),
        content_type: None,
        ..MemoryBackend::default()
    };
    let object = object("image.bmp");
    let hint = ThumbnailHint {
        max_dimension: 32,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Png],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object,
        SourceSize::Unavailable,
        Default::default(),
        &hint,
        Some("image/bmp"),
        &CancellationToken::new(),
    )
    .await
    .expect("generate thumbnail from range reads");
    assert_eq!((result.width, result.height), (32, 32));

    let reads = reads.lock().expect("lock reads");
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0].as_ref().map(|range| range.offset), Some(0));
    assert_eq!(
        reads[0].as_ref().and_then(|range| range.length),
        Some(128 * 1024)
    );
    assert_eq!(
        reads[1].as_ref().map(|range| range.offset),
        Some(128 * 1024)
    );
    assert_eq!(reads[1].as_ref().and_then(|range| range.length), None);
}

#[tokio::test]
async fn generate_raw_thumbnail_via_structured_range_reads() {
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    for (extension, content_type) in [("dng", Some("image/x-adobe-dng")), ("nrw", None)] {
        let raw_bytes = tiff_with_jpeg(64, &jpeg(96, 64));
        let reads = Arc::new(Mutex::new(Vec::new()));
        let backend = MemoryBackend {
            bytes: raw_bytes,
            reads: reads.clone(),
            content_type: content_type.map(str::to_string),
            ..MemoryBackend::default()
        };
        let object = object(&format!("sample.{extension}"));

        let result = ThumbnailPipeline::generate(
            Arc::new(backend),
            &object,
            SourceSize::Unavailable,
            Default::default(),
            &hint,
            content_type,
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("generate structured .{extension} RAW thumbnail: {error}"));

        assert_eq!((result.width, result.height), (96, 64), ".{extension}");
        let reads = reads.lock().expect("lock reads");
        assert!(!reads.is_empty(), "expected partial reads for .{extension}");
        assert!(reads.iter().all(|range| range
            .as_ref()
            .is_some_and(|range| range.length.is_some_and(|length| length <= 256 * 1024))));
        assert!(
            reads.len() <= 2,
            "too many .{extension} RAW range reads: {}",
            reads.len()
        );
    }
}

#[cfg(any(feature = "raw-core", feature = "raw-full"))]
#[tokio::test]
async fn extensionless_raw_mime_previews_obey_feature_gates() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let preview = jpeg(96, 64);
    let tiff = tiff_with_jpeg(64, &preview);
    let cases = [
        ("image/x-canon-cr2", "cr2", tiff.clone()),
        ("image/x-nikon-nef", "nef", tiff.clone()),
        ("image/x-nikon-nrw", "nrw", tiff.clone()),
        ("IMAGE/X-SONY-ARW; charset=binary", "arw", tiff),
        ("image/x-olympus-orf", "orf", tiff_with_jpeg(64, &preview)),
        ("image/x-panasonic-rw2", "rw2", rw2_with_jpeg(&preview)),
        ("image/x-canon-cr3", "cr3", cr3_with_jpeg(&preview, false)),
        ("image/x-fuji-raf", "raf", raf_with_jpeg(&preview)),
        ("image/x-sigma-x3f", "x3f", x3f_with_jpeg(&preview)),
    ];
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    for (mime, extension, bytes) in cases {
        let path = directory.path().join(format!("extensionless-{extension}"));
        std::fs::write(&path, &bytes).expect("write synthetic RAW");
        let expected_supported =
            cfg!(feature = "raw-full") || matches!(extension, "arw" | "cr3" | "nef" | "nrw");
        assert_eq!(
            raw::supports_raw_extension(extension),
            expected_supported,
            "feature gate for {extension}"
        );
        let local_result = ThumbnailPipeline::generate_from_path(
            &path,
            &hint,
            Some(mime),
            &CancellationToken::new(),
        )
        .await;
        let reads = Arc::new(Mutex::new(Vec::new()));
        let backend = MemoryBackend {
            bytes,
            reads: reads.clone(),
            content_type: Some(mime.to_string()),
            ..MemoryBackend::default()
        };
        let remote_result = ThumbnailPipeline::generate(
            Arc::new(backend),
            &object(&format!("extensionless-{extension}")),
            SourceSize::Unavailable,
            Default::default(),
            &hint,
            Some(mime),
            &CancellationToken::new(),
        )
        .await;

        if expected_supported {
            let local_preview = local_result.expect("local extensionless RAW preview");
            assert_eq!((local_preview.width, local_preview.height), (96, 64));
            let remote_preview = remote_result.expect("remote extensionless RAW preview");
            assert_eq!((remote_preview.width, remote_preview.height), (96, 64));
            let reads = reads.lock().expect("lock reads");
            assert!(!reads.is_empty(), "expected range reads for {mime}");
            assert!(
                reads.iter().all(Option::is_some),
                "full read fallback used for {mime}"
            );
        } else {
            assert!(matches!(
                local_result,
                Err(BackendError::Unsupported {
                    operation: "raw extension unsupported"
                })
            ));
            assert!(matches!(
                remote_result,
                Err(BackendError::Unsupported {
                    operation: "raw extension unsupported"
                })
            ));
            assert!(reads.lock().expect("lock reads").is_empty());
        }
    }
}

#[cfg(any(feature = "raw-core", feature = "raw-full"))]
#[tokio::test]
async fn generate_extensionless_dng_preview_from_mime() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("extensionless-dng");
    std::fs::write(&path, tiff_with_jpeg(64, &jpeg(96, 64))).expect("write synthetic DNG");
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    let result = ThumbnailPipeline::generate_from_path(
        &path,
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await
    .expect("generate DNG preview from MIME subtype");
    assert_eq!((result.width, result.height), (96, 64));
}

#[cfg(any(feature = "raw-core", feature = "raw-full"))]
#[tokio::test]
async fn generate_extensionless_remote_dng_preview_from_mime_ranges() {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: tiff_with_jpeg(64, &jpeg(96, 64)),
        reads: reads.clone(),
        content_type: Some("image/x-adobe-dng".to_string()),
        ..MemoryBackend::default()
    };
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object("extensionless-dng"),
        SourceSize::Unavailable,
        Default::default(),
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await
    .expect("generate remote DNG preview from MIME subtype");
    assert_eq!((result.width, result.height), (96, 64));
    let reads = reads.lock().expect("lock reads");
    assert!(!reads.is_empty(), "expected range reads");
    assert!(reads.iter().all(Option::is_some), "full read fallback used");
}

#[tokio::test]
async fn generate_unsupported_remote_raw_extension_fails_before_io() {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: jpeg(96, 64),
        reads: reads.clone(),
        ..MemoryBackend::default()
    };
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object("unsupported.srw"),
        SourceSize::Unavailable,
        Default::default(),
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        result,
        Err(BackendError::Unsupported { operation })
            if operation == expected_raw_support_error()
    ));
    assert!(reads.lock().expect("lock reads").is_empty());
}

#[tokio::test]
async fn generate_raw_without_embedded_preview_returns_unsupported() {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: jpeg(96, 64),
        reads: reads.clone(),
        content_type: Some("image/x-adobe-dng".to_string()),
        ..MemoryBackend::default()
    };
    let object = object("missing-preview.dng");
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object,
        SourceSize::Unavailable,
        Default::default(),
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "raw embedded preview missing",
        })
    ));
    let reads = reads.lock().expect("lock reads");
    assert!(reads.iter().all(Option::is_some), "full read fallback used");
}

#[tokio::test]
async fn generate_local_raw_thumbnail_does_not_modify_source_mtime() {
    let path = temp_path("dng");
    std::fs::write(&path, tiff_with_jpeg(64, &jpeg(96, 64))).expect("write raw");

    let expected_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::options()
        .write(true)
        .open(&path)
        .expect("open raw")
        .set_times(std::fs::FileTimes::new().set_modified(expected_mtime))
        .expect("set raw mtime");

    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };
    let result = ThumbnailPipeline::generate_from_path(
        &path,
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await;

    assert!(result.is_ok(), "thumbnail should be generated");
    let metadata = std::fs::metadata(&path).expect("stat raw");
    assert_eq!(metadata.modified().ok(), Some(expected_mtime));
    let _ = std::fs::remove_file(path);
}

/// Supplies a partial download, then either fails or stalls until its future is dropped.
struct PartialDownload {
    prefix: std::io::Cursor<Vec<u8>>,
    stalled: Option<Arc<tokio::sync::Notify>>,
}

impl AsyncRead for PartialDownload {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            return std::pin::Pin::new(&mut self.prefix).poll_read(cx, buffer);
        }
        if let Some(stalled) = &self.stalled {
            stalled.notify_one();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(Err(io::Error::other("download interrupted")))
        }
    }
}

#[test]
fn downloaded_temp_file_preserves_extension_and_default_directory() {
    for (name, extension) in [
        ("photo.JPEG", "JPEG"),
        ("video.mp4", "mp4"),
        ("no-ext", "bin"),
    ] {
        let file = temp_file_for_object(&object(name)).expect("create owned temp file");
        assert_eq!(file.path().extension().unwrap(), extension);
        assert_eq!(file.path().parent().unwrap(), std::env::temp_dir());
    }
}

#[tokio::test]
async fn partial_download_failure_removes_temp_file() {
    let file = temp_file_for_object(&object("photo.jpg")).expect("create temp file");
    let path = file.path().to_owned();
    let reader = PartialDownload {
        prefix: std::io::Cursor::new(vec![42; 64 * 1024]),
        stalled: None,
    };
    let error = stream_to_temp_file(reader, file, &CancellationToken::new())
        .await
        .expect_err("partial read must fail");
    assert!(error.to_string().contains("download interrupted"));
    assert!(!path.exists(), "partial download leaked {path:?}");
}

#[tokio::test]
async fn cancelled_or_dropped_download_removes_temp_file() {
    for cancel in [true, false] {
        let file = temp_file_for_object(&object("photo.jpg")).expect("create temp file");
        let path = file.path().to_owned();
        let stalled = Arc::new(tokio::sync::Notify::new());
        let reader = PartialDownload {
            prefix: std::io::Cursor::new(vec![42; 64 * 1024]),
            stalled: Some(stalled.clone()),
        };
        let token = CancellationToken::new();
        let mut download = Box::pin(stream_to_temp_file(reader, file, &token));
        tokio::select! {
            _ = stalled.notified() => {},
            result = &mut download => panic!("download should stall: {result:?}"),
        }
        assert!(path.exists(), "file must exist during the partial download");
        if cancel {
            token.cancel();
            let error = download.await.expect_err("download must be cancelled");
            assert!(error.to_string().contains("thumbnail generation canceled"));
        } else {
            drop(download);
        }
        assert!(!path.exists(), "interrupted download leaked {path:?}");
    }
}

#[tokio::test]
async fn downloaded_temp_file_is_removed_after_decode_success_or_failure() {
    let token = CancellationToken::new();
    let hint = ThumbnailHint {
        max_dimension: 32,
        preferred_formats: vec![ImageFormat::Jpeg],
    };
    for valid in [true, false] {
        let file = temp_file_for_object(&object("photo.jpg")).expect("create temp file");
        let path = file.path().to_owned();
        let data = if valid { jpeg(64, 48) } else { vec![0; 32] };
        let file = stream_to_temp_file(std::io::Cursor::new(data), file, &token)
            .await
            .expect("download to temp file");
        assert!(path.exists(), "file must exist until decoding finishes");
        let result = generate_from_temp_file(file, &hint, Some("image/jpeg"), &token).await;
        if valid {
            let result = result.expect("decode downloaded JPEG");
            assert_eq!((result.width, result.height), (32, 24));
        } else {
            assert!(result.is_err(), "invalid JPEG must fail to decode");
        }
        assert!(!path.exists(), "decoder leaked {path:?}");
    }
}

async fn direct_tile(
    backend: Arc<MemoryBackend>,
    size: SourceSize,
    limits: DirectThumbnailLimits,
    token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    ThumbnailPipeline::generate(
        backend,
        &object("photo.jpg"),
        size,
        limits,
        &ThumbnailHint {
            max_dimension: 128,
            preferred_formats: vec![ImageFormat::Jpeg],
        },
        None,
        token,
    )
    .await
}

#[tokio::test]
async fn direct_tile_measures_and_resizes_without_reading_original() {
    let backend = Arc::new(MemoryBackend {
        tile: Some(jpeg(176, 88)),
        ..Default::default()
    });
    let tile = direct_tile(
        backend.clone(),
        SourceSize::Cached,
        Default::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(backend.reads.lock().unwrap().is_empty());
    assert_eq!(tile.source, ThumbnailSource::DirectApi);
    assert_eq!((tile.width, tile.height), (128, 64));
    assert_eq!(jpeg::jpeg_dimensions(&tile.data), Some((128, 64)));
}

#[tokio::test]
async fn direct_tile_skips_tiny_original_and_rejects_bad_renditions() {
    for (size, tile) in [
        (
            SourceSize::Current(Some(1024), Default::default()),
            jpeg(176, 88),
        ),
        (SourceSize::Unavailable, vec![0xff, 0xd8, 0xff]),
    ] {
        let backend = Arc::new(MemoryBackend {
            bytes: jpeg(32, 16),
            tile: Some(tile),
            ..Default::default()
        });
        let result = direct_tile(backend, size, Default::default(), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.source, ThumbnailSource::OriginalEncoded);
    }
}

#[tokio::test]
async fn direct_tile_applies_limits_before_resizing() {
    let backend = Arc::new(MemoryBackend {
        bytes: jpeg(32, 16),
        tile: Some(jpeg(513, 64)),
        ..Default::default()
    });
    let larger = DirectThumbnailLimits {
        max_edge_px: 513,
        ..Default::default()
    };
    for (limits, expected) in [
        (
            DirectThumbnailLimits::default(),
            ThumbnailSource::OriginalEncoded,
        ),
        (larger, ThumbnailSource::DirectApi),
        (
            DirectThumbnailLimits {
                max_alloc_bytes: 1024,
                ..larger
            },
            ThumbnailSource::OriginalEncoded,
        ),
    ] {
        let result = direct_tile(
            backend.clone(),
            SourceSize::Cached,
            limits,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.source, expected);
    }
}

#[tokio::test]
async fn direct_tile_cancellation_drops_pending_request_without_fallback() {
    let token = CancellationToken::new();
    let backend = Arc::new(MemoryBackend {
        cancel_tile: Some(token.clone()),
        ..Default::default()
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        direct_tile(
            backend.clone(),
            SourceSize::Cached,
            Default::default(),
            &token,
        ),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(backend.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn direct_tile_skips_request_when_either_limit_is_zero() {
    for limits in [
        DirectThumbnailLimits {
            max_edge_px: 0,
            ..Default::default()
        },
        DirectThumbnailLimits {
            max_alloc_bytes: 0,
            ..Default::default()
        },
    ] {
        let token = CancellationToken::new();
        let backend = Arc::new(MemoryBackend {
            bytes: jpeg(32, 16),
            cancel_tile: Some(token.clone()),
            ..Default::default()
        });
        let result = direct_tile(backend, SourceSize::Cached, limits, &token).await;
        assert!(!token.is_cancelled());
        assert_eq!(result.unwrap().source, ThumbnailSource::OriginalEncoded);
    }
}

fn generic_png_for_budget_tests() -> (Vec<u8>, ThumbnailHint, usize) {
    let mut bytes = Vec::new();
    image::DynamicImage::new_rgba8(24, 16)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode PNG");
    let hint = ThumbnailHint {
        max_dimension: 8,
        preferred_formats: vec![ImageFormat::Jpeg],
    };
    let required = image_generic::generic_decode_reservation_bytes_from_data(&bytes, &hint)
        .expect("preflight decoder")
        .expect("generic PNG decoder");
    (bytes, hint, required)
}

#[tokio::test]
async fn generic_remote_decode_waits_for_budget_capacity_and_then_succeeds() {
    let (bytes, hint, required) = generic_png_for_budget_tests();
    let unrelated_bytes = bytes.len() + 1;
    assert!(
        required >= unrelated_bytes,
        "test needs output headroom larger than input"
    );
    let budget = Arc::new(MemoryBudget::new(bytes.len() + required));
    let unrelated = budget
        .try_acquire(unrelated_bytes)
        .expect("temporary contention");
    let backend = MemoryBackend {
        content_length: Some(Some(bytes.len() as u64)),
        bytes,
        ..Default::default()
    };
    let input = read_full_with_budget(&backend, &object("input.png"), "test", &budget)
        .await
        .expect("buffered input");
    let token = CancellationToken::new();
    let task_token = token.clone();
    let task_budget = Arc::clone(&budget);
    let task = tokio::spawn(async move {
        decode_in_memory_with_budget(input, hint, &task_token, task_budget).await
    });

    let requested = tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
        .await
        .expect("decode should request capacity");
    assert_eq!(requested, required);
    drop(unrelated);

    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("decode should resume after capacity is released")
        .expect("decode task")
        .expect("decoded thumbnail");
    assert_eq!(result.format, ImageFormat::Jpeg);
    assert_eq!(budget.allocated_bytes(), 0);
}

#[tokio::test]
async fn generic_decode_wait_is_canceled_without_leaking_input_reservation() {
    let (bytes, hint, required) = generic_png_for_budget_tests();
    let unrelated_bytes = bytes.len() + 1;
    assert!(
        required >= unrelated_bytes,
        "test needs output headroom larger than input"
    );
    let budget = Arc::new(MemoryBudget::new(bytes.len() + required));
    let unrelated = budget
        .try_acquire(unrelated_bytes)
        .expect("temporary contention");
    let backend = MemoryBackend {
        content_length: Some(Some(bytes.len() as u64)),
        bytes,
        ..Default::default()
    };
    let input = read_full_with_budget(&backend, &object("input.png"), "test", &budget)
        .await
        .expect("buffered input");
    let token = CancellationToken::new();
    let task_token = token.clone();
    let task_budget = Arc::clone(&budget);
    let task = tokio::spawn(async move {
        decode_in_memory_with_budget(input, hint, &task_token, task_budget).await
    });

    let _requested =
        tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
            .await
            .expect("decode should request capacity");
    token.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("canceled decode should stop waiting")
        .expect("decode task")
        .is_err());
    assert_eq!(budget.allocated_bytes(), unrelated_bytes);
    drop(unrelated);
    assert_eq!(budget.allocated_bytes(), 0);
}

#[tokio::test]
async fn generic_remote_decodes_stage_inputs_before_waiting_on_pixel_capacity() {
    let (bytes, hint, required) = generic_png_for_budget_tests();
    let input_len = bytes.len();
    // Both inputs and either input plus pixels fit, but both inputs plus pixels do not.
    let cap = (2 * input_len).max(input_len + required);
    let budget = Arc::new(MemoryBudget::new(cap));
    let make_input = |bytes: Vec<u8>| MemoryBackend {
        content_length: Some(Some(bytes.len() as u64)),
        bytes,
        ..Default::default()
    };
    let first_backend = make_input(bytes.clone());
    let second_backend = make_input(bytes);
    let first_input = read_full_with_budget(&first_backend, &object("first.png"), "test", &budget)
        .await
        .expect("first buffered input");
    let second_input =
        read_full_with_budget(&second_backend, &object("second.png"), "test", &budget)
            .await
            .expect("second buffered input");
    assert!(budget.allocated_bytes() >= 2 * input_len);

    let first_token = CancellationToken::new();
    let second_token = CancellationToken::new();
    let first_budget = Arc::clone(&budget);
    let second_budget = Arc::clone(&budget);
    let first_task_token = first_token.clone();
    let second_task_token = second_token.clone();
    let first_hint = hint.clone();
    let mut first_task = tokio::spawn(async move {
        decode_in_memory_with_budget(first_input, first_hint, &first_task_token, first_budget).await
    });
    let mut second_task = tokio::spawn(async move {
        decode_in_memory_with_budget(second_input, hint, &second_task_token, second_budget).await
    });
    let both = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(&mut first_task, &mut second_task)
    })
    .await;
    let (first, second) = match both {
        Ok(results) => results,
        Err(_) => {
            first_token.cancel();
            second_token.cancel();
            let _ = first_task.await;
            let _ = second_task.await;
            panic!("concurrent remote image decodes did not make progress");
        }
    };
    assert_eq!(
        first
            .expect("first decode task")
            .expect("first thumbnail")
            .format,
        ImageFormat::Jpeg
    );
    assert_eq!(
        second
            .expect("second decode task")
            .expect("second thumbnail")
            .format,
        ImageFormat::Jpeg
    );
    assert_eq!(budget.allocated_bytes(), 0);
}

#[tokio::test]
async fn generic_local_decode_waits_for_budget_capacity_and_then_succeeds() {
    let (bytes, hint, required) = generic_png_for_budget_tests();
    let file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temporary PNG");
    std::fs::write(file.path(), bytes).expect("write PNG");
    let budget = Arc::new(MemoryBudget::new(required + 7));
    let unrelated = budget.try_acquire(8).expect("temporary contention");
    let task_budget = Arc::clone(&budget);
    let token = CancellationToken::new();
    let task_token = token.clone();
    let path = file.path().to_path_buf();
    let task = tokio::spawn(async move {
        generate_file_with_budget(
            path,
            None,
            hint,
            None,
            task_token,
            MediaInput::Local,
            task_budget,
        )
        .await
    });

    let requested = tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
        .await
        .expect("decode should request capacity");
    assert_eq!(requested, required);
    drop(unrelated);

    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("decode should resume after capacity is released")
        .expect("decode task")
        .expect("decoded thumbnail");
    assert_eq!(result.format, ImageFormat::Jpeg);
    assert_eq!(budget.allocated_bytes(), 0);
}

fn passthrough_png_for_budget_tests() -> (Vec<u8>, ThumbnailHint) {
    let mut bytes = Vec::new();
    image::DynamicImage::new_rgba8(24, 16)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode PNG");
    let hint = ThumbnailHint {
        max_dimension: 32,
        preferred_formats: vec![ImageFormat::Png],
    };
    (bytes, hint)
}

#[tokio::test]
async fn local_passthrough_input_waits_for_shared_capacity_and_then_succeeds() {
    let (bytes, hint) = passthrough_png_for_budget_tests();
    let input_size = bytes.len();
    let file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temporary PNG");
    std::fs::write(file.path(), &bytes).expect("write PNG");
    let budget = Arc::new(MemoryBudget::new(input_size + 8));
    let unrelated = budget.try_acquire(9).expect("temporary contention");
    let task_budget = Arc::clone(&budget);
    let token = CancellationToken::new();
    let task_token = token.clone();
    let path = file.path().to_path_buf();
    let task = tokio::spawn(async move {
        generate_file_with_budget(
            path,
            None,
            hint,
            None,
            task_token,
            MediaInput::Local,
            task_budget,
        )
        .await
    });

    let requested = tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
        .await
        .expect("whole-file input should request capacity");
    assert_eq!(requested, input_size);
    drop(unrelated);

    let thumbnail = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("input wait should resume after release")
        .expect("thumbnail task")
        .expect("passthrough thumbnail");
    assert_eq!(thumbnail.data, bytes);
    assert_eq!(thumbnail.source, ThumbnailSource::OriginalEncoded);
    assert_eq!(budget.allocated_bytes(), 0);
}

#[tokio::test]
async fn local_passthrough_input_wait_is_canceled_without_a_permit_leak() {
    let (bytes, hint) = passthrough_png_for_budget_tests();
    let input_size = bytes.len();
    let file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .expect("temporary PNG");
    std::fs::write(file.path(), bytes).expect("write PNG");
    let budget = Arc::new(MemoryBudget::new(input_size + 8));
    let unrelated = budget.try_acquire(9).expect("temporary contention");
    let task_budget = Arc::clone(&budget);
    let token = CancellationToken::new();
    let task_token = token.clone();
    let path = file.path().to_path_buf();
    let task = tokio::spawn(async move {
        generate_file_with_budget(
            path,
            None,
            hint,
            None,
            task_token,
            MediaInput::Local,
            task_budget,
        )
        .await
    });

    let requested = tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
        .await
        .expect("whole-file input should request capacity");
    assert_eq!(requested, input_size);
    token.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("canceled input wait should stop")
        .expect("thumbnail task")
        .is_err());
    assert_eq!(budget.allocated_bytes(), 9);
    drop(unrelated);
    assert_eq!(budget.allocated_bytes(), 0);
}

#[tokio::test]
async fn modern_local_input_waits_for_shared_capacity_and_then_decodes() {
    let bytes = include_bytes!("../../tests/fixtures/flat_red_64.heic");
    let file = tempfile::Builder::new()
        .suffix(".bin")
        .tempfile()
        .expect("temporary modern image");
    std::fs::write(file.path(), bytes).expect("write modern image");
    let input_size = bytes.len();
    let budget = Arc::new(MemoryBudget::new(input_size + 8));
    let unrelated = budget.try_acquire(9).expect("temporary contention");
    let task_budget = Arc::clone(&budget);
    let token = CancellationToken::new();
    let task_token = token.clone();
    let path = file.path().to_path_buf();
    let hint = ThumbnailHint {
        max_dimension: 64,
        preferred_formats: vec![ImageFormat::Jpeg],
    };
    let task = tokio::spawn(async move {
        generate_file_with_budget(
            path,
            None,
            hint,
            None,
            task_token,
            MediaInput::Local,
            task_budget,
        )
        .await
    });

    let requested = tokio::time::timeout(Duration::from_secs(1), budget.wait_for_reclaim_request())
        .await
        .expect("modern whole-file input should request capacity");
    assert_eq!(requested, input_size);
    drop(unrelated);

    let thumbnail = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("modern input wait should resume")
        .expect("thumbnail task")
        .expect("modern image thumbnail");
    assert_eq!(thumbnail.format, ImageFormat::Jpeg);
    assert_eq!((thumbnail.width, thumbnail.height), (64, 64));
    assert_eq!(budget.allocated_bytes(), 0);
}
