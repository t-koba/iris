use super::*;
use std::time::{Duration, SystemTime};

#[tokio::test]
async fn hydration_guard_skips_automatic_local_preview_reads() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    #[cfg(target_os = "linux")]
    let runtime = {
        let mut runtime = runtime;
        Arc::get_mut(&mut runtime).unwrap().shared_thumbnail_base = Some(temp.path().to_owned());
        runtime
    };
    let object_for = |file_name: &str| {
        let path = temp.path().join(file_name);
        let resolved = runtime.resolve_backend(&path);
        assert!(matches!(resolved.kind, VolumeKind::Local));
        ObjectRef {
            key: ObjectKey {
                backend_id: resolved.backend_id.clone(),
                stable_id: StableId(format!("probe-{file_name}")),
            },
            parent_stable_id: None,
            display_path: path.to_str().unwrap().to_owned(),
            context: None,
            local_path_is_lossy: false,
        }
    };
    let video_object = object_for("online-only.mp4");
    let pdf_object = object_for("online-only.pdf");
    let text = object_for("note.txt");
    let image = object_for("photo.png");
    std::fs::write(&text.display_path, b"sample").unwrap();
    image::RgbImage::new(7, 11)
        .save(&image.display_path)
        .unwrap();
    let cancel_token = CancellationToken::new();

    #[cfg(target_os = "linux")]
    let hint = {
        runtime.set_cache_encryption_policy(CacheEncryptionPolicy::Never);
        let path = Path::new(&image.display_path);
        let meta = path.metadata().unwrap();
        let png =
            thumbnail_result_from_cached_bytes(path, std::fs::read(path).unwrap(), None).unwrap();
        assert!(crate::runtime::shared_thumbnail_cache::store_generated_in(
            temp.path(),
            path,
            11,
            &png,
            meta.modified().unwrap(),
            meta.len(),
        ));
        ThumbnailHint {
            max_dimension: 11,
            preferred_formats: vec![ImageFormat::Png],
        }
    };

    for verdict in [true, false] {
        let video_started = Arc::new(AtomicBool::new(false));
        let pdf_started = Arc::new(AtomicBool::new(false));
        let _probe_overrides =
            install_test_local_media_probe_overrides(Arc::new(TestLocalMediaProbeOverrides {
                paths: vec![
                    PathBuf::from(&video_object.display_path),
                    PathBuf::from(&pdf_object.display_path),
                    PathBuf::from(&text.display_path),
                    PathBuf::from(&image.display_path),
                ],
                hydration_risk: verdict,
                video_started: Arc::clone(&video_started),
                video_result: Some(42),
                pdf_started: Arc::clone(&pdf_started),
                pdf_result: Some(7),
            }));

        // The real entry points, with the production classifier and opener
        // call sites under test-only overrides.
        let video = runtime
            .extract_video_duration(&video_object, &cancel_token)
            .await;
        let pdf = runtime
            .extract_pdf_page_count(&pdf_object, &cancel_token)
            .await;

        assert_eq!(video_started.load(Ordering::SeqCst), !verdict);
        assert_eq!(pdf_started.load(Ordering::SeqCst), !verdict);
        assert_eq!(video, (!verdict).then_some(42));
        assert_eq!(pdf, (!verdict).then_some(7));
        assert_eq!(
            runtime.read_object_prefix(&text, 3).await,
            (!verdict).then(|| b"sam".to_vec())
        );
        let metadata = runtime.extract_image_metadata(&image).await;
        assert_eq!(metadata.is_some(), !verdict);
        assert_eq!(metadata.and_then(|m| m.width), (!verdict).then_some(7));
        #[cfg(target_os = "linux")]
        {
            let result = runtime
                .generate_thumbnail(&image, &hint, Some("image/png"), &cancel_token)
                .await;
            if verdict {
                assert!(matches!(
                    result,
                    Err(ThumbnailGenerationError::Unsupported(_))
                ));
            } else {
                let hit = result.unwrap();
                assert_eq!(hit.source, ThumbnailSource::Cached);
                assert_eq!((hit.width, hit.height), (7, 11));
            }
        }
        let caller = std::thread::current().id();
        let worker = local_preview_probe(Path::new(&text.display_path), |_| {
            Some(std::thread::current().id())
        })
        .await;
        assert_eq!(worker.is_some(), !verdict);
        assert_ne!(worker, Some(caller));
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct PdfReadProbe {
    stat_calls: std::sync::atomic::AtomicUsize,
    stat_sizes: Mutex<Vec<Option<u64>>>,
    full_reads: std::sync::atomic::AtomicUsize,
    reads: Mutex<Vec<Option<ByteRange>>>,
}

#[cfg(not(target_os = "macos"))]
struct PdfProbeAdapter {
    inner: Arc<LocalFsAdapter>,
    probe: Arc<PdfReadProbe>,
}

#[cfg(not(target_os = "macos"))]
#[async_trait::async_trait]
impl BackendAdapter for PdfProbeAdapter {
    async fn connect(
        &self,
    ) -> Result<iris_core_domain::types::session::BackendSession, BackendError> {
        self.inner.connect().await
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<iris_core_domain::types::list::ListCursor>,
    ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
        self.inner.list_names(dir, cursor).await
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.probe
            .stat_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let metadata = self.inner.stat(object).await?;
        self.probe.stat_sizes.lock().unwrap().push(metadata.size);
        Ok(metadata)
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<iris_core_domain::types::read_handle::ReadHandle, BackendError> {
        if range.is_none() {
            self.probe
                .full_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.probe.reads.lock().unwrap().push(range.clone());
        self.inner.read(object, range).await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
        self.inner.write_object(dst, data, on_conflict).await
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        self.inner.mkdir(parent, name).await
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
        self.inner.copy(src, dst, options).await
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
        self.inner.move_object(src, dst, options).await
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
        self.inner.delete(object, mode).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        self.inner.get_metadata(object, level).await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        self.inner.get_stable_id(object).await
    }

    fn capabilities(&self) -> iris_core_domain::types::capability::CapabilitySet {
        self.inner.capabilities()
    }
}

#[cfg(not(target_os = "macos"))]
fn valid_pdf_with_large_stream() -> Vec<u8> {
    use std::io::Write;

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Resources << >> >>",
    ]
    .iter()
    .enumerate()
    {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    offsets.push(pdf.len());
    let padding = 2 * 1024 * 1024;
    writeln!(pdf, "4 0 obj\n<< /Length {padding} >>\nstream").unwrap();
    pdf.resize(pdf.len() + padding, b' ');
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    pdf
}

fn test_cached_object(size: Option<u64>, mtime: Option<SystemTime>) -> CachedObject {
    CachedObject {
        backend_id: "local".to_string(),
        stable_id: "inode-1".to_string(),
        display_path: "/tmp/photo.jpg".to_string(),
        size,
        mtime,
        content_type: Some("image/jpeg".to_string()),
        etag: Some("etag-1".to_string()),
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    }
}

fn test_thumbnail_entry(
    source_size: Option<u64>,
    source_mtime: Option<SystemTime>,
) -> ThumbnailEntry {
    ThumbnailEntry {
        backend_id: "local".to_string(),
        stable_id: "inode-1".to_string(),
        dimension: 256,
        format: ImageFormat::Jpeg,
        cache_file_path: PathBuf::from("/tmp/thumb.jpg"),
        byte_size: 1024,
        generated_at: SystemTime::now(),
        source_size,
        source_mtime,
        source_etag: Some("etag-1".to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn stale_catalog_pdf_thumbnail_refreshes_size_and_uses_bounded_ranges() {
    use iris_thumb_preview::pipeline::SourceSize;
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("remote");
    std::fs::create_dir_all(&root).unwrap();
    let pdf_path = root.join("sample.pdf");
    let pdf = valid_pdf_with_large_stream();
    std::fs::write(&pdf_path, &pdf).unwrap();
    let page_count = if let Some(required) = std::env::var_os("IRIS_PDFIUM_REQUIRE_LIBRARY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        // Page counting initializes the fallible PDFium binding. Only then can the
        // read-only accessor report which library the fresh process actually loaded.
        let page_count = iris_thumb_preview::pdf::pdf_page_count(&pdf_path);
        let loaded = iris_thumb_preview::pdf::loaded_pdfium_library()
            .unwrap_or_else(|| panic!("required PDFium library {required:?} was not bound"));
        let loaded_canonical = std::fs::canonicalize(loaded).unwrap_or_else(|error| {
            panic!("cannot canonicalize bound PDFium library {loaded:?}: {error}")
        });
        let required_canonical = std::fs::canonicalize(&required).unwrap_or_else(|error| {
            panic!("cannot canonicalize required PDFium library {required:?}: {error}")
        });
        assert_eq!(
            loaded_canonical, required_canonical,
            "bound PDFium library is not the required library",
        );
        page_count
    } else {
        if !iris_thumb_preview::pdf::pdf_renderer_available() {
            eprintln!("skipping ranged PDF thumbnail regression: PDFium is unavailable");
            return;
        }
        iris_thumb_preview::pdf::pdf_page_count(&pdf_path)
    };
    assert_eq!(
        page_count,
        Some(1),
        "available PDF renderer failed to parse the synthetic PDF",
    );

    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("pdf-range-probe".into());
    let probe = Arc::new(PdfReadProbe::default());
    let adapter = Arc::new(PdfProbeAdapter {
        inner: Arc::new(LocalFsAdapter::new(root.clone(), backend_id.clone())),
        probe: probe.clone(),
    });
    runtime
        .registry
        .lock()
        .unwrap()
        .register(backend_id.clone(), adapter);
    runtime
        .registered_backends
        .lock()
        .unwrap()
        .push(RegisteredBackend {
            oauth_client: None,
            oauth_token_revoker: None,
            backend_id: backend_id.clone(),
            root_path: root.clone(),
            remote_root: None,
            kind: VolumeKind::OtherNetwork,
            display_name: "synthetic PDF backend".into(),
            root_stable_id: StableId("root".into()),
        });
    let object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("sample".into()),
        },
        parent_stable_id: Some(StableId("root".into())),
        display_path: pdf_path.to_string_lossy().into_owned(),
        context: None,
        local_path_is_lossy: false,
    };
    let stale_metadata = CachedObject {
        backend_id: backend_id.0.clone(),
        stable_id: object.key.stable_id.0.clone(),
        display_path: object.display_path.clone(),
        size: Some(4),
        mtime: Some(SystemTime::UNIX_EPOCH),
        content_type: Some("application/pdf".into()),
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    };
    runtime
        .catalog
        .lock()
        .unwrap()
        .upsert_object(&stale_metadata)
        .unwrap();

    let resolved = runtime.resolve_backend(Path::new(&object.display_path));
    let (cached, source_size) = runtime
        .load_source_metadata(&object, &resolved, Some("application/pdf"))
        .await
        .unwrap();
    assert_eq!(source_size, SourceSize::Cached);
    assert_eq!(
        cached.size,
        Some(4),
        "the catalog size is intentionally stale"
    );
    let thumbnail = runtime
        .generate_thumbnail(
            &object,
            &ThumbnailHint {
                max_dimension: 64,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
            Some("application/pdf"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!((thumbnail.width, thumbnail.height), (64, 32));
    assert_eq!(thumbnail.page_count, Some(1));
    assert_eq!(probe.stat_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        probe.stat_sizes.lock().unwrap().as_slice(),
        &[Some(pdf.len() as u64)]
    );
    assert_eq!(probe.full_reads.load(Ordering::SeqCst), 0);

    let reads = probe.reads.lock().unwrap();
    assert!(!reads.is_empty());
    assert!(reads.iter().all(|range| range
        .as_ref()
        .is_some_and(|range| range.length.is_some_and(|length| length <= 256 * 1024))));
    let read_bytes = reads
        .iter()
        .filter_map(|range| range.as_ref()?.length)
        .sum::<u64>();
    assert!(read_bytes < pdf.len() as u64);
}

#[tokio::test]
async fn thumbnail_decoder_panics_become_per_preview_failures() {
    let result: Result<(), ThumbnailGenerationError> =
        super::contain_thumbnail_panic(async { panic!("simulated decoder panic") }).await;
    assert!(matches!(
        result,
        Err(ThumbnailGenerationError::Failed(message))
            if message == "thumbnail decoder panicked"
    ));
}

#[tokio::test]
async fn remote_source_marks_catalog_sizes_as_cached_even_when_missing() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let path = temp.path().join("sample.pdf");
    let bytes = b"%PDF-new";
    std::fs::write(&path, bytes).unwrap();
    let backend_id = BackendId("pdf-metadata-test".into());
    let object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("sample".into()),
        },
        parent_stable_id: None,
        display_path: path.to_str().unwrap().into(),
        context: None,
        local_path_is_lossy: false,
    };
    // Exercise the remote metadata path with a local adapter, without a server.
    let resolved = ResolvedBackend {
        adapter: runtime.ensure_local_adapter(&backend_id, temp.path()),
        backend_id,
        root_path: temp.path().to_path_buf(),
        remote_root: None,
        kind: VolumeKind::OtherNetwork,
        root_stable_id: StableId("root".into()),
    };
    let (mut snapshot, size) = runtime
        .load_source_metadata(&object, &resolved, Some("application/pdf"))
        .await
        .unwrap();
    assert_eq!(
        size,
        SourceSize::Current(
            Some(bytes.len() as u64),
            Revision {
                mtime: snapshot.mtime,
                etag: snapshot.etag.clone()
            }
        )
    );

    for cached_size in [Some(4), Some(16), None] {
        snapshot.size = cached_size;
        runtime
            .catalog
            .lock()
            .unwrap()
            .upsert_object(&snapshot)
            .unwrap();
        let (cached, size) = runtime
            .load_source_metadata(&object, &resolved, Some("application/pdf"))
            .await
            .unwrap();
        assert_eq!(size, SourceSize::Cached);
        assert_eq!(cached.size, cached_size);
        let result = iris_thumb_preview::pipeline::ThumbnailPipeline::generate(
            resolved.adapter.clone(),
            &object,
            size,
            Default::default(),
            &ThumbnailHint {
                max_dimension: 32,
                preferred_formats: vec![ImageFormat::Jpeg],
            },
            Some("application/pdf"),
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_err(), "the synthetic PDF is deliberately invalid");
    }
}

#[tokio::test]
async fn cache_failures_preserve_previews_and_encryption_policy() {
    let temp = tempfile::tempdir().unwrap();
    let mut runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    Arc::get_mut(&mut runtime).unwrap().session_cache.take();
    let dir = runtime.cache_dir("thumbnail-cache").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let path = temp.path().join("sample.png");
    image::RgbImage::new(32, 32).save(&path).unwrap();
    let object = runtime.object_ref_for_drop_path(&path).unwrap();
    let hint = ThumbnailHint {
        max_dimension: 16,
        preferred_formats: vec![ImageFormat::Jpeg],
    };

    // A queued request from an ejected share must not preview the local
    // file now visible at the same path, even with the session cache off.
    let mut stale = object.clone();
    stale.key.backend_id = BackendId("disconnected".into());
    assert!(runtime
        .generate_thumbnail(&stale, &hint, Some("image/png"), &CancellationToken::new())
        .await
        .is_err());

    for (policy, persist) in [
        (CacheEncryptionPolicy::Always, false),
        (CacheEncryptionPolicy::Never, true),
    ] {
        runtime.set_cache_encryption_policy(policy);
        let thumbnail = runtime
            .generate_thumbnail(&object, &hint, Some("image/png"), &CancellationToken::new())
            .await
            .unwrap();
        assert!(!thumbnail.data.is_empty());
        let key = &object.key;
        let entry = runtime
            .catalog
            .lock()
            .unwrap()
            .get_thumbnail(&key.backend_id.0, &key.stable_id.0, hint.max_dimension)
            .unwrap();
        assert_eq!(entry.is_some(), persist);
        let file = dir.read_dir().unwrap().next().transpose().unwrap();
        let file_path = file.map(|file| std::fs::canonicalize(file.path()).unwrap());
        let entry_path = entry.map(|entry| std::fs::canonicalize(entry.cache_file_path).unwrap());
        assert_eq!(file_path, entry_path);
    }

    let token = CancellationToken::new();
    let preview = || runtime.generate_thumbnail(&object, &hint, Some("image/png"), &token);
    assert_eq!(preview().await.unwrap().source, ThumbnailSource::Cached);

    // Make the private cache unreadable and unwritable, even as root.
    let saved = temp.path().join("saved-cache");
    std::fs::rename(&dir, &saved).unwrap();
    std::fs::write(&dir, b"not a directory").unwrap();
    let fresh = preview().await.unwrap();
    assert_ne!(fresh.source, ThumbnailSource::Cached);
    assert!(!fresh.data.is_empty());
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(saved, &dir).unwrap();
    assert_eq!(preview().await.unwrap().source, ThumbnailSource::Cached);

    // A truncated entry is regenerated and its old file retired.
    let old = dir.read_dir().unwrap().next().unwrap().unwrap().path();
    std::fs::write(&old, b"broken").unwrap();
    assert_ne!(preview().await.unwrap().source, ThumbnailSource::Cached);
    assert!(!old.exists());
    assert_eq!(dir.read_dir().unwrap().count(), 1);
}

#[test]
fn persistent_thumbnail_is_current_requires_matching_source_snapshot() {
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let current = test_cached_object(Some(4_096), Some(mtime));
    let entry = test_thumbnail_entry(Some(4_096), Some(mtime));

    assert!(persistent_thumbnail_is_current(&entry, &current));
}

#[test]
fn persistent_thumbnail_is_current_rejects_stale_thumbnail_after_metadata_update() {
    let old_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let new_mtime = old_mtime + Duration::from_secs(60);
    let current = test_cached_object(Some(8_192), Some(new_mtime));
    let stale_entry = test_thumbnail_entry(Some(4_096), Some(old_mtime));

    assert!(!persistent_thumbnail_is_current(&stale_entry, &current));
}

#[test]
fn encrypted_session_key_tracks_source_changes() {
    let key = |size, secs| {
        thumbnail_session_cache_key(
            256,
            &test_cached_object(
                Some(size),
                Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
            ),
        )
    };
    assert_eq!(key(10, 100), key(10, 100));
    assert_ne!(key(10, 100), key(11, 100));
    assert_ne!(key(10, 100), key(10, 101));
}

#[test]
fn persistent_thumbnail_outside_owned_cache_is_not_read() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let cache_dir = runtime.cache_dir("thumbnail-cache").unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let outside_path = temp.path().join("outside.png");
    image::RgbImage::new(3, 5).save(&outside_path).unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let source = CachedObject {
        backend_id: "local".to_string(),
        stable_id: "outside-cache-probe".to_string(),
        display_path: "/virtual/source.png".to_string(),
        size: Some(128),
        mtime: Some(mtime),
        content_type: Some("image/png".to_string()),
        etag: Some("source-v1".to_string()),
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    };
    let thumbnail = ThumbnailEntry {
        backend_id: source.backend_id.clone(),
        stable_id: source.stable_id.clone(),
        dimension: 256,
        format: ImageFormat::Png,
        cache_file_path: outside_path.clone(),
        byte_size: std::fs::metadata(&outside_path).unwrap().len(),
        generated_at: SystemTime::now(),
        source_size: source.size,
        source_mtime: source.mtime,
        source_etag: source.etag.clone(),
    };
    {
        let catalog = runtime.catalog.lock().unwrap();
        catalog.upsert_object(&source).unwrap();
        catalog.upsert_thumbnail(&thumbnail).unwrap();
    }

    assert!(runtime.load_persistent_thumbnail(256, &source).is_none());
    assert!(outside_path.exists());
}
