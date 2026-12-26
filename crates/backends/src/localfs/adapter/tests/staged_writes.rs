use super::*;

#[cfg(unix)]
mod posix;
#[cfg(windows)]
mod windows;

/// Names of the entries currently in `dir`.
#[cfg(windows)]
fn dir_entry_names(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn external_stage_writes_must_be_complete_before_overwrite() {
    let dir = TempDir::new().unwrap();
    let dst = dir.path().join("photo");
    std::fs::write(&dst, b"original").unwrap();
    let mode = ConflictResolution::Overwrite;
    let mut stage = WriteDestination::new(&dst, &mode).unwrap();
    std::fs::write(stage.path(), b"new").unwrap();
    assert!(stage.refresh_size(4).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), b"original");
    stage.refresh_size(3).unwrap();
    stage.install(&dst, &mode).unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"new");
}

#[tokio::test]
async fn streamed_write_returns_native_identity_for_the_committed_file() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("write-identity".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "committed.txt");

    let outcome = adapter
        .write_from_reader(
            &dst,
            Box::pin(std::io::Cursor::new(b"committed")),
            Some(9),
            ConflictResolution::Fail,
        )
        .await
        .expect("write");

    let committed_id = outcome
        .stable_id
        .expect("native local write returns the committed file identity");
    assert_eq!(adapter.get_stable_id(&dst).await.unwrap(), committed_id);
    assert!(outcome.etag.is_none());

    // The public name may be reused between installation and the relay's
    // best-effort timestamp update. Never stamp the replacement.
    let path = temp.path().join("committed.txt");
    std::fs::rename(&path, temp.path().join("held")).unwrap();
    std::fs::write(&path, b"different").unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    assert!(adapter
        .set_installed_file_mtime(&outcome.destination.unwrap(), std::time::UNIX_EPOCH)
        .await
        .is_err());
    assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
}

#[tokio::test]
async fn streamed_rename_returns_the_installed_destination_not_the_occupied_request() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("write-rename-destination".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let requested = file_ref(&backend_id, "report.txt");
    std::fs::write(temp.path().join("report.txt"), b"existing").expect("existing target");

    let outcome = adapter
        .write_from_reader(
            &requested,
            Box::pin(std::io::Cursor::new(b"committed")),
            None,
            ConflictResolution::Rename,
        )
        .await
        .expect("rename write");

    let destination = outcome.destination.expect("exact committed destination");
    assert_eq!(destination.display_path, "report (1).txt");
    assert_eq!(
        std::fs::read(temp.path().join("report.txt")).expect("existing target remains"),
        b"existing"
    );
    assert_eq!(
        std::fs::read(temp.path().join("report (1).txt")).expect("renamed result"),
        b"committed"
    );
    assert_eq!(
        outcome.stable_id,
        Some(adapter.get_stable_id(&destination).await.expect("exact ID"))
    );
}

#[tokio::test]
async fn truncated_range_stage_is_neither_reextended_nor_installed() {
    use iris_platform_integration::staging::{decode_path, OwnedStage};
    let root = TempDir::new().unwrap();
    let id = BackendId("range-size".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let dst = file_ref(&id, "final");
    let dir = decode_path(&adapter.range_staging_path(&dst, "a").unwrap()).unwrap();
    drop(OwnedStage::create(&dir, "binding", 4).unwrap());
    let session = adapter
        .open_range_write(&dst, 4, "a", "binding", None)
        .await
        .unwrap();
    std::fs::write(dir.join("data"), b"x").unwrap();
    let tail = ByteRange {
        offset: 3,
        length: None,
    };
    assert!(session
        .write_range(Box::pin(&b"y"[..]), tail)
        .await
        .is_err());
    assert_eq!(std::fs::read(dir.join("data")).unwrap(), b"x");
    assert!(session.complete(None).await.is_err());
    assert!(!root.path().join("final").exists());
}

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
    // The preceding failed open may still be shedding its advisory lock
    // (see the reopen retry below), so tolerate WouldBlock briefly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let session = loop {
        match adapter
            .open_range_write(&dst, 4, "a-1", "binding", None)
            .await
        {
            Ok(session) => break session,
            Err(BackendError::Internal(error))
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(error) => panic!("open failed: {error}"),
        }
    };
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
    struct Canceled;
    impl iris_core_domain::backend_adapter::CopyControl for Canceled {
        fn check_cancelled(&self) -> Result<(), BackendError> {
            Err(BackendError::Internal(Box::new(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            ))))
        }
    }
    assert!(
        matches!(session.complete(Some(std::sync::Arc::new(Canceled))).await,
        Err(BackendError::Internal(error)) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::Interrupted))
    );
    assert!(!root.path().join("final").exists());
    // Simulate a resumed installation interrupted before journal cleanup.
    std::fs::rename(dir.join("data"), root.path().join("final")).unwrap();
    assert!(adapter
        .open_range_write(&dst, 4, "a-1", "binding", None)
        .await
        .is_err());
    assert!(adapter
        .open_range_write(&dst, 4, "a-1", "binding", Some("[0,0]"))
        .await
        .is_err());
    // Advisory lock release is synchronous on every supported platform, but some
    // filesystems expose the unlocked state to another opener a moment late.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let session = loop {
        match adapter
            .open_range_write(&dst, 4, "a-1", "binding", Some(&identity))
            .await
        {
            Ok(session) => break session,
            Err(BackendError::Internal(error))
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(error) => panic!("reopen failed: {error}"),
        }
    };
    assert!(session.is_installed());
    let range = ByteRange {
        offset: 0,
        length: Some(4),
    };
    assert_eq!(session.read_range(range.clone()).await.unwrap(), b"data");
    assert_eq!(
        session
            .read_range(ByteRange {
                offset: 1,
                length: None,
            })
            .await
            .unwrap(),
        b"ata"
    );
    assert!(session
        .write_range(Box::pin(std::io::Cursor::new(b"oops".to_vec())), range)
        .await
        .is_err());
    // Replace after verified reads: completion must reopen and compare identity.
    std::fs::rename(root.path().join("final"), root.path().join("original")).unwrap();
    std::fs::write(root.path().join("final"), b"data").unwrap();
    assert!(session.complete(None).await.is_err());
    assert_eq!(std::fs::read(root.path().join("final")).unwrap(), b"data");
    // The completed session's lock release may reach another opener a moment
    // late, as above: retry within the same bound and fail if it never arrives.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match remove(&dir, "binding", 4) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the owner lock was never released"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(error) => panic!("remove failed: {error}"),
        }
    }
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
                        staging.complete(None).await,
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
async fn existing_targets_obey_conflicts_for_every_mutation() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Target {
        File,
        DanglingSymlink,
        Directory,
    }

    for target in [Target::File, Target::DanglingSymlink, Target::Directory] {
        if target == Target::DanglingSymlink && !cfg!(unix) {
            continue;
        }
        for mode in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
            ConflictResolution::Overwrite,
        ] {
            for operation in ["write", "stream", "clone-copy", "byte-copy", "move"] {
                // A native rename can replace a link entry without following it.
                if target == Target::DanglingSymlink
                    && matches!(mode, ConflictResolution::Overwrite)
                    && operation == "move"
                {
                    continue;
                }
                let temp = TempDir::new().expect("tempdir");
                let backend_id = BackendId("conflict-test".into());
                let mut adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
                adapter.can_clone = operation == "clone-copy";
                let src = file_ref(&backend_id, "src.txt");
                let dst = file_ref(&backend_id, "dst.txt");
                std::fs::write(temp.path().join("src.txt"), b"ours").expect("source");
                let dst_path = temp.path().join("dst.txt");
                match target {
                    Target::File => {
                        std::fs::write(&dst_path, b"theirs").expect("destination");
                    }
                    Target::DanglingSymlink => {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink("missing", &dst_path).expect("dangling link");
                    }
                    Target::Directory => {
                        std::fs::create_dir(&dst_path).expect("directory destination");
                    }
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
                match target {
                    Target::File => {
                        if renamed || overwritten {
                            result.expect("successful file mutation");
                            let output = if renamed {
                                temp.path().join("dst (1).txt")
                            } else {
                                dst_path.clone()
                            };
                            assert_eq!(std::fs::read(output).expect("output"), b"ours");
                        } else {
                            assert!(
                                matches!(result, Err(BackendError::Conflict { .. })),
                                "{operation} {mode:?} file: {result:?}"
                            );
                        }
                        if !overwritten {
                            assert_eq!(std::fs::read(&dst_path).expect("destination"), b"theirs");
                        }
                    }
                    Target::DanglingSymlink => {
                        if renamed {
                            result.expect("rename retries past dangling symlink");
                            assert_eq!(
                                std::fs::read(temp.path().join("dst (1).txt"))
                                    .expect("renamed output"),
                                b"ours"
                            );
                        } else {
                            assert!(
                                matches!(result, Err(BackendError::Conflict { .. })),
                                "{operation} {mode:?} dangling symlink: {result:?}"
                            );
                        }
                        assert_eq!(
                            std::fs::read_link(&dst_path).expect("link survives"),
                            Path::new("missing")
                        );
                        assert!(!temp.path().join("missing").exists());
                    }
                    Target::Directory => {
                        if renamed {
                            result.expect("rename retries past directory");
                            assert_eq!(
                                std::fs::read(temp.path().join("dst (1).txt"))
                                    .expect("renamed output"),
                                b"ours"
                            );
                        } else if overwritten {
                            assert!(
                                matches!(result, Err(BackendError::Internal(_))),
                                "{operation} overwrite onto directory must not replace it: {result:?}"
                            );
                        } else {
                            assert!(
                                matches!(result, Err(BackendError::Conflict { .. })),
                                "{operation} {mode:?} directory: {result:?}"
                            );
                        }
                        assert!(dst_path.is_dir(), "directory destination survives");
                    }
                }
                let move_succeeded = renamed || (target == Target::File && overwritten);
                assert_eq!(
                    temp.path().join("src.txt").exists(),
                    operation != "move" || !move_succeeded,
                    "source lifetime for {operation} {mode:?} {target:?}"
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
    for mode in [ConflictResolution::Fail, ConflictResolution::Overwrite] {
        let reader = CreatingReader {
            destination: temp.path().join("dst.txt"),
            read: false,
        };
        let result = adapter
            .write_from_reader(&dst, Box::pin(reader), Some(4), mode)
            .await;
        assert!(matches!(result, Err(BackendError::Conflict { .. })));
        assert_eq!(
            std::fs::read(temp.path().join("dst.txt")).expect("racer"),
            b"racer"
        );
        std::fs::remove_file(temp.path().join("dst.txt")).unwrap();
    }
    // A growing source can remain open indefinitely after its advertised end.
    let (mut producer, growing) = tokio::io::duplex(1);
    tokio::io::AsyncWriteExt::write_all(&mut producer, b"+")
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        adapter.write_from_reader(&dst, Box::pin(growing), Some(0), ConflictResolution::Rename),
    )
    .await
    .expect("must reject the surplus byte without waiting for EOF");
    assert!(result.is_err());
    assert!(adapter
        .write_from_reader(
            &dst,
            Box::pin(&b"short"[..]),
            Some(100),
            ConflictResolution::Rename
        )
        .await
        .is_err());
    assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 0);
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
async fn cancel_during_native_copy_keeps_the_previous_file_and_removes_staging() {
    struct CancelWhenStaged(std::path::PathBuf);
    impl iris_core_domain::backend_adapter::CopyControl for CancelWhenStaged {
        fn check_cancelled(&self) -> Result<(), BackendError> {
            if std::fs::read_dir(&self.0).unwrap().count() > 2 {
                return Err(BackendError::Internal(Box::new(std::io::Error::from(
                    std::io::ErrorKind::Interrupted,
                ))));
            }
            Ok(())
        }
    }
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("src"), b"new").unwrap();
    std::fs::write(dir.path().join("dst"), b"old").unwrap();
    let id = BackendId("native-copy".into());
    let adapter = LocalFsAdapter::new(dir.path().into(), id.clone());
    let result = adapter
        .copy_with_undo_guard(
            &file_ref(&id, "src"),
            &file_ref(&id, "dst"),
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
            Some(std::sync::Arc::new(CancelWhenStaged(dir.path().into()))),
        )
        .await;
    assert!(
        matches!(result, Err(BackendError::Internal(error)) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind()==std::io::ErrorKind::Interrupted))
    );
    assert_eq!(std::fs::read(dir.path().join("dst")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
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
    for adapter in [
        LocalFsAdapter::new(temp.path().into(), backend_id.clone()),
        LocalFsAdapter::nfs_mount(temp.path().into(), backend_id.clone()),
    ] {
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
