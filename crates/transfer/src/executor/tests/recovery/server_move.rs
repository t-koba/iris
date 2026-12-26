use super::*;

async fn server_move(
    backend: &MockBackend,
    src: &ObjectRef,
    dst: &ObjectRef,
    tx: &watch::Sender<ProgressInfo>,
) -> Result<TransferResult, BackendError> {
    move_via_copy_with_verify_and_control(
        backend,
        src,
        backend,
        dst,
        tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await
}

// Synthetic integrated Move cancellation against the real S3Adapter.
// Blocks the first UploadPartCopy response, cancels with the real
// TransferControl, then asserts no later part/complete, abort, no source
// delete, and pin release. Uses only synthetic mock HTTP (no live S3).
#[tokio::test]
async fn s3_server_move_cancel_during_part_aborts_without_completing_or_deleting() {
    use iris_backends::s3::test_support::pinned_move_cancel;

    const VERSION: &str = "move-version-1";
    // COPY_PART_MAX_BYTES + 1 forces a two-part pinned multipart copy
    // (>5 GB CopyObject limit) so cancelling during part 1 can prove
    // part 2 is never issued.
    const SIZE: u64 = 5 * 1024 * 1024 * 1024 + 1;

    // Wrapper observes pin lifecycle; S3 release itself is a no-op
    // in-memory version binding, so the executor's call is the signal.
    struct S3PinObserver {
        inner: Arc<iris_backends::s3::adapter::S3Adapter>,
        release_calls: AtomicU32,
        delete_calls: AtomicU32,
    }

    #[async_trait]
    impl BackendAdapter for S3PinObserver {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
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
            self.inner.stat(object).await
        }
        async fn read(
            &self,
            object: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            self.inner.read(object, range).await
        }
        async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
            self.inner.pin_move_source(source).await
        }
        async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.delete_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.delete_pinned_move_source(source).await
        }
        async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.release_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.release_move_source_pin(source).await
        }
        async fn write_object(
            &self,
            dst: &ObjectRef,
            data: Vec<u8>,
            on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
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
        ) -> Result<OperationTicket, BackendError> {
            self.inner.copy(src, dst, options).await
        }
        async fn copy_with_control(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<OperationTicket, BackendError> {
            self.inner
                .copy_with_control(src, dst, options, control)
                .await
        }
        async fn copy_pinned_move(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<Option<ObjectRef>, BackendError> {
            self.inner
                .copy_pinned_move(src, dst, options, control)
                .await
        }
        async fn pinned_move_checksum_evidence(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
        ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
            self.inner.pinned_move_checksum_evidence(src, dst).await
        }
        async fn move_object(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.move_object(src, dst, options).await
        }
        async fn delete(
            &self,
            object: &ObjectRef,
            mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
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
        fn capabilities(&self) -> CapabilitySet {
            self.inner.capabilities()
        }
    }

    let (adapter, handle) = pinned_move_cancel(VERSION, SIZE);
    // Production policy is unchanged: default endpoint allows pinning.
    assert!(adapter.capabilities().can_pin_move_source);
    let observed = S3PinObserver {
        inner: Arc::new(adapter),
        release_calls: AtomicU32::new(0),
        delete_calls: AtomicU32::new(0),
    };

    let src = make_ref("s3:test", "source.txt");
    let mut dst = make_ref("s3:test", "target.txt");
    // make_ref reuses one stable id; an immutable-source move needs
    // distinct exact keys.
    dst.key.stable_id = StableId("target.txt".into());
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    // Block the first UploadPartCopy so cancellation lands while the part
    // is issued, then let it settle.
    let (started, resume_tx) = handle.hold_part_one();
    // Await the issued part; never drop the copy future on cancellation.
    let mut pending = Box::pin(move_via_copy_with_verify_and_control(
        &observed,
        &src,
        &observed,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            on_conflict: ConflictResolution::Fail,
            control: Some(&control),
            ..MoveCopyOptions::default()
        },
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut pending => panic!("move returned before gated UploadPartCopy: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    };
    control.cancel();
    assert!(
        futures_util::poll!(&mut pending).is_pending(),
        "issued part must settle"
    );
    resume_tx.send(()).expect("issued part must not be dropped");
    let result = tokio::time::timeout(timeout, pending).await.unwrap();
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected transfer cancellation, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "transfer canceled");

    let requests = handle.requests();
    // Pin + stat + dst preflight + probe + tagging + create + part 1 + abort.
    assert_eq!(requests.len(), 8, "{requests:?}");
    assert_eq!(requests[6].0, "PUT");
    assert!(requests[6].1.contains("partNumber=1"));
    assert!(requests[6].1.contains("uploadId=first"));
    let copy_sources = handle.copy_sources();
    assert_eq!(copy_sources.len(), 1);
    assert!(copy_sources[0].contains("versionId=move-version-1"));
    // No later part and no completion after the issued part settles.
    assert!(!requests
        .iter()
        .any(|(method, uri)| { method == "PUT" && uri.contains("partNumber=2") }));
    assert!(!requests
        .iter()
        .any(|(method, uri)| method == "POST" && uri.contains("uploadId=")));
    assert_eq!(handle.pending_responses(), 0);
    // The multipart upload is aborted, not completed.
    assert_eq!(requests[7].0, "DELETE");
    assert!(requests[7].1.contains("AbortMultipartUpload"));
    assert!(requests[7].1.contains("uploadId=first"));
    // The pinned source is not deleted: the only DELETE is the abort.
    assert_eq!(
        requests
            .iter()
            .filter(|(method, _)| *method == "DELETE")
            .count(),
        1
    );
    assert!(!requests
        .iter()
        .any(|(method, uri)| { method == "DELETE" && uri.contains("source.txt") }));
    assert_eq!(observed.delete_calls.load(Ordering::Relaxed), 0);
    // The executor releases the move pin even after cancellation.
    // Caveat: S3 release is a no-op version binding, so this counter
    // proves the executor called release; there is no S3-side effect.
    assert_eq!(observed.release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_pinned_checksum_proof_skips_body_reads() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: [7u8; 32],
            size: b"pinned bytes".len() as u64,
        }),
        destination: Some(PinnedObjectChecksum {
            sha256: [7u8; 32],
            size: b"pinned bytes".len() as u64,
        }),
    });
    let original = b"pinned bytes".to_vec();
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = server_move(&backend, &src, &dst, &tx)
        .await
        .expect("pinned proof must verify");
    assert!(result.destination.is_some());
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
    // A strong proof skips streaming body GETs entirely.
    assert!(backend.read_ranges().is_empty());
    assert_eq!(
        *backend.removed_revision.lock().unwrap(),
        Some(original.clone())
    );
    assert_eq!(backend.get("b.bin").as_deref(), Some(original.as_slice()));
}

#[tokio::test]
async fn server_move_without_pinned_proof_falls_back_to_streaming() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.put("a.bin", b"streamed bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    server_move(&backend, &src, &dst, &tx)
        .await
        .expect("streaming fallback must verify");
    // The pinned hook performed the single server-side copy; no proof means
    // fallback streaming SHA-256 reads of both revisions.
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.read_ranges().len(), 2);
    assert!(backend.removed_revision.lock().unwrap().is_some());
}

#[tokio::test]
async fn server_move_pinned_checksum_mismatch_keeps_source() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.pinned_proof_error.store(1, Ordering::Relaxed);
    backend.put("a.bin", b"pinned bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = server_move(&backend, &src, &dst, &tx).await;
    assert!(result.is_err(), "mismatch must fail verification");
    // The single pinned copy still happened exactly once before verification.
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    // Fail-closed: the pinned source is never deleted and no body fallback
    // is needed to establish the mismatch.
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert!(backend.read_ranges().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_one_sided_source_proof_hashes_only_destination() {
    use sha2::{Digest, Sha256};
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let original = b"pinned bytes".to_vec();
    let digest: [u8; 32] = Sha256::digest(&original).into();
    // Source-only evidence: the verifier must hash exactly the opposite
    // exact ref (destination) and compare digest plus streamed length.
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: digest,
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    server_move(&backend, &src, &dst, &tx)
        .await
        .expect("one-sided proof must verify");
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
    // Exactly one stream read (destination); the source stream is skipped.
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_some());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_one_sided_mismatch_and_read_error_keep_source() {
    use sha2::{Digest, Sha256};
    // Digest mismatch on the single probed side fails before deletion.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let original = b"pinned bytes".to_vec();
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: [9u8; 32],
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = server_move(&backend, &src, &dst, &tx).await;
    assert!(result.is_err(), "one-sided mismatch must fail verification");
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);

    // A read failure while hashing the opposite side also fails closed
    // before deletion.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let digest: [u8; 32] = Sha256::digest(&original).into();
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: digest,
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    backend.fail_next_reads(1);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = server_move(&backend, &src, &dst, &tx).await;
    assert!(
        result.is_err(),
        "one-sided read error must fail verification"
    );
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_hook_unhandled_falls_back_to_single_ordinary_copy() {
    // When the hook cannot handle the pinned source the executor must call
    // ordinary copy exactly once and still verify via streaming fallback.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.hook_unhandled.store(1, Ordering::Relaxed);
    backend.put("a.bin", b"fallback bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    server_move(&backend, &src, &dst, &tx)
        .await
        .expect("ordinary fallback must verify via streaming");
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert!(backend.removed_revision.lock().unwrap().is_some());
}

#[tokio::test]
async fn server_move_destination_currentness_permits_deletion_for_both_proofs() {
    // Unchanged destination keeps the source-deletion permit for the
    // metadata-checksum path (proof) and the streaming-fallback path.
    for with_proof in [true, false] {
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        if with_proof {
            *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                source: Some(PinnedObjectChecksum {
                    sha256: [7u8; 32],
                    size: b"pinned bytes".len() as u64,
                }),
                destination: Some(PinnedObjectChecksum {
                    sha256: [7u8; 32],
                    size: b"pinned bytes".len() as u64,
                }),
            });
        }
        backend.put("a.bin", b"pinned bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        server_move(&backend, &src, &dst, &tx)
            .await
            .expect("current destination must permit deletion");
        assert_eq!(
            backend.destination_current_calls.load(Ordering::Relaxed),
            1,
            "currentness probe must run after verification"
        );
        assert!(backend.removed_revision.lock().unwrap().is_some());
    }
}

#[tokio::test]
async fn cross_backend_pinned_move_requires_current_write_identity_before_source_delete() {
    for (current_etag, should_delete) in [("\"written\"", true), ("\"replacement\"", false)] {
        let mut source = MockBackend::new("source", false);
        source.versioned = true;
        source.metadata_has_etag = false;
        source.put("a.bin", b"pinned bytes");
        let mut destination = MockBackend::new("destination", false);
        destination.can_verify_move_destination_current = true;
        destination.write_outcome_etag = Some("\"written\"".into());
        destination.metadata_etag_override = Some(current_etag.into());
        let src = make_ref("source", "a.bin");
        let dst = make_ref("destination", "b.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = move_via_copy_with_verify_and_control(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;

        if should_delete {
            result.expect("unchanged write identity permits source deletion");
            assert!(source.removed_revision.lock().unwrap().is_some());
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert!(
                source.removed_revision.lock().unwrap().is_none(),
                "superseded destination keeps pinned source"
            );
        }
        assert_eq!(destination.stream_write_count(), 1);
        assert_eq!(source.pin_release_calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn conditional_trash_move_refuses_a_write_without_exact_destination() {
    let mut source = MockBackend::new("conditional-source", false);
    source.conditional_trash_etag = Some(std::sync::Mutex::new(Some("\"source\"".into())));
    source.put("a.bin", b"same bytes");
    let mut destination = MockBackend::new("destination", false);
    destination.can_verify_move_destination_current = true;
    destination.write_outcome_etag = Some("\"written\"".into());
    destination.metadata_etag_override = Some("\"written\"".into());
    destination.write_outcome_destination = false;
    let src = make_ref("conditional-source", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move destination write did not return an exact object reference"
        })
    ));
    assert!(source.get("a.bin").is_some());
}

#[tokio::test]
async fn conditional_trash_move_rechecks_destination_content_without_etag() {
    let mut source = MockBackend::new("conditional-source", false);
    source.conditional_trash_etag = Some(std::sync::Mutex::new(Some("\"source\"".into())));
    source.put("a.bin", b"same bytes");
    let mut destination = MockBackend::new("destination", false);
    destination.can_verify_move_destination_current = true;
    let src = make_ref("conditional-source", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    move_via_copy_with_verify_and_control(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await
    .expect("verified destination checksum permits conditional source trash");

    assert!(source.get("a.bin").is_none());
    assert_eq!(
        destination.get("b.bin").as_deref(),
        Some(&b"same bytes"[..])
    );
}

#[tokio::test]
async fn conditional_trash_move_keeps_source_when_destination_content_changes() {
    let mut source = MockBackend::new("conditional-source", false);
    source.conditional_trash_etag = Some(std::sync::Mutex::new(Some("\"source\"".into())));
    source.put("a.bin", b"same bytes");
    let mut destination = MockBackend::new("destination", true);
    destination.can_verify_move_destination_current = true;
    let src = make_ref("conditional-source", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(matches!(result, Err(BackendError::Conflict { .. })));
    assert!(source.get("a.bin").is_some());
}

#[tokio::test]
async fn relay_move_rechecks_exact_destination_after_large_range_write() {
    let mut source = MockBackend::new("conditional-source", false);
    source.conditional_trash_etag = Some(std::sync::Mutex::new(Some("\"source\"".into())));
    source.generate_source("a.bin", crate::chunked::CHUNKED_RANGE_MIN_BYTES);
    let mut destination = MockBackend::new("destination", false);
    destination.can_verify_move_destination_current = true;
    let src = make_ref("conditional-source", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await
    .expect("large Moves must verify the exact committed destination");

    assert_eq!(destination.stream_write_count(), 0);
    assert!(destination.range_write_count() > 0);
    assert_eq!(
        result
            .destination
            .as_ref()
            .map(|object| object.display_path.as_str()),
        Some("b.bin")
    );
    assert_eq!(
        destination.get("b.bin").map(|bytes| bytes.len() as u64),
        Some(crate::chunked::CHUNKED_RANGE_MIN_BYTES)
    );
}

#[tokio::test]
async fn conditional_trash_move_rechecks_destination_before_source_removal() {
    for (current_etag, should_delete) in [("\"written\"", true), ("\"replacement\"", false)] {
        let mut source = MockBackend::new("conditional-source", false);
        source.conditional_trash_etag = Some(std::sync::Mutex::new(Some("\"source\"".into())));
        source.put("a.bin", b"same bytes");
        let mut destination = MockBackend::new("destination", false);
        destination.can_verify_move_destination_current = true;
        destination.write_outcome_etag = Some("\"written\"".into());
        destination.metadata_etag_override = Some(current_etag.into());
        let src = make_ref("conditional-source", "a.bin");
        let dst = make_ref("destination", "b.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = move_via_copy_with_verify_and_control(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;

        if should_delete {
            result.expect("current destination permits conditional source trash");
            assert!(source.get("a.bin").is_none());
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert!(source.get("a.bin").is_some());
        }
        assert_eq!(destination.stream_write_count(), 1);
    }
}

#[tokio::test]
async fn pinned_relay_refuses_destinations_without_current_write_identity() {
    let mut source = MockBackend::new("source", false);
    source.versioned = true;
    source.put("a.bin", b"pinned bytes");
    let destination = MockBackend::new("destination", false);
    let src = make_ref("source", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    assert!(matches!(
        move_via_copy_with_verify_and_control(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await,
        Err(BackendError::Unsupported { .. })
    ));
    assert_eq!(destination.stream_write_count(), 0);
    assert!(source.removed_revision.lock().unwrap().is_none());
}

#[tokio::test]
async fn server_move_interruptions_during_destination_currentness_keep_source() {
    for pause in [false, true] {
        let control = TransferControl::new();
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        let request = control.clone();
        backend.on_destination_check = Some(Box::new(move || {
            if pause {
                request.pause()
            } else {
                request.cancel()
            }
        }));
        backend.put("a.bin", b"pinned bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));

        let transfer = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                control: Some(&control),
                ..MoveCopyOptions::default()
            },
        );
        tokio::pin!(transfer);
        if pause {
            let mut paused = control.pause_receiver();
            tokio::select! {
                biased;
                result = &mut transfer => panic!("move finished while paused: {result:?}"),
                changed = paused.changed() => changed.unwrap(),
            }
            assert!(backend.removed_revision.lock().unwrap().is_none());
            backend.stale_destination.store(1, Ordering::Relaxed);
            control.resume();
            assert!(transfer.await.is_err());
            assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 2);
        } else {
            let result = transfer.await;

            let Err(BackendError::Internal(error)) = result else {
                panic!("expected cancellation during currentness probe, got {result:?}");
            };
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::Interrupted
            );
            assert_eq!(error.to_string(), "transfer canceled");
            assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
        }
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(rx.borrow().files_completed, 0);
    }
}

#[tokio::test]
async fn server_move_destination_supersession_and_missing_keep_source_for_both_proofs() {
    // Superseded (1) and missing (2) destinations fail closed for both the
    // checksum-proof and streaming-fallback verification paths.
    for with_proof in [true, false] {
        for stale in [1u32, 2u32] {
            let mut backend = MockBackend::new("versioned", false);
            backend.versioned = true;
            if with_proof {
                *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                    source: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                    destination: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                });
            }
            backend.stale_destination.store(stale, Ordering::Relaxed);
            backend.put("a.bin", b"pinned bytes");
            let src = make_ref("versioned", "a.bin");
            let mut dst = make_ref("versioned", "b.bin");
            dst.key.stable_id = StableId("b.bin".into());
            let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = server_move(&backend, &src, &dst, &tx).await;
            assert!(
                result.is_err(),
                "stale={stale} proof={with_proof} must fail closed"
            );
            assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
            assert!(backend.removed_revision.lock().unwrap().is_none());
            assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        }
    }
}

#[tokio::test]
async fn server_move_verifies_the_pinned_revision_even_when_live_etag_matches() {
    let original = b"old revision";
    for (corrupt, short, omit_length) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, true, true),
    ] {
        let valid = !corrupt && !short;
        let mut backend = MockBackend::new("versioned", corrupt);
        backend.versioned = true;
        if short {
            // Both verification reads return the same prefix of the pinned bytes.
            backend.short_next_reads(2);
            backend.read_without_content_length = omit_length;
        }
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        backend.put(&src.display_path, original);
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = server_move(&backend, &src, &dst, &tx).await;
        assert_eq!(result.is_ok(), valid, "{result:?}");
        assert_eq!(rx.borrow().files_completed, u64::from(valid));
        if short {
            assert!(result.unwrap_err().to_string().contains("size mismatch"));
        } else if corrupt {
            assert!(result.unwrap_err().to_string().contains("hash mismatch"));
        }
        assert_ne!(backend.get(&src.display_path).unwrap(), original);
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            *backend.removed_revision.lock().unwrap(),
            valid.then(|| original.to_vec())
        );
        assert!(backend.deleted_paths().is_empty());
    }
}

#[tokio::test]
async fn server_move_adapter_observes_transfer_control_and_keeps_pinned_source() {
    let control = TransferControl::new();
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.cancel_during_server_copy = Some(control.clone());
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    backend.put(&src.display_path, b"original revision");
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            control: Some(&control),
            ..MoveCopyOptions::default()
        },
    )
    .await;
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected transfer cancellation, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "transfer canceled");
    assert_eq!(
        backend.get(&src.display_path).unwrap(),
        b"original revision"
    );
    assert!(backend.get(&dst.display_path).is_none());
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    assert_eq!(rx.borrow().files_completed, 0);
}
