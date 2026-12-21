//! Transfer, staging and directory-safety behaviour.

use super::prelude::*;
use super::support::*;

#[tokio::test]
async fn upload_validates_source_before_opening_remote_destination() {
    let (session, server) = memory_sftp_session().await;
    server
        .files
        .lock()
        .await
        .insert("/existing".into(), b"keep me".to_vec());
    let temp = tempfile::tempdir().expect("tempdir");
    for source in [temp.path().join("missing"), temp.path().to_path_buf()] {
        pipelined_upload(
            Arc::clone(&session),
            &source,
            "/existing",
            DEFAULT_SFTP_PIPELINE_DEPTH,
        )
        .await
        .expect_err("missing or non-file source");
        assert_eq!(
            server.files.lock().await.get("/existing").unwrap(),
            b"keep me"
        );
        assert!(server.faults.lock().unwrap().opened.is_empty());
    }
    session.close_session().expect("close memory SFTP");
}

#[tokio::test]
async fn staged_transfers_preserve_existing_files_on_transfer_and_close_failure() {
    for upload in [true, false] {
        for close_failure in [false, true] {
            let (session, server) = memory_sftp_session().await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("destination");
            let payload = vec![42; SFTP_PIPELINE_CHUNK_BYTES + 1];
            let (local_data, remote_data) = if upload {
                (payload.as_slice(), b"existing".as_slice())
            } else {
                (b"existing".as_slice(), payload.as_slice())
            };
            tokio::fs::write(&local, local_data).await.unwrap();
            server
                .files
                .lock()
                .await
                .insert("/destination".into(), remote_data.to_vec());
            {
                let mut faults = server.faults.lock().unwrap();
                faults.fail_io = !close_failure;
                faults.fail_close_at = close_failure.then_some(1);
            }
            let result = if upload {
                pipelined_upload(Arc::clone(&session), &local, "/destination", 1).await
            } else {
                pipelined_download(
                    Arc::clone(&session),
                    "/destination",
                    &local,
                    payload.len() as u64,
                    1,
                )
                .await
            };
            let error = result.expect_err("injected transfer or close failure");
            assert!(
                error.contains(if close_failure {
                    "failed to close"
                } else {
                    "injected transfer failure"
                }),
                "{error}"
            );
            let files = server.files.lock().await;
            assert_eq!(files.len(), 1, "remote staging cleaned up");
            assert_eq!(files["/destination"], remote_data);
            assert_eq!(tokio::fs::read(&local).await.unwrap(), local_data);
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                1,
                "local staging cleaned up"
            );
            let faults = server.faults.lock().unwrap();
            assert!(faults.published.is_empty());
            if upload {
                assert_eq!(faults.removed, faults.opened);
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn downloads_preserve_destination_modes_and_keep_partial_content_private() {
    use std::os::unix::fs::PermissionsExt;

    for existing_mode in [None, Some(0o640), Some(0o751)] {
        let (session, server) = memory_sftp_session().await;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("destination");
        // Compare against ordinary creation without changing the process-wide
        // umask, which would race other tests. Run under umask 027 to also
        // distinguish the new-file result from tempfile's default 0600.
        let reference = temp.path().join("ordinary");
        std::fs::File::create(&reference).unwrap();
        let expected = existing_mode
            .unwrap_or_else(|| std::fs::metadata(&reference).unwrap().permissions().mode() & 0o777);
        if let Some(mode) = existing_mode {
            std::fs::write(&local, b"existing").unwrap();
            std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        server
            .files
            .lock()
            .await
            .insert("/source".into(), b"replacement".to_vec());
        server.faults.lock().unwrap().pause_io = true;
        let transfer = pipelined_download(Arc::clone(&session), "/source", &local, 11, 1);
        tokio::pin!(transfer);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut transfer => panic!("transfer unexpectedly finished: {result:?}"),
                _ = server.io_started.notified() => {}
            }
        })
        .await
        .expect("reach in-flight read");
        let staging = std::fs::read_dir(temp.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".iris-sftp-")
            })
            .expect("private staging file");
        assert_eq!(staging.metadata().unwrap().permissions().mode() & 0o077, 0);
        if existing_mode.is_some() {
            assert_eq!(std::fs::read(&local).unwrap(), b"existing");
            assert_eq!(
                std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
                expected
            );
        } else {
            assert!(!local.exists(), "partial file is not published");
        }
        server.faults.lock().unwrap().pause_io = false;
        server.io_resume.notify_one();
        transfer.await.expect("publish download");
        assert_eq!(std::fs::read(&local).unwrap(), b"replacement");
        assert_eq!(
            std::fs::metadata(&local).unwrap().permissions().mode() & 0o777,
            expected
        );
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            2,
            "staging and mode probe removed"
        );
    }
}

#[tokio::test]
async fn uploads_preserve_rwx_without_privilege_bits_and_keep_new_file_defaults() {
    // OPEN may ignore attributes or narrow them with the server's umask.
    for (existing, ignore_open_mode, umask) in [
        (Some(0o644), false, 0),
        (Some(0o644), true, 0),
        (Some(0o600), false, 0),
        (Some(0o600), true, 0),
        (Some(0o7751), false, 0o077),
        (Some(0), false, 0),
        (None, false, 0),
        (None, false, 0o027),
    ] {
        let server = MemorySftpServer::default();
        {
            let mut faults = server.faults.lock().unwrap();
            faults.ignore_open_mode = ignore_open_mode;
            faults.create_umask = umask;
            if let Some(mode) = existing {
                faults
                    .modes
                    .insert("/destination".into(), Some(0o100000 | mode));
            }
        }
        if existing.is_some() {
            server
                .files
                .lock()
                .await
                .insert("/destination".into(), b"keep".to_vec());
        }
        let (session, server) = memory_sftp_with_server(server).await;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("source");
        let payload = vec![42; SFTP_PIPELINE_CHUNK_BYTES * 3 + 17];
        tokio::fs::write(&local, &payload).await.unwrap();
        pipelined_upload(session, &local, "/destination", 3)
            .await
            .unwrap();
        let files = server.files.lock().await;
        assert_eq!(files.len(), 1, "no staging files left");
        assert_eq!(files["/destination"], payload);
        let faults = server.faults.lock().unwrap();
        let expected = existing.map_or(0o644 & !umask, |mode| mode & 0o777);
        assert_eq!(faults.modes["/destination"], Some(0o100000 | expected));
        assert_eq!(
            faults.written_modes,
            vec![Some(0o100600); 4],
            "every payload write must observe private staging"
        );
        assert_eq!(faults.closed_modes, [Some(0o100600)]);
        assert_eq!(faults.lstatted[0], "/destination");
        assert_eq!(
            faults.mode_changes,
            usize::from(ignore_open_mode || existing.is_none())
        );
        assert_eq!(
            faults.path_mode_changes,
            if expected == 0o600 {
                vec![]
            } else {
                vec![expected]
            },
            "final permissions restored only after successful CLOSE"
        );
    }
}

#[tokio::test]
async fn uploads_reject_unknown_symlink_and_non_regular_destinations_before_staging() {
    for (mode, denied) in [
        (None, false),
        (Some(0o600), false),    // mode without a type is not a regular file
        (Some(0o120777), false), // symlink, even if its referent might be regular
        (Some(0o040700), false), // directory
        (Some(0o010600), false), // FIFO
        (Some(0o100600), true),
    ] {
        let server = MemorySftpServer::default();
        server
            .files
            .lock()
            .await
            .insert("/destination".into(), b"keep".to_vec());
        {
            let mut faults = server.faults.lock().unwrap();
            faults.modes.insert("/destination".into(), mode);
            faults.fail_lstat = denied;
        }
        let (session, server) = memory_sftp_with_server(server).await;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("source");
        tokio::fs::write(&local, b"replacement").await.unwrap();
        let error = pipelined_upload(session, &local, "/destination", 1)
            .await
            .unwrap_err();
        assert!(
            error.contains(if denied {
                "failed to lstat"
            } else {
                "LSTAT must report a regular file and its mode"
            }),
            "{error}"
        );
        let files = server.files.lock().await;
        assert_eq!(files.len(), 1);
        assert_eq!(files["/destination"], b"keep");
        let faults = server.faults.lock().unwrap();
        assert_eq!(faults.lstatted, ["/destination"]);
        assert_eq!(faults.modes["/destination"], mode);
        assert!(
            faults.opened.is_empty() && faults.published.is_empty() && faults.removed.is_empty()
        );
    }
}

#[tokio::test]
async fn upload_mode_failures_retain_destination_and_clean_owned_staging() {
    for existing in [false, true] {
        for failure in [
            "fstat",
            "no-mode",
            "chmod-denied",
            "chmod-ignored",
            "mode-changed-during-write",
        ] {
            let server = MemorySftpServer::default();
            if existing {
                server
                    .files
                    .lock()
                    .await
                    .insert("/destination".into(), b"keep".to_vec());
            }
            {
                let mut faults = server.faults.lock().unwrap();
                if existing {
                    faults.modes.insert("/destination".into(), Some(0o100644));
                }
                faults.fail_fstat = failure == "fstat";
                faults.omit_fstat_mode = failure == "no-mode";
                faults.ignore_open_mode = failure.starts_with("chmod-");
                faults.fail_fsetstat = failure == "chmod-denied";
                faults.ignore_fsetstat = failure == "chmod-ignored";
                faults.broaden_mode_on_write = failure == "mode-changed-during-write";
            }
            let (session, server) = memory_sftp_with_server(server).await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("source");
            tokio::fs::write(&local, b"replacement").await.unwrap();
            let error = pipelined_upload(session, &local, "/destination", 1)
                .await
                .unwrap_err();
            assert!(error.contains("staging mode"), "{failure}: {error}");
            let files = server.files.lock().await;
            assert_eq!(
                files.len(),
                usize::from(existing),
                "{failure}: owned staging removed"
            );
            if existing {
                assert_eq!(files["/destination"], b"keep");
            }
            let faults = server.faults.lock().unwrap();
            if existing {
                assert_eq!(faults.modes["/destination"], Some(0o100644));
            }
            assert_eq!(faults.closes, 1);
            assert_eq!(faults.removed, faults.opened);
            assert_eq!(faults.removed.len(), 1);
            assert!(faults.published.is_empty());
            assert_eq!(
                faults.written_modes.len(),
                usize::from(failure == "mode-changed-during-write")
            );
        }
    }
}

#[tokio::test]
async fn upload_final_mode_and_close_failures_never_publish_and_reprivate_before_cleanup() {
    for existing in [false, true] {
        for failure in [
            "denied",
            "ignored",
            "wrong",
            "lost-reply",
            "lost-reply-cleanup",
            "verify",
            "close",
        ] {
            let server = MemorySftpServer::default();
            if existing {
                server
                    .files
                    .lock()
                    .await
                    .insert("/destination".into(), b"keep".to_vec());
                server
                    .faults
                    .lock()
                    .unwrap()
                    .modes
                    .insert("/destination".into(), Some(0o100644));
            }
            {
                let mut faults = server.faults.lock().unwrap();
                faults.final_mode_fault = Some(if failure == "lost-reply-cleanup" {
                    "lost-reply"
                } else {
                    failure
                });
                faults.fail_remove = failure == "lost-reply-cleanup";
                faults.fail_close_at = (failure == "close").then_some(1);
            }
            let (session, server) = memory_sftp_with_server(server).await;
            let temp = tempfile::tempdir().unwrap();
            let local = temp.path().join("source");
            tokio::fs::write(&local, b"replacement").await.unwrap();
            let error = pipelined_upload(session, &local, "/destination", 1)
                .await
                .unwrap_err();
            assert!(
                error.contains(if failure == "close" {
                    "failed to close"
                } else {
                    "staging mode"
                }),
                "{failure}: {error}"
            );
            let files = server.files.lock().await;
            assert_eq!(
                files.len(),
                usize::from(existing) + usize::from(failure == "lost-reply-cleanup"),
                "{failure}: only owned staging can remain"
            );
            if existing {
                assert_eq!(files["/destination"], b"keep");
            }
            let faults = server.faults.lock().unwrap();
            assert_eq!(faults.written_modes, [Some(0o100600)]);
            assert_eq!(faults.closed_modes, [Some(0o100600)]);
            assert!(faults.published.is_empty());
            assert_eq!(faults.removed, faults.opened);
            assert_eq!(faults.removed.len(), 1);
            if failure == "lost-reply-cleanup" {
                assert!(error.contains("failed to clean SFTP staging file"));
                assert_eq!(
                    faults.modes[&faults.opened[0]],
                    Some(0o100600),
                    "failed cleanup leaves re-privatized staging"
                );
            }
            assert_eq!(
                faults.path_mode_changes,
                if failure == "close" {
                    vec![0o600]
                } else {
                    vec![0o644, 0o600]
                }
            );
            if existing {
                assert_eq!(faults.modes["/destination"], Some(0o100644));
            }
        }
    }
}

#[tokio::test]
async fn upload_publication_and_cleanup_fail_safely_without_deleting_unowned_files() {
    for mode in ["rename", "cleanup", "collision", "no-posix"] {
        let server = MemorySftpServer::default();
        {
            let mut faults = server.faults.lock().unwrap();
            faults.fail_publish = mode == "rename" || mode == "cleanup";
            faults.fail_remove = mode == "cleanup";
            faults.occupy_staging = mode == "collision";
            faults.no_posix_rename = mode == "no-posix";
        }
        let (session, server) = memory_sftp_with_server(server).await;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("source");
        tokio::fs::write(&local, b"replacement").await.unwrap();
        server
            .files
            .lock()
            .await
            .insert("/existing".into(), b"keep".to_vec());
        let error = pipelined_upload(Arc::clone(&session), &local, "/existing", 1)
            .await
            .expect_err("publication must fail safely");
        {
            let files = server.files.lock().await;
            assert_eq!(files["/existing"], b"keep");
            let faults = server.faults.lock().unwrap();
            assert!(faults.published.is_empty());
            assert!(!faults.removed.iter().any(|path| path == "/existing"));
            if mode == "collision" {
                assert!(
                    faults.removed.is_empty(),
                    "exclusive OPEN did not establish ownership"
                );
                assert_eq!(files[&faults.opened[0]], b"not owned by Iris");
            } else if mode == "cleanup" {
                assert!(
                    error.contains("failed to clean SFTP staging file"),
                    "{error}"
                );
                assert_eq!(files.len(), 2, "unreachable staging cleanup is reported");
                assert_eq!(faults.modes[&faults.opened[0]], Some(0o100600));
            } else {
                assert_eq!(files.len(), 1);
                assert!(
                    error.contains("publication outcome may be uncertain"),
                    "{error}"
                );
                assert!(
                    error.contains(if mode == "no-posix" {
                        "server did not advertise POSIX rename"
                    } else {
                        "server-advertised POSIX rename was attempted"
                    }),
                    "{error}"
                );
            }
        }
        if mode == "no-posix" {
            pipelined_upload(Arc::clone(&session), &local, "/new", 1)
                .await
                .expect("standard rename can install a new file");
            assert_eq!(server.files.lock().await["/new"], b"replacement");
        }
    }
}

#[tokio::test]
async fn cancellation_during_transfer_preserves_destination_and_cleans_staging() {
    for upload in [true, false] {
        let (session, server) = memory_sftp_session().await;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("destination");
        tokio::fs::write(&local, b"local data").await.unwrap();
        server
            .files
            .lock()
            .await
            .insert("/destination".into(), b"remote data".to_vec());
        server.faults.lock().unwrap().pause_io = true;
        {
            let transfer = async {
                if upload {
                    pipelined_upload(Arc::clone(&session), &local, "/destination", 1).await
                } else {
                    pipelined_download(Arc::clone(&session), "/destination", &local, 11, 1).await
                }
            };
            tokio::pin!(transfer);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut transfer => panic!("transfer unexpectedly finished: {result:?}"),
                    _ = server.io_started.notified() => {}
                }
            })
            .await
            .expect("reach in-flight request");
            // Dropping this future cancels it, rather than allowing a detached
            // worker to finish the payload and replace the destination.
        }
        server.faults.lock().unwrap().pause_io = false;
        server.io_resume.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let clean = if upload {
                    server.files.lock().await.len() == 1
                } else {
                    std::fs::read_dir(temp.path()).unwrap().count() == 1
                };
                if clean {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("best-effort cancellation cleanup");
        assert_eq!(server.files.lock().await["/destination"], b"remote data");
        assert_eq!(tokio::fs::read(&local).await.unwrap(), b"local data");
        assert!(server.faults.lock().unwrap().published.is_empty());
    }
}

#[tokio::test]
async fn recursive_transfers_stage_siblings_and_publish_individual_files() {
    let (session, server) = memory_sftp_session().await;
    let control = memory_control_session(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    tokio::fs::create_dir_all(source.join("nested/deeper"))
        .await
        .unwrap();
    tokio::fs::write(source.join("nested/deeper/payload"), b"new data")
        .await
        .unwrap();
    tokio::fs::write(source.join("empty"), []).await.unwrap();
    server
        .files
        .lock()
        .await
        .insert("/tree/nested/deeper/payload".into(), b"old remote".to_vec());
    upload_directory_tree(
        &control,
        Arc::clone(&session),
        1,
        &source,
        "/tree",
        &mut RemoteDirCreateCache::default(),
    )
    .await
    .unwrap();
    {
        let files = server.files.lock().await;
        assert_eq!(files.len(), 2);
        assert_eq!(files["/tree/nested/deeper/payload"], b"new data");
        assert!(files["/tree/empty"].is_empty());
        let faults = server.faults.lock().unwrap();
        assert!(faults
            .opened
            .iter()
            .any(|path| path.starts_with("/tree/nested/deeper/.iris-sftp-")));
    }
    tokio::fs::create_dir_all(destination.join("nested/deeper"))
        .await
        .unwrap();
    tokio::fs::write(destination.join("nested/deeper/payload"), b"old local")
        .await
        .unwrap();
    download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(destination.join("nested/deeper/payload"))
            .await
            .unwrap(),
        b"new data"
    );
    assert!(tokio::fs::read(destination.join("empty"))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        std::fs::read_dir(destination.join("nested/deeper"))
            .unwrap()
            .count(),
        1
    );
    control.close().await.unwrap();
    session.close_session().unwrap();
}

#[tokio::test]
async fn recursive_upload_does_not_follow_symlinked_directories() {
    let (session, server) = memory_sftp_session().await;
    let control = memory_control_session(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    tokio::fs::create_dir_all(source.join("nested"))
        .await
        .unwrap();
    tokio::fs::write(source.join("nested/payload"), b"data")
        .await
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source, source.join("nested/loop")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&source, source.join("nested/loop")).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        upload_directory_tree(
            &control,
            Arc::clone(&session),
            1,
            &source,
            "/tree",
            &mut RemoteDirCreateCache::default(),
        ),
    )
    .await
    .expect("a symlink cycle must not recurse forever");
    assert!(
        result.is_err(),
        "a symlinked directory is not uploaded recursively: {result:?}"
    );
    control.close().await.unwrap();
    session.close_session().unwrap();
}

#[test]
fn download_entry_name_accepts_only_single_safe_components() {
    for valid in [
        "photo.jpg",
        "RAW_001.CR3",
        ".hidden",
        "album 2024",
        "\u{00e9}t\u{00e9}.pdf",
    ] {
        assert!(
            validate_download_entry_name(valid).is_ok(),
            "must accept {valid:?}"
        );
        assert!(
            validate_download_entry_name_on(valid, false).is_ok(),
            "must accept {valid:?} under Unix semantics"
        );
        assert!(
            validate_download_entry_name_on(valid, true).is_ok(),
            "must accept {valid:?} under Windows semantics"
        );
    }
    // `"..."` is a distinct Unix name but Win32 trims trailing dots.
    assert!(
        validate_download_entry_name_on("...", false).is_ok(),
        "must preserve \"...\" under Unix semantics"
    );
    assert!(
        validate_download_entry_name_on("...", true).is_err(),
        "must reject \"...\" under Windows semantics"
    );
    assert_eq!(
        validate_download_entry_name("...").is_ok(),
        !cfg!(windows),
        "\"...\" follows host Windows semantics"
    );
    // Unix-style traversal, separators, aliases, and NUL.
    for invalid in [
        "",
        ".",
        "..",
        "../escape",
        "nested/escape",
        "/absolute",
        "\0evil",
        "evil\0",
    ] {
        assert!(
            validate_download_entry_name(invalid).is_err(),
            "must reject Unix-style traversal {invalid:?}"
        );
    }
    // Colon and backslash are ordinary Unix filename characters, but
    // Windows treats them as drive/ADS syntax or path separators.
    for valid_unix in ["holiday:2024.jpg", "back\\cover.jpg"] {
        assert!(
            validate_download_entry_name_on(valid_unix, false).is_ok(),
            "must preserve Unix component {valid_unix:?}"
        );
        assert!(
            validate_download_entry_name_on(valid_unix, true).is_err(),
            "must reject Windows component {valid_unix:?}"
        );
        assert_eq!(
            validate_download_entry_name(valid_unix).is_err(),
            cfg!(windows),
            "host semantics for {valid_unix:?}"
        );
    }
    for invalid_windows in [
        "..\\outside",
        "nested\\escape",
        "\\server\\share",
        "C:evil",
        "C:\\Windows\\evil",
        "C:/evil",
        "file:stream",
    ] {
        assert!(
            validate_download_entry_name_on(invalid_windows, true).is_err(),
            "must reject Windows-style name {invalid_windows:?}"
        );
    }
    // Replacement characters are ambiguous after russh-sftp lossy decoding,
    // so transfer paths cannot reliably address them on any host.
    for invalid in ["bad\u{FFFD}name", "\u{FFFD}"] {
        assert!(
            validate_download_entry_name(invalid).is_err(),
            "must reject replacement character name {invalid:?}"
        );
        assert!(
            validate_download_entry_name_on(invalid, false).is_err(),
            "must reject replacement character name {invalid:?} under Unix semantics"
        );
        assert!(
            validate_download_entry_name_on(invalid, true).is_err(),
            "must reject replacement character name {invalid:?} under Windows semantics"
        );
    }
}

#[test]
fn download_entry_name_rejects_windows_trimmed_suffixes() {
    // Win32 trims trailing dots/spaces, so `".. "` aliases `".."`.
    for trimmed in [".. ", ". ", "...", "photo.", "photo ", "trailing. "] {
        assert!(
            validate_download_entry_name_on(trimmed, true).is_err(),
            "must reject Windows-trimmed name {trimmed:?} under Windows semantics"
        );
    }
    // Unix preserves those distinct names.
    for preserved in [".. ", ". ", "...", "photo.", "photo ", "trailing. "] {
        assert!(
            validate_download_entry_name_on(preserved, false).is_ok(),
            "must preserve {preserved:?} under Unix semantics"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn download_directory_tree_preserves_unix_filename_punctuation() {
    let server = MemorySftpServer::default();
    let entries = [
        ("holiday:2024.jpg", b"colon name".as_slice()),
        ("back\\cover.jpg", b"backslash name".as_slice()),
    ];
    {
        let mut files = server.files.lock().await;
        for (name, contents) in entries {
            files.insert(format!("/tree/{name}"), contents.to_vec());
        }
    }
    let (session, server) = memory_sftp_with_server(server).await;
    let control = memory_control_session(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("destination");
    download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
        .await
        .expect("safe Unix filename punctuation must download");
    for (name, expected) in entries {
        assert_eq!(
            tokio::fs::read(destination.join(name)).await.unwrap(),
            expected,
            "downloaded Unix entry {name:?}"
        );
    }
    control.close().await.unwrap();
    session.close_session().unwrap();
}

#[tokio::test]
async fn download_directory_tree_rejects_malicious_listing_without_touching_outside() {
    // A Unix traversal name must fail before any local write. Windows-only
    // separators and drive syntax are included on Windows; the validator's
    // platform-semantics unit test covers them on every host.
    let mut malicious_names = vec!["../outside"];
    if cfg!(windows) {
        malicious_names.extend(["..\\outside", "C:evil"]);
    }
    for malicious in malicious_names {
        let server = MemorySftpServer::default();
        server
            .files
            .lock()
            .await
            .insert("/tree/good".into(), b"good".to_vec());
        server
            .faults
            .lock()
            .unwrap()
            .injected_names
            .push(malicious.into());
        let (session, server) = memory_sftp_with_server(server).await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        let outside = temp.path().join("outside");
        tokio::fs::write(&outside, b"sentinel").await.unwrap();
        let error =
            download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
                .await
                .expect_err("malicious listing must fail closed");
        assert!(
            error.contains("refusing unsafe remote directory entry"),
            "clear transfer error, got: {error}"
        );
        assert!(
            error.contains(&format!("{malicious:?}")),
            "error names the offending entry, got: {error}"
        );
        assert_eq!(
            tokio::fs::read(&outside).await.unwrap(),
            b"sentinel",
            "sibling/outside file must be untouched for {malicious:?}"
        );
        let child_names = std::fs::read_dir(&destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(
            !child_names
                .iter()
                .any(|name| name.to_string_lossy() == malicious),
            "malicious name must not materialize under the destination: {malicious:?}"
        );
        control.close().await.unwrap();
        session.close_session().unwrap();
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn download_directory_tree_rejects_top_level_local_symlink_before_writing() {
    let server = MemorySftpServer::default();
    server
        .files
        .lock()
        .await
        .insert("/tree/payload".into(), b"remote payload".to_vec());
    let (session, server) = memory_sftp_with_server(server).await;
    let control = memory_control_session(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, b"keep me").unwrap();
    let destination = temp.path().join("destination");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &destination).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside, &destination).unwrap();

    let error = download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
        .await
        .expect_err("top-level symlink must be rejected without following it");
    assert!(
        error.contains("without following symlinks")
            || error.contains("failed to create directory"),
        "expected the top-level link to be refused before remote traversal: {error}"
    );
    assert_eq!(tokio::fs::read(&sentinel).await.unwrap(), b"keep me");
    assert!(!outside.join("payload").exists());
    assert!(std::fs::symlink_metadata(&destination)
        .unwrap()
        .file_type()
        .is_symlink());

    control.close().await.unwrap();
    session.close_session().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn download_directory_tree_refuses_preexisting_local_symlink_escape() {
    let server = MemorySftpServer::default();
    server
        .files
        .lock()
        .await
        .insert("/tree/sub/payload".into(), b"remote".to_vec());
    let (session, server) = memory_sftp_with_server(server).await;
    let control = memory_control_session(&server).await;
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("destination");
    std::fs::create_dir_all(&destination).unwrap();
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, b"sentinel").unwrap();
    let mut outside_target = outside.as_os_str().to_os_string();
    outside_target.push("/");
    std::os::unix::fs::symlink(outside_target, destination.join("sub")).unwrap();
    let error = download_directory_tree(&control, Arc::clone(&session), 1, "/tree", &destination)
        .await
        .expect_err("pre-existing symlink must fail closed");
    assert!(
        error.contains("symlink"),
        "must refuse symlink descent, got: {error}"
    );
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"sentinel",
        "outside sentinel must be untouched"
    );
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        1,
        "outside must gain no payload"
    );
    assert!(
        std::fs::symlink_metadata(destination.join("sub"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "pre-existing symlink must remain a symlink"
    );
    control.close().await.unwrap();
    session.close_session().unwrap();
}

#[cfg(unix)]
#[test]
fn child_directory_open_rejects_symlink_swap_before_open() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("destination");
    std::fs::create_dir_all(&destination).unwrap();
    let parent = cap_std::fs::Dir::open_ambient_dir(&destination, cap_std::ambient_authority())
        .expect("open destination root");
    let other = destination.join("other");
    std::fs::create_dir(&other).unwrap();
    let sentinel = other.join("payload");
    std::fs::write(&sentinel, b"existing sibling data").unwrap();
    let renamed = destination.join("sub-renamed");

    std::fs::create_dir(destination.join("sub")).unwrap();
    std::fs::rename(destination.join("sub"), &renamed).unwrap();
    std::os::unix::fs::symlink("other", destination.join("sub")).unwrap();
    let error = open_cap_directory_nofollow(&parent, "sub")
        .expect_err("a replacement symlink must not redirect the child open");
    assert!(error.contains("without following symlinks"));
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"existing sibling data");
    assert!(renamed.is_dir(), "the created directory remains intact");
    assert!(
        std::fs::symlink_metadata(destination.join("sub"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "the replacement symlink must remain untouched"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn download_through_retained_dir_handle_survives_path_swap() {
    let server = MemorySftpServer::default();
    server
        .files
        .lock()
        .await
        .insert("/tree/sub/payload".into(), b"retained".to_vec());
    let (session, _server) = memory_sftp_with_server(server).await;
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("destination");
    std::fs::create_dir_all(&destination).unwrap();
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, b"sentinel").unwrap();
    let root = cap_std::fs::Dir::open_ambient_dir(&destination, cap_std::ambient_authority())
        .expect("open destination root");
    let retained = open_cap_child_dir(&root, "sub").expect("open child dir");
    // Deterministic in-root swap: the retained handle continues to refer
    // to the original directory, not the symlink planted at its old name.
    // This verifies identity binding, not confinement against an actor
    // moving the directory outside the selected root.
    let renamed = destination.join("sub-renamed");
    std::fs::rename(destination.join("sub"), &renamed).unwrap();
    std::os::unix::fs::symlink(&outside, destination.join("sub")).unwrap();
    pipelined_download_to_dir(
        Arc::clone(&session),
        "/tree/sub/payload",
        &retained,
        OsStr::new("payload"),
        8,
        1,
    )
    .await
    .expect("retained handle download");
    assert_eq!(
        std::fs::read(renamed.join("payload")).unwrap(),
        b"retained",
        "data must land in the renamed original directory"
    );
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"sentinel",
        "outside sentinel must be untouched"
    );
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        1,
        "outside must gain no payload"
    );
    assert!(
        std::fs::symlink_metadata(destination.join("sub"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "planted symlink must remain unreplaced"
    );
    session.close_session().unwrap();
}

#[tokio::test]
async fn pipelined_transfer_round_trips_multiple_windows_and_short_reads() {
    let (session, server) = memory_sftp_session().await;
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("destination.bin");
    let payload_len = SFTP_PIPELINE_CHUNK_BYTES * (DEFAULT_SFTP_PIPELINE_DEPTH + 2) + 17_321;
    let payload = (0..payload_len)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    tokio::fs::write(&source, &payload)
        .await
        .expect("write source");

    server
        .files
        .lock()
        .await
        .insert("/roundtrip.bin".into(), b"old remote".to_vec());
    tokio::fs::write(&destination, b"old local").await.unwrap();
    pipelined_upload(
        Arc::clone(&session),
        &source,
        "/roundtrip.bin",
        DEFAULT_SFTP_PIPELINE_DEPTH,
    )
    .await
    .expect("pipelined upload");
    assert_eq!(
        server.files.lock().await.get("/roundtrip.bin").cloned(),
        Some(payload.clone())
    );

    pipelined_download(
        Arc::clone(&session),
        "/roundtrip.bin",
        &destination,
        payload.len() as u64,
        DEFAULT_SFTP_PIPELINE_DEPTH,
    )
    .await
    .expect("pipelined download");
    assert_eq!(
        tokio::fs::read(destination)
            .await
            .expect("read destination"),
        payload
    );
    session.close_session().expect("close memory SFTP");
}
