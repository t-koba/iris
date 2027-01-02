//! Relay and copy behavior tests: progress reporting, headerless relays,
//! range and chunked copies, mtime preservation, and retry of transient
//! read and write failures.
use super::support::*;
use super::*;

struct StalledReader {
    first_poll: Option<Arc<tokio::sync::Notify>>,
}

impl AsyncRead for StalledReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(first_poll) = self.first_poll.take() {
            first_poll.notify_one();
        }
        Poll::Pending
    }
}

#[tokio::test]
async fn progress_reader_cancel_wakes_stalled_read() {
    let control = TransferControl::new();
    let first_poll = Arc::new(tokio::sync::Notify::new());
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    let mut reader = ProgressReader::new(
        Box::pin(StalledReader {
            first_poll: Some(first_poll.clone()),
        }),
        None,
        tx,
        control.pause_receiver(),
        control.cancel_token(),
    );
    let task = tokio::spawn(async move { reader.read(&mut [0; 1]).await });
    tokio::time::timeout(Duration::from_secs(2), first_poll.notified())
        .await
        .expect("source should be polled");
    control.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancellation should wake stalled read")
        .expect("read task should not panic")
        .expect_err("canceled read should fail");
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    assert!(error.get_ref().unwrap().is::<RelayCanceled>());
}

#[tokio::test]
async fn progress_reader_cancel_wakes_paused_read() {
    let control = TransferControl::new();
    control.pause_tx.send_replace(true);
    let first_poll = Arc::new(tokio::sync::Notify::new());
    let polled = first_poll.clone();
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    let mut reader = ProgressReader::new(
        Box::pin(StalledReader { first_poll: None }),
        None,
        tx,
        control.pause_receiver(),
        control.cancel_token(),
    );
    let task = tokio::spawn(async move {
        let mut buf = [0; 1];
        let read = reader.read(&mut buf);
        tokio::pin!(read);
        futures_util::future::poll_fn(|cx| {
            let result = read.as_mut().poll(cx);
            // The paused reader never polls its source. Signal only after the
            // read itself has registered its waits, using the task's real waker.
            polled.notify_one();
            result
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), first_poll.notified())
        .await
        .expect("paused read should be polled");
    control.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancellation should wake paused read")
        .expect("read task should not panic")
        .expect_err("canceled read should fail");
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    assert!(error.get_ref().unwrap().is::<RelayCanceled>());
    assert!(
        *control.pause_tx.borrow(),
        "cancellation must not resume the reader"
    );
}

#[tokio::test]
async fn client_relay_copy_writes_destination_content() {
    let src_root = tempdir().expect("create src tempdir");
    let dst_root = tempdir().expect("create dst tempdir");

    let src_file = src_root.path().join("from.txt");
    fs::write(&src_file, b"relay-copy-regression")
        .await
        .expect("write source file");

    let src_backend = LocalFsAdapter::new(
        src_root.path().to_path_buf(),
        BackendId("local-src".to_string()),
    );
    let dst_backend = LocalFsAdapter::new(
        dst_root.path().to_path_buf(),
        BackendId("local-dst".to_string()),
    );

    let src_ref = make_ref("local-src", "from.txt");
    let dst_ref = make_ref("local-dst", "to.txt");

    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let result = client_relay_copy(
        &src_backend,
        &src_ref,
        &dst_backend,
        &dst_ref,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("relay copy should succeed");

    assert_eq!(result.bytes_transferred, 21);

    let copied = fs::read(dst_root.path().join("to.txt"))
        .await
        .expect("read copied file");
    assert_eq!(copied, b"relay-copy-regression");
}

#[tokio::test]
async fn unknown_length_relay_reports_exact_bytes() {
    let mut source = MockBackend::new("webdav-source", false);
    source.range_read_supported = false;
    source.read_without_content_length = true;
    source.metadata_has_size = false;
    source.metadata_has_etag = false;
    let payload = b"unknown-length-relay";
    source.put("photo.bin", payload);
    let destination = MockBackend::new("local-destination", false);
    // Keep the receiver alive: a watch value is only stored while someone can read it.
    let (progress, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = client_relay_copy(
        &source,
        &make_ref("webdav-source", "photo.bin"),
        &destination,
        &make_ref("local-destination", "photo.bin"),
        &progress,
        CopyRelayOptions::default(),
    )
    .await
    .expect("unknown length relay should succeed");

    assert_eq!(result.bytes_transferred, payload.len() as u64);
    assert_eq!(
        destination.get("photo.bin").as_deref(),
        Some(payload.as_slice())
    );
    let final_progress = progress.borrow().clone();
    assert_eq!(final_progress.bytes_completed, payload.len() as u64);
    assert_eq!(final_progress.files_completed, 1);
}

#[tokio::test]
async fn conditional_headerless_relay_uses_validated_size_and_rejects_mismatches() {
    async fn transfer(
        body: &[u8],
        advertised: u64,
        etag_override: Option<&str>,
    ) -> (
        MockBackend,
        MockBackend,
        Result<TransferResult, BackendError>,
    ) {
        let mut source = MockBackend::new("webdav-source", false);
        source.range_read_supported = false;
        source.read_without_content_length = true;
        source.metadata_size_override = Some(advertised);
        source.metadata_etag_override = etag_override.map(str::to_owned);
        source.put("photo.bin", body);
        let mut destination = MockBackend::new("google-drive-destination", false);
        destination.require_content_length = true;
        let source_ref = make_ref("webdav-source", "photo.bin");
        let destination_ref = make_ref("google-drive-destination", "photo.bin");
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = client_relay_copy(
            &source,
            &source_ref,
            &destination,
            &destination_ref,
            &progress,
            CopyRelayOptions::default(),
        )
        .await;
        (source, destination, result)
    }

    let (source, destination, result) = transfer(b"exact!", 6, None).await;
    assert_eq!(result.unwrap().bytes_transferred, 6);
    assert_eq!(
        destination.get("photo.bin").as_deref(),
        Some(b"exact!".as_slice())
    );
    assert_eq!(
        source.conditional_reads.lock().unwrap().as_slice(),
        ["\"etag-6\""]
    );
    assert_eq!(
        destination.write_lengths.lock().unwrap().as_slice(),
        [Some(6)]
    );

    let (source, destination, result) = transfer(b"empty!", 6, Some("\"\"")).await;
    assert_eq!(result.unwrap().bytes_transferred, 6);
    assert_eq!(
        destination.get("photo.bin").as_deref(),
        Some(b"empty!".as_slice())
    );
    assert_eq!(
        source.conditional_reads.lock().unwrap().as_slice(),
        ["\"\""]
    );
    assert_eq!(
        destination.write_lengths.lock().unwrap().as_slice(),
        [Some(6)]
    );

    for body in [b"short".as_slice(), b"too-long".as_slice()] {
        let (source, destination, result) = transfer(body, 6, None).await;
        assert!(
            result.is_err(),
            "body length mismatch must reject the upload"
        );
        assert_eq!(source.conditional_reads.lock().unwrap().len(), 1);
        assert!(destination.get("photo.bin").is_none());
        assert_eq!(destination.stream_write_count(), 0);
    }
}

#[tokio::test]
async fn headerless_relay_does_not_guess_size_without_a_strong_etag() {
    let mut source = MockBackend::new("webdav-source", false);
    source.range_read_supported = false;
    source.read_without_content_length = true;
    source.metadata_has_size = false;
    source.metadata_has_etag = false;
    source.put("photo.bin", b"unknown");
    let mut destination = MockBackend::new("google-drive-destination", false);
    destination.require_content_length = true;
    let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = client_relay_copy(
        &source,
        &make_ref("webdav-source", "photo.bin"),
        &destination,
        &make_ref("google-drive-destination", "photo.bin"),
        &progress,
        CopyRelayOptions::default(),
    )
    .await;
    assert!(result.is_err());
    assert!(source.conditional_reads.lock().unwrap().is_empty());
    assert_eq!(destination.write_lengths.lock().unwrap().as_slice(), [None]);
    assert!(destination.get("photo.bin").is_none());
}

#[tokio::test]
async fn headerless_relay_does_not_reuse_size_from_a_weak_etag() {
    let mut source = MockBackend::new("webdav-source", false);
    source.range_read_supported = false;
    source.read_without_content_length = true;
    source.metadata_etag_override = Some("W/\"weak\"".into());
    source.put("photo.bin", b"unknown");
    let mut destination = MockBackend::new("google-drive-destination", false);
    destination.require_content_length = true;
    let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = client_relay_copy(
        &source,
        &make_ref("webdav-source", "photo.bin"),
        &destination,
        &make_ref("google-drive-destination", "photo.bin"),
        &progress,
        CopyRelayOptions::default(),
    )
    .await;
    assert!(result.is_err());
    assert!(source.conditional_reads.lock().unwrap().is_empty());
    assert_eq!(destination.write_lengths.lock().unwrap().as_slice(), [None]);
    assert_eq!(destination.stream_write_count(), 0);
}

#[tokio::test]
async fn client_relay_copy_from_handle_writes_exact_bytes_and_preserves_mtime() {
    let root = tempdir().unwrap();
    let path = root.path().join("snapshot.bin");
    fs::write(&path, b"previous destination content")
        .await
        .unwrap();
    let dst_backend = LocalFsAdapter::new(root.path().to_path_buf(), BackendId("dst".into()));
    let dst = make_ref("dst", "snapshot.bin");
    let payload = b"snapshot\0bytes".repeat(8192);
    let length = payload.len() as u64;
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = client_relay_copy_from_handle(
        ReadHandle {
            stream: Box::pin(Cursor::new(payload.clone())),
            content_length: Some(length),
            content_range: None,
        },
        Some(mtime),
        &dst_backend,
        &dst,
        &tx,
        ConflictResolution::Overwrite,
        None,
    )
    .await
    .unwrap();

    assert_eq!(fs::read(&path).await.unwrap(), payload);
    assert_eq!(file_mtime(&path), mtime);
    assert_eq!(result.bytes_transferred, length);
    let progress = rx.borrow();
    assert_eq!(progress.bytes_total, Some(length));
    assert_eq!(progress.bytes_completed, length);
    assert_eq!(progress.files_completed, 1);
}

#[tokio::test]
async fn client_relay_copy_from_handle_rejects_range_and_unknown_length() {
    let dst_backend = MockBackend::new("dst", false);
    let dst = make_ref("dst", "snapshot.bin");
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    for (content_length, content_range) in [
        (
            Some(3),
            Some(ByteRange {
                offset: 0,
                length: Some(3),
            }),
        ),
        (None, None),
    ] {
        let error = client_relay_copy_from_handle(
            ReadHandle {
                stream: Box::pin(Cursor::new(b"abc")),
                content_length,
                content_range,
            },
            None,
            &dst_backend,
            &dst,
            &tx,
            ConflictResolution::Fail,
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, BackendError::Internal(error)
                if error.downcast_ref::<std::io::Error>().unwrap().kind() == std::io::ErrorKind::InvalidInput));
    }
    assert_eq!(dst_backend.stream_write_count(), 0);
    assert_eq!(rx.borrow().files_completed, 0);
}

#[tokio::test]
async fn local_range_relay_cleans_partial_staging_without_touching_final() {
    for outcome in ["read failure", "write failure", "cancel", "concurrent"] {
        let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
        let root = tempdir().unwrap();
        let final_path = root.path().join("final");
        let original = vec![0xa5; total_len as usize + 37];
        if outcome != "concurrent" {
            std::fs::write(&final_path, &original).unwrap();
        }
        let control = TransferControl::new();
        let mut source = MockBackend::new("remote-source", false);
        source.put("source", &vec![7; total_len as usize]);
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let cancel = control.cancel_token();
        let progress = tx.clone();
        let path = final_path.clone();
        let competing = original.clone();
        source.on_second_range = Some(Box::new(move || {
            // One worker makes the hook deterministic: the first range is staged
            // before the second source read, without sleeps or scheduling races.
            assert_eq!(
                progress.borrow().bytes_completed,
                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES
            );
            if outcome != "concurrent" {
                assert_eq!(std::fs::read(&path).unwrap(), competing);
            }
            match outcome {
                "read failure" => {
                    return Err(BackendError::Unsupported {
                        operation: "injected read failure",
                    })
                }
                "write failure" => {
                    let stage_dir = std::fs::read_dir(path.parent().unwrap())
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|entry| entry.is_dir())
                        .expect("owned range staging directory");
                    // The next range must fail opening the existing stage, not
                    // create a new one or fall back to writing the public file.
                    let stage = std::fs::read_dir(stage_dir)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap();
                    std::fs::remove_file(stage.path()).unwrap();
                }
                "cancel" => cancel.cancel(),
                _ => {
                    use std::io::Write;
                    let mut creator = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .unwrap();
                    creator.write_all(&competing).unwrap();
                }
            }
            Ok(())
        }));
        let destination = LocalFsAdapter::new(root.path().into(), BackendId("local-dst".into()));
        let dst = make_ref("local-dst", "final");
        let result = copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
            src_backend: &source,
            src: make_ref("remote-source", "source"),
            dst_backend: &destination,
            dst: &dst,
            on_conflict: if outcome == "concurrent" {
                ConflictResolution::Fail
            } else {
                ConflictResolution::Overwrite
            },
            total_len,
            source_identity: None,
            requested_in_flight: 1,
            recorder: None,
            progress_tx: &tx,
            control,
            retry_policy: RetryPolicy::default(),
        })
        .await;
        match outcome {
            "read failure" => assert!(matches!(
                result,
                Err(BackendError::Unsupported {
                    operation: "injected read failure"
                })
            )),
            "write failure" => assert!(
                matches!(
                    result,
                    Err(BackendError::Internal(ref error))
                        if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                ),
                "{result:?}"
            ),
            "concurrent" => assert!(matches!(result, Err(BackendError::Conflict { .. }))),
            _ => assert!(result.is_err()),
        }
        assert_eq!(std::fs::read(final_path).unwrap(), original, "{outcome}");
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "{outcome}"
        );
        assert_eq!(tx.borrow().files_completed, 0);
    }
}

#[tokio::test]
async fn chunked_remote_to_local_overwrite_replaces_existing_file() {
    let root = tempdir().unwrap();
    let store_dir = tempdir().unwrap();
    let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
    let final_path = root.path().join("final");
    fs::write(&final_path, vec![0xa5; total_len as usize + 37])
        .await
        .unwrap();
    let source = MockBackend::new("remote-source", false);
    let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
    source.put("source", &payload);
    let destination = LocalFsAdapter::new(root.path().into(), BackendId("local-dst".into()));
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
    let resumable = ResumableTransferContext {
        job_store: Arc::new(JobStore::open(&store_dir.path().join("jobs.sqlite3")).unwrap()),
        job_id: JobId(1),
        entry_index: 0,
    };
    let result = client_relay_copy(
        &source,
        &make_ref("remote-source", "source"),
        &destination,
        &make_ref("local-dst", "final"),
        &tx,
        CopyRelayOptions {
            on_conflict: ConflictResolution::Overwrite,
            resumable: Some(&resumable),
            ..CopyRelayOptions::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(result.bytes_transferred, total_len);
    assert_eq!(rx.borrow().files_completed, 1);
    let reads = source.read_ranges();
    assert!(reads.len() > 1 && reads.iter().all(Option::is_some));
    assert_eq!(fs::read(final_path).await.unwrap(), payload);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

fn volatile_context() -> ResumableTransferContext {
    ResumableTransferContext {
        job_store: Arc::new(JobStore::open_in_memory().unwrap()),
        job_id: JobId(1),
        entry_index: 0,
    }
}

#[tokio::test]
async fn volatile_relay_streams_without_journaled_multipart() {
    let source = MockBackend::new("source", false);
    let payload = vec![42; CHUNKED_RANGE_MIN_BYTES as usize];
    source.put("file", &payload);
    let mut destination = MockBackend::new("s3-multipart:dst", false);
    destination.range_write_supported = false;
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    client_relay_copy(
        &source,
        &make_ref("source", "file"),
        &destination,
        &make_ref("s3-multipart:dst", "copy"),
        &tx,
        CopyRelayOptions {
            resumable: Some(&volatile_context()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(destination.created_multipart_uploads(), 0);
    assert_eq!(destination.stream_write_count(), 1);
    assert_eq!(destination.get("copy").unwrap(), payload);
}

#[tokio::test]
async fn local_relay_conflicts_and_installs_across_range_threshold() {
    for total_len in [
        CHUNKED_RANGE_MIN_BYTES - 1,
        CHUNKED_RANGE_MIN_BYTES,
        CHUNKED_RANGE_MIN_BYTES + 1,
    ] {
        let src_root = tempdir().unwrap();
        let dst_root = tempdir().unwrap();
        let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
        std::fs::write(src_root.path().join("source"), &payload).unwrap();
        let source = LocalFsAdapter::new(src_root.path().into(), BackendId("local-src".into()));
        let destination =
            LocalFsAdapter::new(dst_root.path().into(), BackendId("local-dst".into()));
        let src = make_ref("local-src", "source");
        let dst = make_ref("local-dst", "final");
        let final_path = dst_root.path().join("final");
        // A larger, different existing file detects truncation as well as range overwrites.
        let original = vec![0xa5; total_len as usize + 37];
        std::fs::write(&final_path, &original).unwrap();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let context = volatile_context();
        let options = CopyRelayOptions {
            resumable: (total_len == CHUNKED_RANGE_MIN_BYTES).then_some(&context),
            ..CopyRelayOptions::default()
        };
        let result =
            client_relay_copy(&source, &src, &destination, &dst, &tx, options.clone()).await;
        assert!(
            matches!(result, Err(BackendError::Conflict { .. })),
            "{result:?}"
        );
        assert_eq!(std::fs::read(&final_path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
        std::fs::remove_file(&final_path).unwrap();
        let result = client_relay_copy(&source, &src, &destination, &dst, &tx, options)
            .await
            .unwrap();
        assert_eq!(result.bytes_transferred, total_len);
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
        assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
    }
}

fn set_file_mtime(path: &std::path::Path, mtime: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open for times")
        .set_modified(mtime)
        .expect("set mtime");
}

fn file_mtime(path: &std::path::Path) -> std::time::SystemTime {
    std::fs::metadata(path)
        .expect("metadata")
        .modified()
        .expect("mtime")
}

#[tokio::test]
async fn client_relay_copy_gives_new_destination_the_source_mtime() {
    let src_root = tempdir().expect("create src tempdir");
    let dst_root = tempdir().expect("create dst tempdir");
    let src_file = src_root.path().join("photo.jpg");
    fs::write(&src_file, b"jpeg bytes")
        .await
        .expect("write source");
    let source_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    set_file_mtime(&src_file, source_mtime);

    let src_backend =
        LocalFsAdapter::new(src_root.path().to_path_buf(), BackendId("local-src".into()));
    let dst_backend =
        LocalFsAdapter::new(dst_root.path().to_path_buf(), BackendId("local-dst".into()));
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    client_relay_copy(
        &src_backend,
        &make_ref("local-src", "photo.jpg"),
        &dst_backend,
        &make_ref("local-dst", "photo.jpg"),
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("relay copy");

    assert_eq!(file_mtime(&dst_root.path().join("photo.jpg")), source_mtime);
    assert_eq!(
        file_mtime(&src_file),
        source_mtime,
        "source is never touched"
    );
}

#[tokio::test]
async fn cross_filesystem_copy_verification_does_not_license_unconditional_source_delete() {
    // The source may be updated immediately after verification; localfs has no atomic
    // conditional-removal primitive, so retain the current source instead of deleting it.
    let src_root = tempdir().expect("create src tempdir");
    let dst_root = tempdir().expect("create dst tempdir");
    let src_file = src_root.path().join("clip.mov");
    fs::write(&src_file, vec![7u8; 4096])
        .await
        .expect("write source");
    let source_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_400_000_000);
    set_file_mtime(&src_file, source_mtime);

    let src_backend =
        LocalFsAdapter::new(src_root.path().to_path_buf(), BackendId("local-src".into()));
    let dst_backend =
        LocalFsAdapter::new(dst_root.path().to_path_buf(), BackendId("local-dst".into()));
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let src = make_ref("local-src", "clip.mov");
    let dst = make_ref("local-dst", "clip.mov");
    let copied = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("cross-filesystem copy remains available");
    assert!(
        verify_copy(&src_backend, &src, &dst_backend, &dst, true, true)
            .await
            .unwrap()
            .is_ok()
    );

    let concurrent_update = vec![8u8; 4096];
    fs::write(&src_file, &concurrent_update)
        .await
        .expect("simulate source update after destination verification");
    let result =
        delete_source_after_verify(&src_backend, &src, copied.source_etag.as_deref()).await;
    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));

    let dst_file = dst_root.path().join("clip.mov");
    assert_eq!(
        fs::read(&dst_file).await.expect("read dst"),
        vec![7u8; 4096]
    );
    assert_eq!(file_mtime(&dst_file), source_mtime);
    assert_eq!(
        fs::read(&src_file).await.expect("read updated source"),
        concurrent_update
    );
}

#[tokio::test]
async fn pause_requested_before_any_transfer_subscribes_still_applies() {
    let control = TransferControl::new();
    control.pause();

    assert!(*control.pause_receiver().borrow());
    control.resume();
    assert!(!*control.pause_receiver().borrow());
}

#[tokio::test]
async fn buffered_local_relay_distinguishes_cancellation_from_read_failure() {
    let control = TransferControl::default();
    for fault in [
        MidCopyFault::ReadFailure,
        MidCopyFault::Cancel(control.clone()),
    ] {
        let root = tempdir().unwrap();
        let backend = LocalFsAdapter::new(root.path().to_path_buf(), BackendId("dst".into()));
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let error = write_relay_stream(
            Box::pin(MidCopyFaultReader {
                inner: Box::pin(Cursor::new(b"ab")),
                fault: fault.clone(),
                forwarded_first_byte: false,
            }),
            Some(2),
            &backend,
            &make_ref("dst", "copy.bin"),
            &tx,
            ConflictResolution::Overwrite,
            &control,
        )
        .await
        .unwrap_err();
        let BackendError::Internal(inner) = error else {
            panic!("unexpected error: {error}")
        };
        let io = inner.downcast_ref::<std::io::Error>().unwrap();
        let (kind, message) = match fault {
            #[cfg(windows)]
            MidCopyFault::Stall(_) => unreachable!(),
            MidCopyFault::ReadFailure => (
                std::io::ErrorKind::Other,
                "injected mid-copy source read failure",
            ),
            MidCopyFault::Cancel(_) => (std::io::ErrorKind::Interrupted, "transfer canceled"),
        };
        assert_eq!(io.kind(), kind);
        assert_eq!(io.to_string(), message);
    }
}

#[tokio::test]
async fn client_relay_copy_rejects_short_stream_without_full_completion_progress() {
    let src_backend = MockBackend::new("src", false);
    src_backend.put("from.bin", b"abcdef");
    src_backend.short_next_reads(1);
    let dst_root = tempdir().expect("create dst tempdir");
    let dst_backend = LocalFsAdapter::new(
        dst_root.path().to_path_buf(),
        BackendId("local-dst".to_string()),
    );
    let (tx, rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let error = client_relay_copy(
        &src_backend,
        &make_ref("src", "from.bin"),
        &dst_backend,
        &make_ref("local-dst", "to.bin"),
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect_err("short stream must fail the relay");

    let BackendError::Internal(error) = error else {
        panic!("expected an I/O error");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    assert!(matches!(src_backend.read_ranges().as_slice(), [None]));
    assert!(!dst_root.path().join("to.bin").exists());
    assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 0);
    let progress = rx.borrow();
    assert_eq!(progress.files_completed, 0);
    assert!(progress.bytes_completed < 6);
}

#[tokio::test]
async fn client_relay_copy_prefers_streaming_destination_write() {
    let src_backend = MockBackend::new("src", false);
    let dst_backend = MockBackend::new("dst", false);

    let src = make_ref("src", "from.bin");
    let dst = make_ref("dst", "to.bin");
    src_backend.put("from.bin", b"abcdef");

    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let result = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("relay copy should succeed");

    assert_eq!(result.bytes_transferred, 6);
    assert_eq!(dst_backend.stream_write_count(), 1);
}

#[tokio::test]
async fn client_relay_copy_uses_chunked_range_reads_for_large_sources() {
    let src_backend = MockBackend::new("s3", false);
    let dst_backend = MockBackend::new("local", false);

    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 17;
    let mut payload = vec![0u8; total_len as usize];
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    src_backend.put("large.bin", &payload);

    let src = make_ref("s3", "large.bin");
    let dst = make_ref("local", "large-copy.bin");
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let result = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("chunked relay copy should succeed");

    assert_eq!(result.bytes_transferred, total_len);
    assert_eq!(dst_backend.get("large-copy.bin"), Some(payload));

    let ranges = src_backend.read_ranges();
    assert!(ranges.iter().all(Option::is_some));
    assert_eq!(
        ranges
            .iter()
            .filter_map(|range| range.as_ref())
            .map(|range| range.offset)
            .collect::<Vec<_>>(),
        vec![
            0,
            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES,
            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
        ]
    );
}

#[tokio::test]
async fn chunked_ranged_copy_waits_for_and_uses_reclaimed_memory() {
    let budget = iris_core_domain::memory_budget::MemoryBudget::global();
    let chunk_bytes = crate::chunked::CHUNKED_RANGE_CHUNK_BYTES as usize;
    let blocker = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let available = budget.cap_bytes().saturating_sub(budget.allocated_bytes());
            if available >= chunk_bytes {
                if let Some(permit) = budget.try_acquire(available - chunk_bytes + 1) {
                    break permit;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reserve all but less than one range buffer");

    let src_backend = Arc::new(MockBackend::new("s3", false));
    let dst_backend = Arc::new(MockBackend::new("local", false));
    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
    let payload = vec![7; total_len as usize];
    src_backend.put("pressured.bin", &payload);
    let src = make_ref("s3", "pressured.bin");
    let dst = make_ref("local", "pressured-copy.bin");
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));

    let source = Arc::clone(&src_backend);
    let destination = Arc::clone(&dst_backend);
    let transfer = tokio::spawn(async move {
        client_relay_copy(
            &*source,
            &src,
            &*destination,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
    });
    let request = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let bytes = budget.wait_for_reclaim_request().await;
            if bytes >= chunk_bytes {
                break bytes;
            }
        }
    })
    .await
    .expect("ranged copy should request room for its first full chunk");
    assert!(request >= chunk_bytes);

    drop(blocker);
    let result = tokio::time::timeout(Duration::from_secs(10), transfer)
        .await
        .expect("ranged copy should finish after memory is released")
        .expect("transfer task")
        .expect("ranged copy should preserve its staged completion path");
    assert_eq!(result.bytes_transferred, total_len);
    assert_eq!(dst_backend.get("pressured-copy.bin"), Some(payload));
    let mut offsets = src_backend
        .read_ranges()
        .into_iter()
        .flatten()
        .map(|range| range.offset)
        .collect::<Vec<_>>();
    offsets.sort_unstable();
    assert_eq!(
        offsets,
        vec![
            0,
            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES,
            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
        ]
    );
}

#[tokio::test]
async fn upload_only_relay_backpressures_range_capable_source() {
    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
    let mut source = MockBackend::new("range-source", false);
    source.generate_source("generated.bin", total_len);
    let mut destination = MockBackend::new("upload-only-destination", false);
    destination.range_write_supported = false;
    let gate = Arc::new(StreamWriteGate::new(Arc::clone(&source.source_bytes_read)));
    destination.stream_write_gate = Some(Arc::clone(&gate));
    let src = make_ref("range-source", "generated.bin");
    let dst = make_ref("upload-only-destination", "large-copy.bin");
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));

    let transfer = client_relay_copy(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    );
    tokio::pin!(transfer);
    tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut transfer => panic!("upload completed before its source was released: {result:?}"),
                () = gate.started.notified() => {},
            }
        })
        .await
        .expect("destination should consume source data promptly");

    let bytes_at_first_write = gate.source_bytes_at_first_write.load(Ordering::Relaxed);
    assert_eq!(bytes_at_first_write, STREAM_PROBE_CHUNK_BYTES as u64);
    assert!(bytes_at_first_write < total_len);
    tokio::task::yield_now().await;
    assert_eq!(
        source.source_bytes_read.load(Ordering::Relaxed),
        bytes_at_first_write,
        "source must not read ahead while destination consumption is paused"
    );

    gate.release.notify_one();
    let result = transfer.await.expect("streaming relay should complete");
    assert_eq!(result.bytes_transferred, total_len);
    let source_ranges = source.read_ranges();
    assert_eq!(source_ranges.len(), 1);
    assert!(source_ranges[0].is_none());
    assert_eq!(source.source_bytes_read.load(Ordering::Relaxed), total_len);
    let output = destination.get("large-copy.bin").unwrap();
    assert_eq!(output.len() as u64, total_len);
    assert!(output
        .iter()
        .enumerate()
        .all(|(index, byte)| *byte == (index % 251) as u8));
}

#[tokio::test]
async fn chunked_copy_retries_transient_range_read_and_write_failures() {
    let src_backend = MockBackend::new("s3:retry-source", false);
    let dst_backend = MockBackend::new("s3:retry-destination", false);
    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 17;
    let payload = (0..total_len)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    src_backend.put("retry.bin", &payload);
    src_backend.fail_next_reads(2);
    src_backend.short_next_reads(1);
    dst_backend.fail_next_range_writes(1);

    let src = make_ref("s3:retry-source", "retry.bin");
    let dst = make_ref("s3:retry-destination", "retry-copy.bin");
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });
    let retry_policy = RetryPolicy {
        max_retries: 3,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        ..RetryPolicy::default()
    };

    let result = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions {
            retry_policy: Some(&retry_policy),
            ..CopyRelayOptions::default()
        },
    )
    .await
    .expect("transient failures should be retried");

    assert_eq!(result.bytes_transferred, total_len);
    assert_eq!(dst_backend.get("retry-copy.bin"), Some(payload));
    assert_eq!(src_backend.read_ranges().len(), 6);
    assert_eq!(dst_backend.range_write_count(), 4);
}

#[tokio::test]
async fn local_relay_overwrites_s3_like_destination_across_multipart_threshold() {
    let root = tempdir().unwrap();
    let source = LocalFsAdapter::new(root.path().into(), BackendId("local-src".into()));
    let src = make_ref("local-src", "source");
    let mut destination = MockBackend::new("s3-multipart:destination", false);
    destination.expect_overwrite = true;
    let dst = make_ref("s3-multipart:destination", "destination.bin");
    let other = make_ref("s3-multipart:destination", "other.bin");
    destination.put(&other.display_path, b"unrelated destination");
    let store = Arc::new(JobStore::open(&root.path().join("jobs.sqlite3")).unwrap());
    let job_id = JobId(1);
    store
        .save_job(&PersistedJob {
            id: job_id.clone(),
            state: JobState::Running,
            created_at: "2026-07-10T00:00:00Z".into(),
            updated_at: "2026-07-10T00:00:00Z".into(),
            description: "multipart overwrite".into(),
            retained_move: false,
            tasks: Vec::new(),
        })
        .unwrap();
    let context = ResumableTransferContext {
        job_store: Arc::clone(&store),
        job_id,
        entry_index: 0,
    };
    let retry = RetryPolicy {
        max_retries: 0,
        ..RetryPolicy::default()
    };
    let options = CopyRelayOptions {
        on_conflict: ConflictResolution::Overwrite,
        resumable: Some(&context),
        retry_policy: Some(&retry),
        ..CopyRelayOptions::default()
    };
    for total_len in [CHUNKED_RANGE_MIN_BYTES - 1, CHUNKED_RANGE_MIN_BYTES] {
        let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
        fs::write(root.path().join("source"), &payload)
            .await
            .unwrap();
        let old = vec![0xa5; total_len as usize + 37];
        destination.put(&dst.display_path, &old);
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let copy = |target, on_conflict| {
            client_relay_copy(
                &source,
                &src,
                &destination,
                target,
                &tx,
                CopyRelayOptions {
                    on_conflict,
                    ..options.clone()
                },
            )
        };
        let multipart = total_len == CHUNKED_RANGE_MIN_BYTES;
        if multipart {
            destination.fail_next_completes(1);
            assert!(
                matches!(copy(&dst, ConflictResolution::Overwrite).await, Err(BackendError::Network(detail)) if detail.message == "injected multipart complete failure")
            );
            assert_eq!(rx.borrow().files_completed, 0);
            assert_eq!(
                destination.get(&dst.display_path).as_deref(),
                Some(old.as_slice())
            );
            assert!(store
                .load_multipart_upload(&context.job_id, 0)
                .unwrap()
                .is_some());
            assert_eq!(destination.created_multipart_uploads(), 1);

            // Reusing the same journal entry must not let a copy to another
            // exact key finish the pending overwrite at the original key.
            for on_conflict in [ConflictResolution::Overwrite, ConflictResolution::Fail] {
                assert!(
                    matches!(copy(&other, on_conflict).await, Err(BackendError::Conflict { object }) if object.display_path == other.display_path)
                );
            }
            assert_eq!(
                destination.get(&dst.display_path).as_deref(),
                Some(old.as_slice())
            );
        }
        let result = copy(&dst, ConflictResolution::Overwrite).await.unwrap();
        assert_eq!(result.bytes_transferred, total_len);
        assert_eq!(rx.borrow().files_completed, 1);
        assert_eq!(destination.get(&dst.display_path), Some(payload));
        assert_eq!(
            destination.get(&other.display_path).as_deref(),
            Some(b"unrelated destination".as_slice())
        );
        assert_eq!(destination.stream_write_count(), 1);
        assert_eq!(
            destination.created_multipart_uploads(),
            u32::from(multipart)
        );
        assert!(store
            .load_multipart_upload(&context.job_id, 0)
            .unwrap()
            .is_none());
    }
}
