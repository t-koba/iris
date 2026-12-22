//! Move-safety and pinned-move behavior tests: verification-gated deletes,
//! cancellation before and at verification completion, pin release on
//! failure, and retained-move recovery proposals.
use super::support::*;
use super::*;

#[cfg(windows)]
#[path = "move_safety/windows.rs"]
mod windows;

#[tokio::test]
async fn copy_delete_move_without_revision_removal_is_refused_before_copy() {
    let source = MockBackend::new("s3-compatible", false);
    let destination = MockBackend::new("dst", false);
    let src = make_ref("s3-compatible", "a.bin");
    let dst = make_ref("dst", "b.bin");
    source.put("a.bin", b"source");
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
    assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    assert!(destination.get("b.bin").is_none());
}

#[tokio::test]
async fn conditional_move_rejects_source_aliases_before_overwrite() {
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let src = make_ref("src", "a.bin");
    let mut same_key = src.clone();
    same_key.display_path = "alias.bin".into();
    let mut same_path = src.clone();
    same_path.key.stable_id = StableId("other".into());
    for dst in [&src, &same_key, &same_path] {
        let mut backend = MockBackend::new("src", false);
        backend.conditional_trash_etag = Some(Mutex::new(Some(r#""old""#.into())));
        backend.expect_overwrite = true;
        backend.put("a.bin", b"source");
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            dst,
            &tx,
            MoveCopyOptions {
                on_conflict: ConflictResolution::Overwrite,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(backend.get("a.bin"), Some(b"source".to_vec()));
        assert_eq!(*backend.stream_writes.lock().unwrap(), 0);
        assert_eq!(backend.range_writes.load(Ordering::Relaxed), 0);
        assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    }
}

#[tokio::test]
async fn relay_move_without_a_strong_tag_never_creates_or_overwrites() {
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    for tag in [None, Some(r#"W/"weak""#), Some("malformed")] {
        let mut source = MockBackend::new("src", false);
        source.conditional_trash_etag = Some(Mutex::new(tag.map(str::to_owned)));
        source.put("a.bin", b"source");
        let destination = MockBackend::new("dst", false);
        for on_conflict in [ConflictResolution::Fail, ConflictResolution::Overwrite] {
            if matches!(on_conflict, ConflictResolution::Overwrite) {
                destination.put("b.bin", b"existing");
            }
            let before = destination.get("b.bin");
            let result = move_via_copy_with_verify_and_control(
                &source,
                &make_ref("src", "a.bin"),
                &destination,
                &make_ref("dst", "b.bin"),
                &tx,
                MoveCopyOptions {
                    on_conflict,
                    ..Default::default()
                },
            )
            .await;
            assert!(matches!(result, Err(BackendError::Unsupported { .. })));
            assert_eq!(destination.get("b.bin"), before);
            assert_eq!(*destination.stream_writes.lock().unwrap(), 0);
            assert!(source.read_ranges.lock().unwrap().is_empty());
            assert!(source.get("a.bin").is_some());
        }
    }
}

#[tokio::test]
async fn relay_move_trashes_only_a_matching_revision_captured_before_the_copy() {
    let old = r#""old""#;
    let new = r#""new""#;
    let payload = b"same bytes even after a revision change";
    for live in [old, new] {
        let mut source = MockBackend::new("src", false);
        source.conditional_trash_etag = Some(Mutex::new(Some(old.into())));
        source.put("a.bin", payload);
        let mut destination = MockBackend::new("dst", false);
        let gate = Arc::new(VerificationReadGate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            cancel_on_finish: None,
        });
        destination.verification_read_gate = Some(gate.clone());
        let src = make_ref("src", "a.bin");
        let dst = make_ref("dst", "b.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(
                move_via_copy_with_verify_and_control(
                    &source,
                    &src,
                    &destination,
                    &dst,
                    &tx,
                    MoveCopyOptions::default(),
                ),
                async {
                    gate.started.notified().await;
                    assert_eq!(
                        destination.get("b.bin").as_deref(),
                        Some(payload.as_slice())
                    );
                    *source
                        .conditional_trash_etag
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap() = Some(live.into());
                    gate.release.notify_one();
                },
            );
            result
        })
        .await
        .unwrap();
        if live == old {
            assert_eq!(result.unwrap().source_etag.as_deref(), Some(old));
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
        }
        assert!(source.deleted_paths().is_empty());
        assert_eq!(source.get("a.bin").is_none(), old == live);
        assert_eq!(
            destination.get("b.bin").as_deref(),
            Some(payload.as_slice())
        );
    }
}

#[tokio::test]
async fn untagged_source_update_after_verification_is_not_deleted() {
    let mut source = MockBackend::new("src", false);
    source.can_etag = false;
    source.put("a.bin", b"copied bytes");
    let destination = MockBackend::new("dst", false);
    let src = make_ref("src", "a.bin");
    let dst = make_ref("dst", "b.bin");
    let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));

    client_relay_copy(
        &source,
        &src,
        &destination,
        &dst,
        &tx,
        CopyRelayOptions::default(),
    )
    .await
    .expect("copy succeeds");
    assert!(verify_copy(&source, &src, &destination, &dst, true, false)
        .await
        .unwrap()
        .is_ok());
    source.put("a.bin", b"concurrent update");

    let result = delete_source_after_verify(&source, &src, None).await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));
    assert!(source.deleted_paths().is_empty());
    assert_eq!(
        source.get("a.bin").as_deref(),
        Some(b"concurrent update".as_slice())
    );
    assert_eq!(
        destination.get("b.bin").as_deref(),
        Some(b"copied bytes".as_slice())
    );
}

#[tokio::test]
async fn delete_after_verify_rejects_unconditional_removal_for_etag_backend() {
    let mut source = MockBackend::new("s3", false);
    source.can_etag = true;
    source.put("a.bin", b"keep source bytes");
    let src = make_ref("s3", "a.bin");

    let result = delete_source_after_verify(&source, &src, Some("\"etag-17\"")).await;

    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));
    assert!(source.deleted_paths().is_empty());
    assert_eq!(
        source.get("a.bin").as_deref(),
        Some(b"keep source bytes".as_slice())
    );
}

#[tokio::test]
async fn move_via_relay_with_verify_does_not_delete_on_mismatch() {
    let src_backend = MockBackend::new("src", false);
    let dst_backend = MockBackend::new("dst", true);

    let src = make_ref("src", "a.bin");
    let dst = make_ref("dst", "b.bin");
    src_backend.put("a.bin", b"source-bytes");

    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let result = execute_copy_delete_move(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(result.is_err());
    assert!(src_backend.deleted_paths().is_empty());
}
