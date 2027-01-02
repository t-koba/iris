use super::*;

// Two generated RGB frames (red then blue), encoded with FFmpeg 7.1:
// python3 -c 'import sys; sys.stdout.buffer.write(bytes([255,0,0])*512 + bytes([0,0,255])*512)' |
// ffmpeg -f rawvideo -pix_fmt rgb24 -s 32x16 -framerate 1 -i pipe: -c:v mpeg4 -g 1 -q:v 2 \
//   -pix_fmt yuv420p -threads 1 -fflags +bitexact -flags:v +bitexact red-blue-32x16.mp4
#[cfg(feature = "video")]
const VIDEO_FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/red-blue-32x16.mp4");

#[cfg(feature = "video")]
async fn generate_test_video(
    backend: Arc<MemoryBackend>,
    source_size: SourceSize,
    token: &CancellationToken,
) -> Result<ThumbnailResult, BackendError> {
    ThumbnailPipeline::generate(
        backend,
        &object("sample.mp4"),
        source_size,
        Default::default(),
        &ThumbnailHint {
            max_dimension: 16,
            preferred_formats: vec![ImageFormat::Jpeg],
        },
        None,
        token,
    )
    .await
}

#[cfg(feature = "video")]
const VIDEO_PADDING: u32 = 4 * 1024 * 1024;

#[cfg(feature = "video")]
fn video_with_tail_metadata() -> Arc<MemoryBackend> {
    // Insert a free box before the final moov, leaving the sample offsets in mdat intact.
    const MOOV_OFFSET: usize = 90;
    assert_eq!(&VIDEO_FIXTURE[MOOV_OFFSET + 4..MOOV_OFFSET + 8], b"moov");
    let mut bytes = VIDEO_FIXTURE[..MOOV_OFFSET].to_vec();
    bytes.extend_from_slice(&VIDEO_PADDING.to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes.resize(MOOV_OFFSET + VIDEO_PADDING as usize, 0);
    bytes.extend_from_slice(&VIDEO_FIXTURE[MOOV_OFFSET..]);
    Arc::new(MemoryBackend {
        bytes,
        ..MemoryBackend::default()
    })
}

#[cfg(feature = "video")]
#[tokio::test]
async fn local_video_thumbnail_includes_duration() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red-blue-32x16.mp4");
    let result = ThumbnailPipeline::generate_from_path(
        &path,
        &ThumbnailHint {
            max_dimension: 16,
            preferred_formats: vec![ImageFormat::Jpeg],
        },
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.duration_secs, Some(2));
}

#[cfg(feature = "video")]
#[tokio::test]
async fn remote_video_seeks_to_tail_metadata_and_decodes_first_frame_with_bounded_ranges() {
    let backend = video_with_tail_metadata();
    let result = generate_test_video(
        backend.clone(),
        SourceSize::Cached,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.source, ThumbnailSource::PartialDecode);
    assert_eq!(result.duration_secs, Some(2));
    let image = image::load_from_memory_with_format(&result.data, image::ImageFormat::Jpeg)
        .unwrap()
        .into_rgb8();
    assert_eq!(image.dimensions(), (16, 8));
    let [r, g, b] = image.get_pixel(8, 4).0;
    assert!(
        r > 200 && g < 50 && b < 50,
        "expected the red first frame, got {r},{g},{b}"
    );
    assert_video_tail_reads_are_bounded(&backend);
}

#[cfg(feature = "video")]
#[tokio::test]
async fn remote_video_duration_only_refreshes_size_and_reads_bounded_ranges() {
    let backend = video_with_tail_metadata();
    let duration = ThumbnailPipeline::extract_video_duration(
        backend.clone(),
        &object("sample.mp4"),
        SourceSize::Cached,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(duration, Some(2));
    assert_video_tail_reads_are_bounded(&backend);
}

#[cfg(feature = "video")]
fn assert_video_tail_reads_are_bounded(backend: &MemoryBackend) {
    assert_eq!(backend.stat_calls.load(Ordering::Relaxed), 1);
    let len = backend.bytes.len() as u64;
    let reads = backend.reads.lock().unwrap();
    let transferred = backend.bytes_read.load(Ordering::Relaxed);
    assert!(
        (2..=3).contains(&reads.len()),
        "unexpected reads: {reads:?}"
    );
    assert!(
        transferred < len as usize / 4,
        "read {transferred} of {len} bytes in {} requests",
        reads.len()
    );
    assert!(reads
        .iter()
        .flatten()
        .any(|range| range.offset >= u64::from(VIDEO_PADDING)));
    for read in reads.iter() {
        let range = read.as_ref().expect("no full download");
        let length = range.length.expect("bounded range");
        assert!((1..=256 * 1024).contains(&length));
        assert!(range.offset + length <= len);
    }
}

#[cfg(feature = "video")]
#[tokio::test]
async fn remote_video_falls_back_to_download_for_thumbnails_but_not_duration() {
    for disable_range_reads in [true, false] {
        let backend = Arc::new(MemoryBackend {
            bytes: VIDEO_FIXTURE.to_vec(),
            disable_range_reads,
            stat_size: Some(None),
            ..MemoryBackend::default()
        });
        let size = if disable_range_reads {
            SourceSize::Current(Some(VIDEO_FIXTURE.len() as u64), Default::default())
        } else {
            SourceSize::Cached
        };
        let duration = ThumbnailPipeline::extract_video_duration(
            backend.clone(),
            &object("sample.mp4"),
            size.clone(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(duration, None);
        assert!(backend.reads.lock().unwrap().is_empty());
        assert_eq!(backend.bytes_read.load(Ordering::Relaxed), 0);
        assert_eq!(
            backend.stat_calls.swap(0, Ordering::Relaxed),
            usize::from(!disable_range_reads)
        );

        let result = generate_test_video(backend.clone(), size, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.duration_secs, Some(2));
        assert_eq!(
            backend.stat_calls.load(Ordering::Relaxed),
            usize::from(!disable_range_reads)
        );
        assert!(matches!(backend.reads.lock().unwrap().as_slice(), [None]));
        assert_eq!(
            backend.bytes_read.load(Ordering::Relaxed),
            VIDEO_FIXTURE.len()
        );
    }
}

#[cfg(feature = "video")]
#[tokio::test]
async fn remote_video_rejects_mismatched_range_responses() {
    let backend = Arc::new(MemoryBackend {
        bytes: VIDEO_FIXTURE.to_vec(),
        mismatch_range_response: true,
        ..MemoryBackend::default()
    });
    let result = generate_test_video(
        backend.clone(),
        SourceSize::Current(Some(VIDEO_FIXTURE.len() as u64), Default::default()),
        &CancellationToken::new(),
    )
    .await;
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected a range validation error, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(error.to_string().contains("unexpected range"));
    assert_eq!(backend.bytes_read.load(Ordering::Relaxed), 0);
    assert!(matches!(
        backend.reads.lock().unwrap().as_slice(),
        [Some(_)]
    ));
}

#[cfg(feature = "video")]
#[tokio::test]
async fn remote_video_reports_range_errors_and_cancellation_without_downloading() {
    for (kind, message) in [
        (io::ErrorKind::Other, "injected video range error"),
        (io::ErrorKind::Interrupted, "remote range read canceled"),
    ] {
        let token = CancellationToken::new();
        let backend = Arc::new(MemoryBackend {
            range_read_error: (kind == io::ErrorKind::Other).then_some(message),
            cancel_range_read: (kind == io::ErrorKind::Interrupted).then(|| token.clone()),
            ..MemoryBackend::default()
        });
        let result = generate_test_video(
            backend.clone(),
            SourceSize::Current(Some(100), Default::default()),
            &token,
        )
        .await;
        let Err(BackendError::Internal(error)) = result else {
            panic!("expected a recorded I/O error, got {result:?}");
        };
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
        assert!(error.to_string().contains(message), "{error}");
        assert!(matches!(
            backend.reads.lock().unwrap().as_slice(),
            [Some(_)]
        ));
        assert_eq!(backend.stat_calls.load(Ordering::Relaxed), 0);
    }
}
