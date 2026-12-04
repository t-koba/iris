use super::*;
use crate::io::binary_reader::{RemoteRangeReader, RemoteWindowSource};
#[cfg(any(feature = "raw-core", feature = "raw-full"))]
use crate::test_fixtures::{cr3_with_jpeg, raf_with_jpeg, rw2_with_jpeg, x3f_with_jpeg};
use crate::test_fixtures::{jpeg, object, temp_path, tiff_with_jpeg, MemoryBackend};
use iris_core_domain::types::error::BackendError;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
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
        "arw", "cr2", "cr3", "dng", "nef", "orf", "raf", "rw2", "x3f",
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
fn classify_nrw_as_raw_but_reject_unsupported_embedded_preview() {
    let file_type = classify_for_local_path(Path::new("/tmp/sample.nrw"), None);
    assert!(matches!(file_type, Some(MediaFormat::Raw)));
    assert!(!raw::supports_raw_extension("nrw"));
}

fn expected_raw_support_error() -> &'static str {
    if raw::supports_any_raw_thumbnails() {
        "raw extension unsupported"
    } else {
        "raw thumbnail generation without raw feature"
    }
}

#[test]
fn local_unsupported_raw_inputs_report_feature_or_extension_error() {
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };
    for (path, content_type) in [
        ("/tmp/sample.nrw", Some("image/x-adobe-dng")),
        ("/tmp/extensionless", Some("image/x-raw")),
    ] {
        let result = ThumbnailPipeline::generate_from_path(
            Path::new(path),
            &hint,
            content_type,
            &CancellationToken::new(),
        );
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

#[cfg(feature = "pdf")]
#[tokio::test]
async fn remote_pdf_downloads_if_ranges_or_size_are_unavailable() {
    let bytes = b"not a PDF";
    for (disable_range_reads, source_size) in [(true, Some(bytes.len() as u64)), (false, None)] {
        let backend = Arc::new(MemoryBackend {
            bytes: bytes.to_vec(),
            disable_range_reads,
            ..MemoryBackend::default()
        });
        let result = ThumbnailPipeline::generate(
            backend.clone(),
            &object("sample.pdf"),
            source_size,
            &ThumbnailHint {
                max_dimension: 32,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_err()); // The mock PDF is deliberately invalid.
        assert!(matches!(backend.reads.lock().unwrap().as_slice(), [None]));
        assert_eq!(
            backend
                .bytes_read
                .load(std::sync::atomic::Ordering::Relaxed),
            backend.bytes.len()
        );
    }
}

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
#[tokio::test]
async fn remote_pdf_range_reader_uses_current_size_after_replacement() {
    let runtime = tokio::runtime::Handle::current();
    let object = object("sample.pdf");

    // The catalog size is too small after growth, and too large after shrinkage.
    for (cached_size, current_bytes, offset) in
        [(4, b"%PDF-new".to_vec(), 4), (8, b"%PDF".to_vec(), 3)]
    {
        let backend = Arc::new(MemoryBackend {
            bytes: current_bytes.clone(),
            ..MemoryBackend::default()
        });
        let current_size = current_pdf_range_size(backend.as_ref(), &object, Some(cached_size))
            .await
            .expect("refresh source size")
            .expect("current size");
        assert_eq!(current_size, current_bytes.len() as u64);

        let backend = Arc::clone(&backend);
        let object = object.clone();
        let runtime = runtime.clone();
        let expected = current_bytes[offset as usize];
        tokio::task::spawn_blocking(move || {
            let source =
                RemoteWindowSource::new(backend.as_ref(), &object, current_size, runtime, None);
            let mut reader = RemoteRangeReader::new(&source);
            reader.seek(SeekFrom::Start(offset)).unwrap();
            let mut byte = [0];
            reader.read_exact(&mut byte).unwrap();
            assert_eq!(byte[0], expected);
            assert!(source.take_error().is_none());
        })
        .await
        .unwrap();
    }
}

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
#[tokio::test]
async fn remote_pdf_with_no_thumbnail_does_not_fall_back_to_full_download() {
    let backend = Arc::new(MemoryBackend {
        bytes: b"not a PDF".to_vec(),
        ..MemoryBackend::default()
    });
    let result = ThumbnailPipeline::generate(
        backend.clone(),
        &object("sample.pdf"),
        Some(backend.bytes.len() as u64),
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
    assert!(backend.reads.lock().unwrap().iter().all(Option::is_some));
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
        None,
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
        None,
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
    let raw_bytes = tiff_with_jpeg(64, &jpeg(96, 64));
    let reads = Arc::new(Mutex::new(Vec::new()));
    let backend = MemoryBackend {
        bytes: raw_bytes,
        reads: reads.clone(),
        content_type: Some("image/x-adobe-dng".to_string()),
        ..MemoryBackend::default()
    };
    let object = object("sample.dng");
    let hint = ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![iris_core_domain::types::thumbnail::ImageFormat::Jpeg],
    };

    let result = ThumbnailPipeline::generate(
        Arc::new(backend),
        &object,
        None,
        &hint,
        Some("image/x-adobe-dng"),
        &CancellationToken::new(),
    )
    .await
    .expect("generate structured RAW thumbnail");

    assert_eq!((result.width, result.height), (96, 64));
    let reads = reads.lock().expect("lock reads");
    assert!(!reads.is_empty(), "expected partial reads");
    assert!(reads.iter().all(Option::is_some), "full read fallback used");
    assert!(
        reads.len() <= 2,
        "too many RAW range reads: {}",
        reads.len()
    );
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
            cfg!(feature = "raw-full") || matches!(extension, "arw" | "cr3" | "nef");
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
        );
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
            None,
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
#[test]
fn generate_extensionless_dng_preview_from_mime() {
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
        None,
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
        &object("unsupported.nrw"),
        None,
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
        None,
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

#[test]
fn generate_local_raw_thumbnail_does_not_modify_source_mtime() {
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
    );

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
