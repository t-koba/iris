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
        natural_source_max(&source, mtime + std::time::Duration::from_millis(1), size,).is_none()
    );
}
