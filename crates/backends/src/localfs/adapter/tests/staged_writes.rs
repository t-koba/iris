use super::*;

#[tokio::test]
async fn persistent_range_installed_recovery_is_read_only_and_rechecks_identity() {
    use iris_platform_integration::staging::{decode_path, remove, OwnedStage};
    let root = TempDir::new().unwrap();
    let id = BackendId("range-recovery".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let dst = file_ref(&id, "final");
    let dir = decode_path(&adapter.range_staging_path(&dst, "a-1").unwrap()).unwrap();
    let stage = OwnedStage::create(&dir, "binding", 4).unwrap();
    let identity = stage.file_identity().unwrap();
    drop(stage);
    assert!(adapter
        .open_range_write(&dst, 4, "a-1", "binding", Some("[0,0]"))
        .await
        .is_err());
    // Nullable legacy proof can be established only by normal stage validation.
    let session = adapter
        .open_range_write(&dst, 4, "a-1", "binding", None)
        .await
        .unwrap();
    assert_eq!(
        session.file_identity().unwrap().as_deref(),
        Some(identity.as_str())
    );
    session
        .write_range(
            Box::pin(std::io::Cursor::new(b"data".to_vec())),
            ByteRange {
                offset: 0,
                length: Some(4),
            },
        )
        .await
        .unwrap();
    drop(session);
    std::fs::rename(dir.join("data"), root.path().join("final")).unwrap();
    assert!(adapter
        .open_range_write(&dst, 4, "a-1", "binding", None)
        .await
        .is_err());
    assert!(adapter
        .open_range_write(&dst, 4, "a-1", "binding", Some("[0,0]"))
        .await
        .is_err());
    let session = adapter
        .open_range_write(&dst, 4, "a-1", "binding", Some(&identity))
        .await
        .unwrap();
    assert!(session.is_installed());
    let range = ByteRange {
        offset: 0,
        length: Some(4),
    };
    assert_eq!(session.read_range(range.clone()).await.unwrap(), b"data");
    assert!(session
        .write_range(Box::pin(std::io::Cursor::new(b"oops".to_vec())), range)
        .await
        .is_err());
    // Replace after verified reads: completion must reopen and compare identity.
    std::fs::rename(root.path().join("final"), root.path().join("original")).unwrap();
    std::fs::write(root.path().join("final"), b"data").unwrap();
    assert!(session.complete().await.is_err());
    assert_eq!(std::fs::read(root.path().join("final")).unwrap(), b"data");
    remove(&dir, "binding", 4).unwrap();
}

#[tokio::test]
async fn range_staging_preserves_existing_and_concurrent_destinations() {
    const CHUNK: u64 = 8 * 1024 * 1024;
    struct WaitingReader(std::sync::Arc<tokio::sync::Notify>);
    impl AsyncRead for WaitingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.0.notify_one();
            std::task::Poll::Pending
        }
    }
    for total_len in [CHUNK * 2, CHUNK * 2 + 1] {
        for outcome in ["reject", "read-failure", "cancel", "concurrent"] {
            let temp = TempDir::new().unwrap();
            let id = BackendId("range-staging".into());
            let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
            let dst = file_ref(&id, "final");
            let final_path = temp.path().join("final");
            let original = vec![0xa5; total_len as usize + 37];
            if outcome != "concurrent" {
                std::fs::write(&final_path, &original).unwrap();
            }
            let staging = adapter
                .begin_range_write(&dst, total_len, ConflictResolution::Fail)
                .await
                .unwrap();
            staging
                .write_range(
                    Box::pin(std::io::Cursor::new(vec![7; CHUNK as usize])),
                    ByteRange {
                        offset: 0,
                        length: Some(CHUNK),
                    },
                )
                .await
                .unwrap();
            if outcome == "concurrent" {
                assert!(
                    !final_path.exists(),
                    "ranges must not create the public name"
                );
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&final_path)
                    .unwrap();
                std::fs::write(&final_path, &original).unwrap();
            }
            match outcome {
                "read-failure" => {
                    let result = staging
                        .write_range(
                            Box::pin(std::io::Cursor::new(vec![9])),
                            ByteRange {
                                offset: CHUNK,
                                length: Some(total_len - CHUNK),
                            },
                        )
                        .await;
                    assert!(result.is_err());
                    drop(staging);
                }
                "cancel" => {
                    let started = std::sync::Arc::new(tokio::sync::Notify::new());
                    let reader = WaitingReader(started.clone());
                    {
                        let writing = staging.write_range(
                            Box::pin(reader),
                            ByteRange {
                                offset: CHUNK,
                                length: Some(total_len - CHUNK),
                            },
                        );
                        tokio::pin!(writing);
                        tokio::select! {
                            result = &mut writing => panic!("pending read completed: {result:?}"),
                            () = started.notified() => {}
                        }
                    } // Drop the in-progress write, then its staging owner.
                    drop(staging);
                }
                _ => {
                    staging
                        .write_range(
                            Box::pin(std::io::Cursor::new(vec![8; (total_len - CHUNK) as usize])),
                            ByteRange {
                                offset: CHUNK,
                                length: Some(total_len - CHUNK),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        staging.complete().await,
                        Err(BackendError::Conflict { .. })
                    ));
                }
            }
            assert_eq!(std::fs::read(&final_path).unwrap(), original, "{outcome}");
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                1,
                "staging cleanup: {outcome}"
            );
        }
    }
}

#[tokio::test]
async fn same_file_copies_preserve_bytes_and_conflict_semantics() {
    for can_clone in [false, true] {
        for hard_link in [false, true] {
            for mode in [
                ConflictResolution::Overwrite,
                ConflictResolution::Fail,
                ConflictResolution::Skip,
                ConflictResolution::Rename,
            ] {
                let temp = TempDir::new().expect("tempdir");
                let backend_id = BackendId("same-file-test".into());
                let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                adapter.can_clone = can_clone; // false forces the non-reflink path.
                let src = file_ref(&backend_id, "src.txt");
                let dst = file_ref(&backend_id, if hard_link { "alias.txt" } else { "src.txt" });
                std::fs::write(temp.path().join("src.txt"), b"keep original").unwrap();
                if hard_link {
                    std::fs::hard_link(temp.path().join("src.txt"), temp.path().join("alias.txt"))
                        .unwrap();
                }
                let result = adapter
                    .copy(
                        &src,
                        &dst,
                        CopyOptions {
                            on_conflict: mode.clone(),
                        },
                    )
                    .await;
                match mode {
                    ConflictResolution::Overwrite => {
                        assert!(matches!(result, Err(BackendError::Internal(_))))
                    }
                    ConflictResolution::Fail | ConflictResolution::Skip => {
                        assert!(matches!(result, Err(BackendError::Conflict { .. })))
                    }
                    ConflictResolution::Rename => {
                        result.expect("rename copies to a distinct file");
                        let renamed = if hard_link {
                            "alias (1).txt"
                        } else {
                            "src (1).txt"
                        };
                        assert_eq!(
                            std::fs::read(temp.path().join(renamed)).unwrap(),
                            b"keep original"
                        );
                    }
                }
                assert_eq!(
                    std::fs::read(temp.path().join("src.txt")).unwrap(),
                    b"keep original"
                );
                assert_eq!(
                    std::fs::read(temp.path().join(&dst.display_path)).unwrap(),
                    b"keep original"
                );
            }
        }
    }
}

#[tokio::test]
async fn existing_entries_obey_conflicts_for_every_mutation() {
    for dangling in [false, true] {
        if dangling && !cfg!(unix) {
            continue;
        }
        for mode in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
            ConflictResolution::Overwrite,
        ] {
            // Overwrite's historical symlink-following behavior for writes is unchanged.
            if dangling && matches!(mode, ConflictResolution::Overwrite) {
                continue;
            }
            for operation in ["write", "stream", "clone-copy", "byte-copy", "move"] {
                let temp = TempDir::new().expect("tempdir");
                let backend_id = BackendId("conflict-test".into());
                let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                adapter.can_clone = operation == "clone-copy";
                let src = file_ref(&backend_id, "src.txt");
                let dst = file_ref(&backend_id, "dst.txt");
                std::fs::write(temp.path().join("src.txt"), b"ours").expect("source");
                let dst_path = temp.path().join("dst.txt");
                if dangling {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("missing", &dst_path).expect("dangling link");
                } else {
                    std::fs::write(&dst_path, b"theirs").expect("destination");
                }
                let result = match operation {
                    "write" => {
                        adapter
                            .write_object(&dst, b"ours".to_vec(), mode.clone())
                            .await
                    }
                    "stream" => adapter
                        .write_from_reader(
                            &dst,
                            Box::pin(std::io::Cursor::new(b"ours")),
                            Some(4),
                            mode.clone(),
                        )
                        .await
                        .map(|outcome| outcome.ticket),
                    "move" => {
                        adapter
                            .move_object(
                                &src,
                                &dst,
                                MoveOptions {
                                    on_conflict: mode.clone(),
                                },
                            )
                            .await
                    }
                    _ => {
                        adapter
                            .copy(
                                &src,
                                &dst,
                                CopyOptions {
                                    on_conflict: mode.clone(),
                                },
                            )
                            .await
                    }
                };
                let renamed = matches!(mode, ConflictResolution::Rename);
                let overwritten = matches!(mode, ConflictResolution::Overwrite);
                if renamed || overwritten {
                    result.expect("successful mutation");
                    let output = if renamed {
                        temp.path().join("dst (1).txt")
                    } else {
                        dst_path.clone()
                    };
                    assert_eq!(std::fs::read(output).expect("output"), b"ours");
                } else {
                    assert!(
                        matches!(result, Err(BackendError::Conflict { .. })),
                        "{operation} {mode:?}: {result:?}"
                    );
                }
                if !overwritten {
                    if dangling {
                        assert_eq!(
                            std::fs::read_link(&dst_path).expect("link survives"),
                            Path::new("missing")
                        );
                        assert!(!temp.path().join("missing").exists());
                    } else {
                        assert_eq!(std::fs::read(&dst_path).expect("destination"), b"theirs");
                    }
                }
                assert_eq!(
                    temp.path().join("src.txt").exists(),
                    operation != "move" || !(renamed || overwritten)
                );
                assert!(std::fs::read_dir(temp.path())
                    .expect("list")
                    .all(|entry| !entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".iris-")));
            }
        }
    }
}

#[tokio::test]
async fn directory_entries_obey_conflicts_for_every_mutation() {
    for mode in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
        ConflictResolution::Overwrite,
    ] {
        for operation in ["write", "stream", "clone-copy", "byte-copy", "move"] {
            let temp = TempDir::new().expect("tempdir");
            let backend_id = BackendId("dir-conflict-test".into());
            let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
            adapter.can_clone = operation == "clone-copy";
            let src = file_ref(&backend_id, "src.txt");
            let dst = file_ref(&backend_id, "dst.txt");
            std::fs::write(temp.path().join("src.txt"), b"ours").expect("source");
            let dst_path = temp.path().join("dst.txt");
            std::fs::create_dir(&dst_path).expect("directory destination");
            let result = match operation {
                "write" => {
                    adapter
                        .write_object(&dst, b"ours".to_vec(), mode.clone())
                        .await
                }
                "stream" => adapter
                    .write_from_reader(
                        &dst,
                        Box::pin(std::io::Cursor::new(b"ours")),
                        Some(4),
                        mode.clone(),
                    )
                    .await
                    .map(|outcome| outcome.ticket),
                "move" => {
                    adapter
                        .move_object(
                            &src,
                            &dst,
                            MoveOptions {
                                on_conflict: mode.clone(),
                            },
                        )
                        .await
                }
                _ => {
                    adapter
                        .copy(
                            &src,
                            &dst,
                            CopyOptions {
                                on_conflict: mode.clone(),
                            },
                        )
                        .await
                }
            };
            if matches!(mode, ConflictResolution::Rename) {
                result.expect("rename retries past directory");
                assert!(dst_path.is_dir(), "directory destination survives");
                assert_eq!(
                    std::fs::read(temp.path().join("dst (1).txt")).expect("renamed output"),
                    b"ours"
                );
            } else if matches!(mode, ConflictResolution::Overwrite) {
                assert!(
                    matches!(result, Err(BackendError::Internal(_))),
                    "{operation} overwrite onto directory must not replace it: {result:?}"
                );
                assert!(
                    dst_path.is_dir(),
                    "directory destination survives overwrite attempt"
                );
            } else {
                assert!(
                    matches!(result, Err(BackendError::Conflict { .. })),
                    "{operation} {mode:?} directory must conflict: {result:?}"
                );
                assert!(dst_path.is_dir(), "directory destination survives");
            }
            // A renamed move consumes the source; failed and overwrite-attempted
            // moves keep it.
            let renamed = matches!(mode, ConflictResolution::Rename);
            assert_eq!(
                temp.path().join("src.txt").exists(),
                operation != "move" || !renamed,
                "source lifetime for directory collision"
            );
            assert!(std::fs::read_dir(temp.path())
                .expect("list")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".iris-")));
        }
    }
}

#[tokio::test]
async fn existing_fail_skip_short_circuits_without_staging_payload() {
    use std::task::{Context, Poll};
    struct CountingReader {
        polls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl tokio::io::AsyncRead for CountingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            buf.put_slice(b"ours");
            Poll::Ready(Ok(()))
        }
    }
    for is_dir in [false, true] {
        for dangling in [false, true] {
            if dangling && (is_dir || !cfg!(unix)) {
                continue;
            }
            for mode in [ConflictResolution::Fail, ConflictResolution::Skip] {
                let temp = TempDir::new().expect("tempdir");
                let backend_id = BackendId("short-circuit-test".into());
                let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                let dst = file_ref(&backend_id, "dst.txt");
                let dst_path = temp.path().join("dst.txt");
                if dangling {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("missing", &dst_path).expect("dangling link");
                } else if is_dir {
                    std::fs::create_dir(&dst_path).expect("directory");
                } else {
                    std::fs::write(&dst_path, b"theirs").expect("destination");
                }
                let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let reader = CountingReader {
                    polls: std::sync::Arc::clone(&polls),
                };
                let result = adapter
                    .write_from_reader(&dst, Box::pin(reader), Some(4), mode.clone())
                    .await;
                assert!(
                    matches!(result, Err(BackendError::Conflict { .. })),
                    "existing target must conflict without staging: {result:?}"
                );
                assert_eq!(
                    polls.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "payload must not be read when the target already exists"
                );
                if dangling {
                    #[cfg(unix)]
                    assert_eq!(
                        std::fs::read_link(&dst_path).expect("link survives"),
                        Path::new("missing")
                    );
                } else if is_dir {
                    assert!(dst_path.is_dir());
                } else {
                    assert_eq!(std::fs::read(&dst_path).expect("destination"), b"theirs");
                }
                assert!(std::fs::read_dir(temp.path())
                    .expect("list")
                    .all(|entry| !entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".iris-")));
            }
        }
    }
}

#[test]
fn early_fail_skip_conflicts_fail_closed_on_metadata_errors() {
    let temp = TempDir::new().expect("tempdir");
    let dst = temp.path().join("destination");
    for mode in [ConflictResolution::Fail, ConflictResolution::Skip] {
        let result = LocalFsAdapter::early_conflict_using(&dst, "destination", &mode, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected metadata failure",
            ))
        });
        assert!(matches!(result, Err(BackendError::Internal(_))));
    }
    assert!(std::fs::read_dir(temp.path())
        .expect("list")
        .next()
        .is_none());
}

#[test]
fn install_handles_creators_after_selection_and_fails_closed() {
    for mode in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
    ] {
        let temp = TempDir::new().expect("tempdir");
        let src = temp.path().join("src.txt");
        let dst = temp.path().join("dst.txt");
        std::fs::write(&src, b"ours").expect("source");
        let mut attempts = 0;
        let result = install_with_conflict_using(&src, &dst, &mode, |src, selected| {
            attempts += 1;
            // Create the original and then the first suffix only AFTER each was selected.
            if attempts <= 2 {
                std::fs::write(selected, b"racer")?;
            }
            rename_no_replace(src, selected)
        });
        assert_eq!(std::fs::read(&dst).expect("racer survives"), b"racer");
        if matches!(mode, ConflictResolution::Rename) {
            result.expect("retried rename");
            assert_eq!(attempts, 3);
            assert_eq!(
                std::fs::read(temp.path().join("dst (1).txt")).expect("first racer"),
                b"racer"
            );
            assert_eq!(
                std::fs::read(temp.path().join("dst (2).txt")).expect("ours"),
                b"ours"
            );
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert_eq!(attempts, 1);
            assert_eq!(std::fs::read(&src).expect("source survives"), b"ours");
        }
    }
    let temp = TempDir::new().expect("tempdir");
    let src = temp.path().join("source");
    let dst = temp.path().join("destination");
    std::fs::write(&src, b"keep").expect("source");
    let result = install_with_conflict_using(&src, &dst, &ConflictResolution::Rename, |_, _| {
        Err(std::io::ErrorKind::Unsupported.into())
    });
    assert!(matches!(result, Err(BackendError::Internal(_))));
    assert!(src.exists());
    assert!(!dst.exists());
}

#[tokio::test]
async fn streamed_write_conflicts_with_a_creator_during_read_and_cleans_failed_data() {
    struct CreatingReader {
        destination: PathBuf,
        read: bool,
    }
    impl AsyncRead for CreatingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.read {
                std::fs::write(&self.destination, b"racer")?;
                buffer.put_slice(b"ours");
                self.read = true;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("stream-race-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "dst.txt");
    let reader = CreatingReader {
        destination: temp.path().join("dst.txt"),
        read: false,
    };
    let result = adapter
        .write_from_reader(&dst, Box::pin(reader), Some(4), ConflictResolution::Fail)
        .await;
    assert!(matches!(result, Err(BackendError::Conflict { .. })));
    assert_eq!(
        std::fs::read(temp.path().join("dst.txt")).expect("racer"),
        b"racer"
    );
    let short = file_ref(&backend_id, "short.txt");
    assert!(adapter
        .write_from_reader(
            &short,
            Box::pin(std::io::Cursor::new(b"short")),
            Some(100),
            ConflictResolution::Rename
        )
        .await
        .is_err());
    assert!(!temp.path().join("short.txt").exists());
    assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 1);
}

#[tokio::test]
async fn cancelled_streamed_write_removes_partial_staging() {
    const PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
    struct PartialThenWaitingReader {
        started: std::sync::Arc<tokio::sync::Notify>,
        remaining: usize,
        signaled_wait: bool,
    }
    impl AsyncRead for PartialThenWaitingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.as_mut().get_mut();
            if this.remaining > 0 {
                let count = this.remaining.min(buffer.remaining());
                for byte in buffer.initialize_unfilled_to(count) {
                    *byte = b'x';
                }
                buffer.advance(count);
                this.remaining -= count;
                return std::task::Poll::Ready(Ok(()));
            }
            if !this.signaled_wait {
                this.signaled_wait = true;
                this.started.notify_one();
            }
            std::task::Poll::Pending
        }
    }

    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("stream-cancel-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let reader = PartialThenWaitingReader {
        started: std::sync::Arc::clone(&started),
        remaining: PAYLOAD_BYTES,
        signaled_wait: false,
    };
    let task = tokio::spawn(async move {
        adapter
            .write_from_reader(
                &destination,
                Box::pin(reader),
                None,
                ConflictResolution::Fail,
            )
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("stream should reach a pending read after flushing partial data");
    assert!(!destination_path.exists());
    let entries = std::fs::read_dir(temp.path())
        .expect("list staging")
        .collect::<Result<Vec<_>, _>>()
        .expect("staging entries");
    assert_eq!(entries.len(), 1, "the in-flight write owns one staging dir");
    assert!(entries[0]
        .file_name()
        .to_string_lossy()
        .starts_with(".iris-write-"));
    let staged_data = entries[0].path().join("data");
    assert!(staged_data.is_file());
    assert!(
        std::fs::metadata(&staged_data)
            .expect("staged data metadata")
            .len()
            > 0,
        "the reader must flush payload bytes to staging before cancellation"
    );

    task.abort();
    assert!(task.await.expect_err("aborted write task").is_cancelled());
    assert!(
        !destination_path.exists(),
        "canceled write must not install destination"
    );
    assert_eq!(
        std::fs::read_dir(temp.path())
            .expect("list after cancel")
            .count(),
        0,
        "dropping the write future must clean its partial staging directory"
    );
}

#[tokio::test]
async fn cancelled_overwrite_preserves_existing_destination() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct PartialThenWaitingReader {
        started: std::sync::Arc<tokio::sync::Notify>,
        emitted_partial: bool,
        signaled_wait: bool,
    }
    impl AsyncRead for PartialThenWaitingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.emitted_partial {
                buffer.put_slice(b"new bytes");
                self.emitted_partial = true;
                return std::task::Poll::Ready(Ok(()));
            }
            if !self.signaled_wait {
                self.signaled_wait = true;
                self.started.notify_one();
            }
            std::task::Poll::Pending
        }
    }

    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-cancel-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"original bytes").expect("existing destination");
    #[cfg(unix)]
    std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o600))
        .expect("restrictive mode");
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let reader = PartialThenWaitingReader {
        started: std::sync::Arc::clone(&started),
        emitted_partial: false,
        signaled_wait: false,
    };
    let task = tokio::spawn(async move {
        adapter
            .write_from_reader(
                &destination,
                Box::pin(reader),
                None,
                ConflictResolution::Overwrite,
            )
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("overwrite stream should block after partial input");
    assert_eq!(
        std::fs::read(&destination_path).expect("destination during write"),
        b"original bytes",
        "a streamed overwrite must preserve the existing destination until install"
    );

    task.abort();
    assert!(task
        .await
        .expect_err("aborted overwrite task")
        .is_cancelled());
    assert_eq!(
        std::fs::read(&destination_path).expect("destination after cancel"),
        b"original bytes",
        "cancelling an overwrite must preserve existing destination contents"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&destination_path)
            .expect("metadata after cancel")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "cancelling an overwrite must preserve restrictive mode"
    );
    assert_eq!(
        std::fs::read_dir(temp.path())
            .expect("list after cancel")
            .count(),
        1,
        "cancelling an overwrite must remove its staging directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_preserves_restrictive_mode_under_normal_umask() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-mode-0600-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"original bytes").expect("existing destination");
    std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o600))
        .expect("restrictive mode");
    let before_ino = std::fs::metadata(&destination_path)
        .expect("metadata")
        .ino();
    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"replacement bytes")),
            Some(17),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"replacement bytes"
    );
    let metadata = std::fs::metadata(&destination_path).expect("metadata");
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o600,
        "staged overwrite must not broaden a 0600 destination to the staged umask mode"
    );
    assert_eq!(
        metadata.ino(),
        before_ino,
        "in-place commit must reuse the existing file object (preserves ACLs/xattrs)"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "successful overwrite must remove its staging directory"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn staged_overwrite_preserves_windows_file_identity() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-windows-identity-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"original bytes").expect("existing destination");
    let before = get_stable_id(&destination_path).expect("initial file identity");
    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"replacement bytes")),
            Some(17),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    assert_eq!(
        get_stable_id(&destination_path).expect("final file identity"),
        before,
        "in-place commit must retain the original NTFS file object and its DACL"
    );
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"replacement bytes"
    );
}

#[cfg(windows)]
#[test]
fn windows_staged_dir_and_file_stay_private_while_streaming() {
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"").expect("direct-parent reference");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    assert!(target.path().is_file());
    assert_eq!(
        std::fs::metadata(target.path())
            .expect("staged metadata")
            .len(),
        0,
        "staged file must exist empty before payload"
    );
    // Payload stays private: the file inherits the atomic private directory
    // DACL and never carries the parent DACL while streaming.
    std::fs::write(target.path(), b"partial payload").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path)
            .expect("audit staging DACL");
    assert!(
        dir_private,
        "staging directory must be protected owner-only while streaming: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "staged file must stay owner-only while payload is staged: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        !pre_equal,
        "private staged file must not yet match the direct-parent reference DACL: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    let names: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list parent")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !names.iter().any(|name| name.starts_with(".iris-sentinel-")),
        "sentinel is only for post-stream finalization, found {names:?}"
    );
    assert!(
        names.iter().any(|name| name.starts_with(".iris-write-")),
        "staging directory must own the in-flight payload, found {names:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_absent_install_finalizes_through_sentinel_with_parent_acl() {
    // Handle-relative regression for the parent ABA fix: the sentinel is
    // created with `NtCreateFile` bound to the verified parent handle
    // (`RootDirectory`), never via a parent pathname, so an
    // ancestor/path swap during creation cannot redirect the copied DACL.
    // The one-character destination exercises the rename-record ABI minimum.
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    let dst_path = temp.path().join("a");
    assert!(!dst_path.exists());
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path)
            .expect("pre-install audit");
    assert!(
        dir_private,
        "staging directory must stay private with payload: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "staged payload must stay owner-only before install: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        !pre_equal,
        "private staged payload must not match the parent reference before finalization: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    let staged_path = target.path().to_path_buf();
    target
        .install(&dst_path, &ConflictResolution::Fail)
        .expect("absent no-replace install");
    assert_eq!(
        std::fs::read(&dst_path).expect("installed contents"),
        b"payload bytes"
    );
    assert!(
        !staged_path.exists(),
        "private staged file must not survive finalization"
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "install must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "install must remove its sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        2,
        "install must leave only reference and destination, found {entries:?}"
    );
    let (_, final_private, post_equal) =
        windows_staging_audit(temp.path(), &dst_path, &reference_path).expect("post-install audit");
    assert!(
        post_equal,
        "finalized new file must exactly match the direct-parent reference DACL"
    );
    // The finalized file inherits the parent ACL; it is not a private copy.
    assert!(
        !final_private,
        "finalized parent-ACL file must not stay owner-only"
    );
}

#[cfg(windows)]
#[test]
fn windows_existing_overwrite_stays_in_place_with_private_staging() {
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    let acl_reference_path = temp.path().join("acl-reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    std::fs::write(&acl_reference_path, b"custom ACL reference").expect("ACL reference");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let apply_synthetic_dacl = |path: &std::path::Path| {
        for args in [
            vec!["/inheritancelevel:d".to_owned()],
            vec!["/grant".to_owned(), "*S-1-5-4:R".to_owned()],
        ] {
            let output = std::process::Command::new("icacls")
                .arg(path)
                .args(&args)
                .output()
                .expect("run icacls for synthetic DACL");
            assert!(
                output.status.success(),
                "icacls failed to set synthetic protected DACL; stdout: {}; stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    };
    // Preserve inherited access for the runner, but make both DACLs
    // protected and add the same mapped well-known Interactive SID ACE. The audit
    // helper compares exact ACE bytes and the DACL protection bit.
    apply_synthetic_dacl(&dst_path);
    apply_synthetic_dacl(&acl_reference_path);
    let (_, _, before_matches_parent) =
        windows_staging_audit(temp.path(), &dst_path, &reference_path)
            .expect("baseline parent-DACL audit");
    assert!(
        !before_matches_parent,
        "synthetic protected DACL must differ from the inherited parent DACL"
    );
    let (_, _, before_matches_synthetic) =
        windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
            .expect("baseline synthetic-DACL audit");
    assert!(
        before_matches_synthetic,
        "destination and synthetic reference must begin with identical DACL entries/protection"
    );
    let before = get_stable_id(&dst_path).expect("initial file identity");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path).expect("staging audit");
    assert!(
        dir_private,
        "overwrite staging must stay private even for existing destinations: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "overwrite staged payload must stay owner-only: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    target
        .install(&dst_path, &ConflictResolution::Overwrite)
        .expect("in-place overwrite");
    assert_eq!(
        std::fs::read(&dst_path).expect("contents"),
        b"staged replacement"
    );
    assert_eq!(
        get_stable_id(&dst_path).expect("final file identity"),
        before,
        "existing-file overwrite must reuse the file object and its DACL"
    );
    let (_, _, after_matches_synthetic) =
        windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
            .expect("post-overwrite synthetic-DACL audit");
    assert!(
        after_matches_synthetic,
        "in-place overwrite must preserve the destination's custom ACEs and DACL protection"
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "existing overwrite must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        3,
        "overwrite must leave only the two references and destination, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_bound_overwrite_disappearance_fails_closed_without_create() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let target = WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
        .expect("bound stage");
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    // Simulate a racer deleting the bound destination during streaming.
    std::fs::remove_file(&dst_path).expect("simulate disappearance");
    let result = target.install(&dst_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "disappeared bound destination must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "disappeared destination must not be recreated as a parent-DACL file"
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed bound overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed bound overwrite must not leave a sentinel, found {entries:?}"
    );
    assert!(
        entries.is_empty(),
        "failed disappearance must leave no public file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_bound_overwrite_replacement_fails_closed_without_modify() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let target = WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
        .expect("bound stage");
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    // Simulate a racer replacing the bound file with a broader-DACL file
    // during streaming: delete and recreate so the identity changes.
    std::fs::remove_file(&dst_path).expect("remove original");
    std::fs::write(&dst_path, b"racer bytes").expect("racer replacement");
    let racer_id = get_stable_id(&dst_path).expect("racer identity");
    let result = target.install(&dst_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "replaced bound destination must fail closed, got {result:?}"
    );
    assert_eq!(
        std::fs::read(&dst_path).expect("racer contents"),
        b"racer bytes",
        "bound overwrite must not modify the replacement object"
    );
    assert_eq!(
        get_stable_id(&dst_path).expect("final racer identity"),
        racer_id,
        "bound overwrite must leave the replacement file object untouched"
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed bound overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed bound overwrite must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "failed replacement must leave only the racer file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_cancelled_staged_write_leaves_no_stage_or_temp() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"partial payload").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    assert!(staging_dir.exists());
    assert!(target.path().exists());
    drop(target);
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list after cancel")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        entries.is_empty(),
        "cancellation must remove staging dir and leave no sentinel, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_stage_substitution_fails_closed_without_install() {
    let temp = TempDir::new().expect("tempdir");
    let victim_path = temp.path().join("victim.txt");
    std::fs::write(&victim_path, b"victim bytes").expect("victim");
    let dst_path = temp.path().join("new.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staged_path = target.path().to_path_buf();
    // Simulate a same-user racer substituting the predictable staged file
    // with a different object after the writer handle was verified.
    std::fs::remove_file(&staged_path).expect("remove staged");
    std::fs::write(&staged_path, b"substituted bytes").expect("substituted");
    // The verified writer would now reject the substituted object before
    // any further payload.
    let expected = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .clone();
    let writer_result = open_verified_staged_writer(&staged_path, &expected);
    assert!(
        writer_result.is_err(),
        "substituted staged file must fail writer verification, got {writer_result:?}"
    );
    let result = target.install(&dst_path, &ConflictResolution::Fail);
    assert!(
        result.is_err(),
        "substituted staged file must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "substituted staged file must not be installed"
    );
    assert_eq!(
        std::fs::read(&victim_path).expect("victim contents"),
        b"victim bytes",
        "stage substitution must not modify unrelated files"
    );
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed substitution must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed substitution must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "failed substitution must leave only the victim file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_verified_writer_requires_private_inherited_dacl() {
    // Handle-level regression for the writer gate: the exact staged handle
    // must carry the single inherited OWNER RIGHTS allow ACE before any
    // payload, while an ordinary parent-inherited file must be rejected.
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    let staged_path = target.path().to_path_buf();
    let expected = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .clone();
    // Inherited private success at the writer layer, matching the existing
    // pathname privacy audits.
    let verified =
        open_verified_staged_writer(&staged_path, &expected).expect("private writer verifies");
    drop(verified);
    // Ordinary files inherit the direct-parent DACL rather than the single
    // OWNER RIGHTS ACE, so the same gate must fail closed without writing.
    let plain_path = temp.path().join("plain.txt");
    std::fs::write(&plain_path, b"plain bytes").expect("plain file");
    let plain_id = get_stable_id(&plain_path).expect("plain identity");
    let rejected = open_verified_staged_writer(&plain_path, &plain_id);
    assert!(
        rejected.is_err(),
        "broad DACL must fail writer verification, got {rejected:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_parent_identity_mismatch_fails_closed_without_broaden() {
    use crate::common::finalize_staged_absent;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    let dst_path = temp.path().join("new.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staged_path = target.path().to_path_buf();
    let stage_id = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .to_string();
    // A mismatched parent identity must fail closed rather than applying a
    // parent DACL that was not proven to belong to the install directory.
    let bad_parent = "0:0";
    let result = finalize_staged_absent(&staged_path, &dst_path, &stage_id, bad_parent);
    assert!(
        result.is_err(),
        "mismatched parent identity must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "mismatched parent must not create the destination"
    );
    drop(target);
    let entries: Vec<_> = std::fs::read_dir(temp.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "mismatched parent must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "mismatched parent must leave only the reference file, found {entries:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn staged_overwrite_preserves_macos_acl() {
    use std::process::Command;

    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("document");
    std::fs::write(&path, b"old contents").expect("existing file");
    let acl = || {
        let listing = Command::new("/bin/ls")
            .current_dir(temp.path())
            .args(["-le", "document"])
            .output()
            .expect("read ACL");
        assert!(listing.status.success());
        // Skip the long-format file metadata; only compare the ACEs.
        std::str::from_utf8(&listing.stdout)
            .expect("listing")
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert!(Command::new("/bin/chmod")
        .args(["+a", "everyone deny execute"])
        .arg(&path)
        .output()
        .expect("set ACL")
        .status
        .success());
    let before = acl();
    assert!(before
        .iter()
        .any(|ace| ace.ends_with("everyone deny execute")));

    let id = BackendId("overwrite-acl-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    adapter
        .write_from_reader(
            &file_ref(&id, "document"),
            Box::pin(std::io::Cursor::new(b"new")),
            None,
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    assert_eq!(std::fs::read(&path).expect("contents"), b"new");
    assert!(acl() == before, "overwrite changed ACL entries");
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_preserves_executable_bits() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-exec-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "run.sh");
    let destination_path = temp.path().join("run.sh");
    std::fs::write(&destination_path, b"#!/bin/sh\necho old\n").expect("existing");
    std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o755))
        .expect("executable mode");
    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"#!/bin/sh\necho new\n")),
            None,
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    let metadata = std::fs::metadata(&destination_path).expect("metadata");
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o755,
        "staged overwrite must preserve executable bits"
    );
    assert!(std::fs::read(&destination_path)
        .expect("contents")
        .starts_with(b"#!/bin/sh\necho new"));
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_absent_racer_keeps_racer_metadata() {
    use std::os::unix::fs::PermissionsExt;
    struct CreatingReader {
        destination: PathBuf,
        read: bool,
    }
    impl AsyncRead for CreatingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.read {
                // Concurrent creator wins between selection (absent) and commit.
                std::fs::write(&self.destination, b"racer bytes").expect("racer");
                std::fs::set_permissions(&self.destination, std::fs::Permissions::from_mode(0o600))
                    .expect("racer mode");
                buffer.put_slice(b"ours");
                self.read = true;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-absent-racer-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    assert!(!destination_path.exists());
    let reader = CreatingReader {
        destination: destination_path.clone(),
        read: false,
    };
    adapter
        .write_from_reader(
            &dst,
            Box::pin(reader),
            Some(4),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("overwrite commits in place over the racer");
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"ours",
        "overwrite bytes still win, but metadata must not"
    );
    assert_eq!(
        std::fs::metadata(&destination_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "must not clobber the concurrently created file with staged umask metadata"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "commit must remove its staging directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_refuses_symlink_swap_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-symlink-race-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    let target_path = temp.path().join("target.txt");
    std::fs::write(&destination_path, b"original bytes").expect("destination");
    std::fs::write(&target_path, b"target bytes").expect("target");
    // Stage through the adapter selection path, then swap the destination for
    // a symlink before commit to simulate a replacement race.
    let target = WriteDestination::new_staged(&destination_path).expect("stage");
    std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
    std::fs::remove_file(&destination_path).expect("remove for swap");
    std::os::unix::fs::symlink("target.txt", &destination_path).expect("swap to link");
    let install_path = destination_path.clone();
    let result = tokio::task::spawn_blocking(move || {
        target.install(&install_path, &ConflictResolution::Overwrite)
    })
    .await
    .expect("worker")
    .map(|_| ());
    // The adapter-level streamed path keeps following a symlink that already
    // exists at selection time; this test covers the opposite race where a
    // regular file (or absent entry) selected for staging becomes a link.
    let _ = (adapter, destination);
    assert!(
        result.is_err(),
        "staged commit over a swapped-in symlink must fail closed"
    );
    assert!(
        std::fs::symlink_metadata(&destination_path)
            .expect("link")
            .file_type()
            .is_symlink(),
        "failed commit must leave the swapped link in place"
    );
    assert_eq!(
        std::fs::read(&target_path).expect("target"),
        b"target bytes",
        "failed commit must not follow the link into its target"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        2,
        "failed commit must clean staging but keep link and target"
    );
}

#[tokio::test]
async fn staged_overwrite_absent_installs_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-absent-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "new.txt");
    let destination_path = temp.path().join("new.txt");
    assert!(!destination_path.exists());
    adapter
        .write_from_reader(
            &dst,
            Box::pin(std::io::Cursor::new(b"fresh bytes")),
            Some(11),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("create absent destination");
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"fresh bytes"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "absent install must remove its staging directory"
    );
}

#[tokio::test]
async fn staged_overwrite_refuses_directory_swap_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"staged-bytes-source").expect("seed");
    let target = WriteDestination::new_staged(&destination_path).expect("stage");
    std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
    std::fs::remove_file(&destination_path).expect("remove for swap");
    std::fs::create_dir(&destination_path).expect("swap to directory");
    let result = target.install(&destination_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "staged commit over a directory must fail closed"
    );
    assert!(
        std::fs::symlink_metadata(&destination_path)
            .expect("dir")
            .file_type()
            .is_dir(),
        "failed commit must leave the directory in place"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "failed commit must clean its staging directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_overwrite_keeps_following_existing_symlink() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-symlink-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    let target_path = temp.path().join("target.txt");
    std::fs::write(&target_path, b"original bytes").expect("target");
    std::os::unix::fs::symlink("target.txt", &destination_path).expect("destination link");

    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"replacement bytes")),
            Some(17),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("overwrite the followed target");

    assert!(std::fs::symlink_metadata(&destination_path)
        .expect("destination metadata")
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_link(&destination_path).expect("destination link"),
        Path::new("target.txt")
    );
    assert_eq!(
        std::fs::read(&target_path).expect("followed target contents"),
        b"replacement bytes"
    );
}

#[tokio::test]
async fn nfs_non_overwrite_fails_closed_without_mutation() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("nfs-conflict-test".into());
    let adapter = LocalFsAdapter::nfs_mount(temp.path().into(), backend_id.clone());
    let src = file_ref(&backend_id, "src");
    let dst = file_ref(&backend_id, "dst");
    std::fs::write(temp.path().join("src"), b"source").expect("source");
    for mode in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
    ] {
        assert!(matches!(
            adapter
                .write_object(&dst, b"new".to_vec(), mode.clone())
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            adapter
                .copy(
                    &src,
                    &dst,
                    CopyOptions {
                        on_conflict: mode.clone()
                    }
                )
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            adapter
                .move_object(&src, &dst, MoveOptions { on_conflict: mode })
                .await,
            Err(BackendError::Unsupported { .. })
        ));
    }
    assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 1);
    adapter
        .write_object(&dst, b"allowed".to_vec(), ConflictResolution::Overwrite)
        .await
        .expect("overwrite is still available");
    assert_eq!(
        std::fs::read(temp.path().join("dst")).expect("read"),
        b"allowed"
    );
}
