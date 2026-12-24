//! Move-safety and pinned-move behavior tests: verification-gated deletes,
//! cancellation before and at verification completion, pin release on
//! failure, and retained-move recovery proposals.
use super::support::*;
use super::*;

#[cfg(windows)]
#[path = "move_safety/windows.rs"]
mod windows;

async fn relay_move_with_blocked_verification(cancel_while_pending: bool, cancel_on_finish: bool) {
    let control = TransferControl::new();
    let gate = Arc::new(VerificationReadGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        cancel_on_finish: cancel_on_finish.then(|| control.clone()),
    });
    let mut source = MockBackend::new("src", false);
    source.can_etag = false;
    let src_backend = Arc::new(source);
    let mut dst_backend = MockBackend::new("dst", false);
    // Only strong verification reads the destination, after the copy finishes.
    dst_backend.verification_read_gate = Some(Arc::clone(&gate));
    let dst_backend = Arc::new(dst_backend);
    let payload = b"keep the completed destination";
    src_backend.put("a.bin", payload);
    let mut task = tokio::spawn({
        let src_backend = Arc::clone(&src_backend);
        let dst_backend = Arc::clone(&dst_backend);
        let control = control.clone();
        async move {
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
            execute_copy_delete_move(
                src_backend.as_ref(),
                &make_ref("src", "a.bin"),
                dst_backend.as_ref(),
                &make_ref("dst", "b.bin"),
                &tx,
                MoveCopyOptions {
                    control: Some(&control),
                    user_requested_strong_verify: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await
        }
    });
    let deadline = Duration::from_secs(2);
    tokio::time::timeout(deadline, gate.started.notified())
        .await
        .expect("strong verification must start");
    assert_eq!(
        dst_backend.get("b.bin").as_deref(),
        Some(payload.as_slice())
    );
    assert_eq!(dst_backend.stream_write_count(), 1);
    assert!(src_backend.deleted_paths().is_empty());

    let result = if cancel_while_pending {
        control.cancel();
        // The independent task must wake and return before we release verification.
        let completed = tokio::time::timeout(deadline, &mut task).await;
        gate.release.notify_one();
        if completed.is_err() {
            task.abort();
        }
        completed.expect("cancellation must wake blocked verification")
    } else {
        gate.release.notify_one();
        tokio::time::timeout(deadline, &mut task)
            .await
            .expect("released verification must finish")
    }
    .expect("transfer task must not panic");

    if cancel_while_pending || cancel_on_finish {
        assert!(
            src_backend.deleted_paths().is_empty(),
            "canceled source was deleted"
        );
        let error = result.expect_err("canceled move must not succeed");
        assert_eq!(error.to_string(), "internal error: transfer canceled");
        let BackendError::Internal(inner) = error else {
            panic!("expected the existing copy-cancellation representation");
        };
        assert_eq!(
            inner.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(
            src_backend.get("a.bin").as_deref(),
            Some(payload.as_slice())
        );
    } else {
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));
        assert!(src_backend.deleted_paths().is_empty());
        assert_eq!(
            src_backend.get("a.bin").as_deref(),
            Some(payload.as_slice())
        );
    }
    assert_eq!(
        dst_backend.get("b.bin").as_deref(),
        Some(payload.as_slice())
    );
    assert_eq!(dst_backend.stream_write_count(), 1);
    assert!(dst_backend.deleted_paths().is_empty());
}

#[tokio::test]
async fn relay_move_cancellation_wakes_blocked_verification_and_retains_both_copies() {
    relay_move_with_blocked_verification(true, false).await;
}

#[tokio::test]
async fn relay_move_cancellation_at_verification_completion_skips_delete() {
    relay_move_with_blocked_verification(false, true).await;
}

#[tokio::test]
async fn relay_move_uncancelled_retains_source_without_conditional_removal() {
    relay_move_with_blocked_verification(false, false).await;
}

#[tokio::test]
async fn pinned_move_releases_source_after_copy_failure() {
    let mut source = MockBackend::new("versioned", false);
    source.versioned = true;
    source.read_failures_remaining.store(1, Ordering::Relaxed);
    let source = Arc::new(source);
    let mut destination = MockBackend::new("destination", false);
    destination.can_verify_move_destination_current = true;
    let src = make_ref("versioned", "a.bin");
    let dst = make_ref("destination", "b.bin");
    source.put(&src.display_path, b"source revision");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        source.as_ref(),
        &src,
        &destination,
        &dst,
        &tx,
        MoveCopyOptions::default(),
    )
    .await;

    assert!(result.is_err());
    assert_eq!(source.pin_release_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        source.get(&src.display_path).as_deref(),
        Some(b"source revision".as_slice())
    );
    assert!(destination.get(&dst.display_path).is_none());
    assert!(source.removed_revision.lock().unwrap().is_none());
}

#[tokio::test]
async fn aborted_relay_move_drops_pinned_source_without_explicit_release() {
    let mut source = MockBackend::new("versioned", false);
    source.versioned = true;
    let payload: Vec<u8> = (0..256 * 1024).map(|index| (index % 251) as u8).collect();
    source.put("a.bin", &payload);
    let pin_drops = Arc::new(AtomicU32::new(0));
    source.pin_drop_counter = Some(Arc::clone(&pin_drops));
    let source = Arc::new(source);
    let mut destination = MockBackend::new("destination", false);
    destination.can_verify_move_destination_current = true;
    let gate = Arc::new(StreamWriteGate::new(Arc::clone(&source.source_bytes_read)));
    destination.stream_write_gate = Some(Arc::clone(&gate));
    let destination = Arc::new(destination);
    let src = make_ref("versioned", "a.bin");
    let dst = make_ref("destination", "b.bin");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let task = tokio::spawn({
        let source = Arc::clone(&source);
        let destination = Arc::clone(&destination);
        let src = src.clone();
        let dst = dst.clone();
        async move {
            move_via_copy_with_verify_and_control(
                source.as_ref(),
                &src,
                destination.as_ref(),
                &dst,
                &tx,
                MoveCopyOptions {
                    server_side: false,
                    ..MoveCopyOptions::default()
                },
            )
            .await
        }
    });

    tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
        .await
        .expect("destination should block after the source is pinned and partially read");
    task.abort();
    let join = task.await;
    assert!(join.is_err(), "aborted transfer should not complete");
    assert!(
        join.unwrap_err().is_cancelled(),
        "abort should cancel the transfer task"
    );

    assert_eq!(
        pin_drops.load(Ordering::Relaxed),
        1,
        "dropping the transfer future must release the pinned RAII context"
    );
    assert_eq!(
        source.pin_release_calls.load(Ordering::Relaxed),
        0,
        "explicit async pin release cannot run after the future is dropped"
    );
    assert_eq!(
        source.get(&src.display_path).as_deref(),
        Some(payload.as_slice()),
        "aborted move must leave the source revision untouched"
    );
    assert!(source.deleted_paths().is_empty());
    assert!(source.removed_revision.lock().unwrap().is_none());
    assert!(destination.get(&dst.display_path).is_none());
    assert_eq!(destination.stream_write_count(), 0);
}

#[tokio::test]
async fn pinned_move_releases_source_after_verification_cancellation() {
    let control = TransferControl::new();
    let gate = Arc::new(VerificationReadGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        cancel_on_finish: None,
    });
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.verification_read_gate = Some(Arc::clone(&gate));
    let src_backend = Arc::new(backend);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    src_backend.put(&src.display_path, b"original revision");
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let task_backend = Arc::clone(&src_backend);
    let task_control = control.clone();
    let task_src = src.clone();
    let task_dst = dst.clone();
    let src_path = src.display_path.clone();
    let dst_path = dst.display_path.clone();
    let task = tokio::spawn(async move {
        move_via_copy_with_verify_and_control(
            task_backend.as_ref(),
            &task_src,
            task_backend.as_ref(),
            &task_dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                control: Some(&task_control),
                ..MoveCopyOptions::default()
            },
        )
        .await
    });

    gate.started.notified().await;
    control.cancel();
    gate.release.notify_one();
    assert!(task.await.unwrap().is_err());
    assert_eq!(src_backend.pin_release_calls.load(Ordering::Relaxed), 1);
    assert!(src_backend.removed_revision.lock().unwrap().is_none());
    let source_after_copy = src_backend.get(&src_path).unwrap();
    let destination_after_copy = src_backend.get(&dst_path).unwrap();
    assert_ne!(source_after_copy, b"original revision");
    assert_eq!(destination_after_copy, b"original revision");
}

#[tokio::test]
async fn conditional_remote_move_to_localfs_destination_verifies_content() {
    let destination_root = tempdir().expect("create destination tempdir");
    let destination_path = destination_root.path().join("destination.bin");
    let mut source = MockBackend::new("conditional-source", false);
    source.conditional_trash_etag = Some(Mutex::new(Some(r#""source""#.into())));
    source.put("source.bin", b"verified local destination");
    let destination = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-destination".into()),
    );
    assert!(
        destination
            .capabilities()
            .can_verify_move_destination_current
    );
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    move_via_copy_with_verify_and_control(
        &source,
        &make_ref("conditional-source", "source.bin"),
        &destination,
        &make_ref("local-destination", "destination.bin"),
        &tx,
        MoveCopyOptions::default(),
    )
    .await
    .expect("LocalFS destination checksum must permit a safe conditional Move");

    assert!(source.get("source.bin").is_none());
    assert_eq!(
        fs::read(destination_path).await.unwrap(),
        b"verified local destination"
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn localfs_move_without_conditional_source_removal_is_refused() {
    let source_root = tempdir().expect("create source tempdir");
    let destination_root = tempdir().expect("create destination tempdir");
    let source_path = source_root.path().join("source.bin");
    let destination_path = destination_root.path().join("destination.bin");
    fs::write(&source_path, b"source bytes")
        .await
        .expect("write synthetic source");
    let source = LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        BackendId("local-source".into()),
    );
    let destination = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-destination".into()),
    );
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    let error = move_via_copy_with_verify_and_control(
        &source,
        &make_ref("local-source", "source.bin"),
        &destination,
        &make_ref("local-destination", "destination.bin"),
        &tx,
        MoveCopyOptions::default(),
    )
    .await
    .expect_err("LocalFS must not advertise identity-bound source removal");

    assert!(matches!(error, BackendError::Unsupported { .. }));
    assert_eq!(fs::read(&source_path).await.unwrap(), b"source bytes");
    assert!(!destination_path.exists());
    let mut entries = fs::read_dir(destination_root.path()).await.unwrap();
    assert!(entries.next_entry().await.unwrap().is_none());
}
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
        destination.can_verify_move_destination_current = true;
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
