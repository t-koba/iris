use super::*;

#[tokio::test]
async fn cancel_drops_a_pending_recursive_directory_page() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("sftp:synthetic-cancel-listing".into());
    let root_stable_id = StableId("sftp-root".into());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let listing = Arc::new(SyntheticListState {
        release_second_page: std::sync::Mutex::new(Some(release_rx)),
        ..SyntheticListState::default()
    });
    let adapter = Arc::new(SyntheticSource {
        sftp_copy_tree: true,
        delayed_listing: Some(Arc::clone(&listing)),
        ..SyntheticSource::default()
    });
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Synthetic delayed SFTP listing".into(),
        root_stable_id.clone(),
        VolumeKind::OtherNetwork,
        adapter,
    );
    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id,
            stable_id: root_stable_id,
        },
        parent_stable_id: None,
        display_path: location.path,
    };
    let destination = temp.path().join("copy");
    let job_id = JobId(9_100_080);
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);

    let mut pending = tokio::spawn(Arc::clone(&runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem::new(source, destination.to_string_lossy().into_owned()),
        false,
        ConflictResolution::Overwrite,
        0,
    ));
    tokio::time::timeout(
        StdDuration::from_secs(10),
        listing.second_page_started.notified(),
    )
    .await
    .expect("recursive listing reached the delayed second page");

    runtime.cancel_job(&job_id);
    let completion = tokio::time::timeout(StdDuration::from_secs(2), &mut pending).await;
    let _ = release_tx.send(());
    let result = match completion {
        Ok(result) => result.expect("transfer task did not panic"),
        Err(_) => {
            let _ = tokio::time::timeout(StdDuration::from_secs(2), &mut pending).await;
            panic!("canceled transfer waited for the delayed directory page");
        }
    };
    let failure = result.expect_err("canceled folder listing must not start the copy");
    assert!(matches!(failure, TransferFailure::Canceled(_)));
    assert!(failure.message().contains("transfer canceled"));
    assert_eq!(
        listing.page_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "cancellation must not request the remaining page"
    );
    assert!(!destination.exists());
    runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn ordinary_server_side_copy_cancellation_stops_after_delayed_part() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("s3:synthetic-copy".into());
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let copy_state = Arc::new(SyntheticCopyState {
        release_part: std::sync::Mutex::new(Some(release_rx)),
        ..SyntheticCopyState::default()
    });
    let adapter = Arc::new(SyntheticSource {
        can_server_side_copy: true,
        copy_state: Some(Arc::clone(&copy_state)),
        ..SyntheticSource::default()
    });
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Synthetic S3 copy".into(),
        StableId("root".into()),
        VolumeKind::OtherNetwork,
        adapter.clone(),
    );
    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id,
            stable_id: StableId("source.bin".into()),
        },
        parent_stable_id: None,
        display_path: Path::new(&location.path)
            .join("source.bin")
            .to_string_lossy()
            .into_owned(),
    };
    let destination_path = Path::new(&location.path)
        .join("destination.bin")
        .to_string_lossy()
        .into_owned();
    let job_id = JobId(9_100_060);
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);

    let pending = tokio::spawn(Arc::clone(&runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            replay_source: None,
            source,
            destination_path,
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Overwrite,
        0,
    ));
    tokio::time::timeout(
        StdDuration::from_secs(10),
        copy_state.part_started.notified(),
    )
    .await
    .unwrap();
    assert_eq!(
        copy_state
            .part_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    runtime.cancel_job(&job_id);
    release_tx.send(()).expect("delayed part must settle");
    let failure = tokio::time::timeout(StdDuration::from_secs(10), pending)
        .await
        .unwrap()
        .unwrap()
        .expect_err("canceled server copy must not complete");
    assert!(matches!(
        failure,
        TransferFailure::Canceled(TransferWriteOutcome::MayHaveWritten)
    ));
    assert_eq!(
        copy_state
            .later_parts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        copy_state
            .completions
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        copy_state.aborts.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(adapter.deleted.lock().unwrap().is_empty());
    runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn read_only_sftp_source_copies_out_but_refuses_moves() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("sftp:synthetic".into());
    let root = virtual_root_path(&backend_id);
    let root_stable_id = StableId("sftp-root".into());
    let adapter = Arc::new(SyntheticSource {
        sftp_copy_tree: true,
        ..SyntheticSource::default()
    });
    runtime
        .registry
        .lock()
        .unwrap()
        .register(backend_id.clone(), adapter.clone());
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
            display_name: "Read-only SFTP test source".into(),
            root_stable_id: root_stable_id.clone(),
        });

    let snapshot_entries = [
        iris_catalog::repository::CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "file".into(),
            display_path: root.join("source.bin").to_string_lossy().into_owned(),
            name: "source.bin".into(),
            is_dir: false,
            is_type_known: true,
            metadata_level: iris_core_domain::types::metadata::MetadataLevel::L1,
            size: Some(READ_ONLY_BYTES.len() as u64),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        },
        iris_catalog::repository::CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "folder:source".into(),
            display_path: root.join("source-folder").to_string_lossy().into_owned(),
            name: "source-folder".into(),
            is_dir: true,
            is_type_known: true,
            metadata_level: iris_core_domain::types::metadata::MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        },
    ];
    {
        let mut catalog = runtime.catalog.lock().unwrap();
        let generation = catalog
            .begin_snapshot_generation(&backend_id.0, &root_stable_id.0)
            .expect("begin exact SFTP parent snapshot");
        catalog
            .append_snapshot_entries(
                &backend_id.0,
                &root_stable_id.0,
                generation,
                &snapshot_entries,
            )
            .expect("write exact SFTP parent snapshot");
        catalog
            .complete_snapshot_generation(&backend_id.0, &root_stable_id.0, generation)
            .expect("complete exact SFTP parent snapshot");
    }

    let apply = |job, name: &str, stable_id: &str, destination: &Path, is_move| {
        Arc::clone(&runtime).apply_pending_item(
            JobId(job),
            0,
            PendingFileItem {
                replay_source: None,
                source: ObjectRef {
                    key: ObjectKey {
                        backend_id: backend_id.clone(),
                        stable_id: StableId(stable_id.into()),
                    },
                    display_path: root.join(name).to_string_lossy().into_owned(),
                    parent_stable_id: Some(root_stable_id.clone()),
                    context: None,
                    local_path_is_lossy: false,
                },
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: true,
            },
            is_move,
            ConflictResolution::Overwrite,
            0,
        )
    };
    let cross_backend_move_unsupported = TransferFailure::Error(
        runtime
            .backend_error_guidance()
            .cross_backend_move_unsupported
            .clone(),
    );
    let file = temp.path().join("target.bin");
    let original = b"\x80\x00original\xfe";
    std::fs::write(&file, original).unwrap();
    let error = apply(1, "source.bin", "file", &file, true)
        .await
        .expect_err("source cannot be permanently deleted");
    assert_eq!(std::fs::read(&file).unwrap(), original);
    assert_eq!(error, cross_backend_move_unsupported);

    let folder = temp.path().join("target-folder");
    let error = apply(2, "source-folder", "folder:source", &folder, true)
        .await
        .expect_err("source folder cannot be permanently deleted");
    assert!(!folder.exists());
    assert_eq!(error, cross_backend_move_unsupported);

    apply(3, "source.bin", "file", &file, false)
        .await
        .expect("copy does not require source deletion");
    assert_eq!(std::fs::read(&file).unwrap(), READ_ONLY_BYTES);

    let tree = temp.path().join("tree-copy");
    apply(4, "", "sftp-root", &tree, false)
        .await
        .expect("known SFTP directory trees copy out recursively");
    assert_eq!(
        std::fs::read(tree.join("source.bin")).unwrap(),
        READ_ONLY_BYTES
    );
    assert_eq!(
        std::fs::read(tree.join("source-folder/nested.bin")).unwrap(),
        READ_ONLY_BYTES
    );
    assert_eq!(
        adapter.read_calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "copy-out reads known files while refused Moves do not"
    );
}

#[tokio::test]
async fn versioned_move_requires_pin_before_copy_and_verifies_before_exact_removal() {
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("test-versioned".into());
    let root = virtual_root_path(&backend_id);
    let adapter = Arc::new(SyntheticSource {
        can_pin_move_source: true,
        ..SyntheticSource::default()
    });
    runtime
        .registry
        .lock()
        .unwrap()
        .register(backend_id.clone(), adapter.clone());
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
            display_name: "Versioned fixture".into(),
            root_stable_id: StableId("root".into()),
        });
    let dest = temp.path().join("destination.bin");
    std::fs::write(&dest, b"original destination").unwrap();
    let apply = |job, name: &str, destination: &Path| {
        Arc::clone(&runtime).apply_pending_item(
            JobId(job),
            0,
            PendingFileItem {
                replay_source: None,
                source: ObjectRef {
                    key: ObjectKey {
                        backend_id: backend_id.clone(),
                        stable_id: StableId(name.into()),
                    },
                    display_path: root.join(name).to_string_lossy().into_owned(),
                    parent_stable_id: Some(StableId("root".into())),
                    context: None,
                    local_path_is_lossy: false,
                },
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: true,
            },
            true,
            ConflictResolution::Overwrite,
            0,
        )
    };
    assert!(apply(1, "source.bin", &dest).await.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"original destination");
    assert!(adapter.deleted.lock().unwrap().is_empty());
    adapter.has_version.store(true, Ordering::Relaxed);
    let folder = temp.path().join("destination-folder");
    assert!(apply(2, "photos", &folder).await.is_err());
    assert!(!folder.exists());
    assert_eq!(adapter.pinned_reads.load(Ordering::Relaxed), 0);
    let outcome = apply(3, "source.bin", &dest).await.unwrap();
    assert!(outcome.applied);
    assert!(
        !outcome.undoable,
        "path-only Undo cannot restore a version deletion"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), READ_ONLY_BYTES);
    assert_eq!(
        *adapter.deleted.lock().unwrap(),
        ["source.bin".to_owned()].into()
    );
}

#[tokio::test]
async fn smb_directory_copy_remains_available_but_untagged_move_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("smb:synthetic".into());
    let source = Arc::new(SyntheticSource::with_permanent_delete());
    let deleted = Arc::clone(&source.deleted);
    let stat_calls = Arc::clone(&source.stat_calls);
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Synthetic SMB".into(),
        StableId("smb-root".into()),
        VolumeKind::OtherNetwork,
        source,
    );
    let guidance = runtime.backend_error_guidance();
    let entries = runtime
        .read_directory_entries(&location.path, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    let photos = entries[0].object_ref.clone();
    assert_eq!(photos.key.stable_id.0, "photos");
    assert_eq!(photos.display_path.rsplit('/').next(), Some("photos"));

    // The exact parent listing is authoritative even though the entry's ID and path
    // contain no folder marker. A restored reference without that snapshot uses stat.
    stat_calls.store(0, std::sync::atomic::Ordering::SeqCst);
    assert!(runtime.is_directory_object(&photos).await.unwrap());
    assert_eq!(
        stat_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "listed SMB type should come from the exact parent snapshot"
    );
    let restored = ObjectRef {
        parent_stable_id: None,
        ..photos.clone()
    };
    assert!(runtime.is_directory_object(&restored).await.unwrap());
    assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    let copied = temp.path().join("copied");
    Arc::clone(&runtime)
        .apply_pending_item(
            JobId(9_100_001),
            0,
            PendingFileItem::new(photos.clone(), copied.to_string_lossy().into_owned()),
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .expect("SMB directory copy should recurse");
    assert_eq!(
        std::fs::read(copied.join("nested.bin")).unwrap(),
        READ_ONLY_BYTES
    );

    let moved = temp.path().join("moved");
    let error = Arc::clone(&runtime)
        .apply_pending_item(
            JobId(9_100_002),
            0,
            PendingFileItem::new(photos, moved.to_string_lossy().into_owned()),
            true,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .expect_err("untagged SMB sources cannot be deleted safely after copy");
    assert_eq!(
        error,
        TransferFailure::Error(guidance.cross_backend_move_unsupported.clone())
    );
    assert!(
        !moved.exists(),
        "refused move must not copy the destination"
    );
    assert!(deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_sftp_directory_link_cannot_enter_copy_recursion() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("sftp:synthetic".into());
    let source = Arc::new(SyntheticSource {
        sftp_unknown_directory_link: true,
        ..SyntheticSource::default()
    });
    let stat_calls = Arc::clone(&source.stat_calls);
    let read_calls = Arc::clone(&source.read_calls);
    let location = runtime.register_remote_backend(
        backend_id,
        "Synthetic SFTP".into(),
        StableId("sftp-root".into()),
        VolumeKind::OtherNetwork,
        source,
    );
    let guidance = runtime.backend_error_guidance();
    let entries = runtime
        .read_directory_entries(&location.path, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_dir);
    assert!(!entries[0].is_type_known);
    stat_calls.store(0, std::sync::atomic::Ordering::SeqCst);

    let destination = temp.path().join("copy");
    let error = Arc::clone(&runtime)
        .apply_pending_item(
            JobId(9_100_003),
            0,
            PendingFileItem::new(
                entries[0].object_ref.clone(),
                destination.to_string_lossy().into_owned(),
            ),
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .expect_err("unknown SFTP type must not be copied or recursively traversed");
    assert!(error.message().contains("object type is unknown"));
    assert!(!destination.exists());
    assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(read_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unknown_metadata_is_not_classified_as_a_regular_file_or_directory() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("test-unknown-type".into());
    let source = Arc::new(SyntheticSource {
        unknown_metadata: true,
        ..SyntheticSource::default()
    });
    let stat_calls = Arc::clone(&source.stat_calls);
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Unknown type fixture".into(),
        StableId("root".into()),
        VolumeKind::OtherNetwork,
        source,
    );
    let object = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id,
            stable_id: StableId("unknown".into()),
        },
        parent_stable_id: None,
        display_path: Path::new(&location.path)
            .join("unknown")
            .to_string_lossy()
            .into_owned(),
    };
    let error = runtime
        .is_directory_object(&object)
        .await
        .expect_err("unknown metadata cannot authorize file or directory transfers");
    assert!(error.contains("object type is unknown"));
    assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn s3_root_and_common_prefix_classify_without_stat_or_parent_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let backend_id = BackendId("s3:synthetic".into());
    let source = Arc::new(SyntheticSource::default());
    let stat_calls = Arc::clone(&source.stat_calls);
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Synthetic S3".into(),
        StableId("s3-root".into()),
        VolumeKind::OtherNetwork,
        source,
    );
    let root = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("s3-root".into()),
        },
        parent_stable_id: None,
        display_path: location.path.clone(),
    };
    let photos = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("photos/".into()),
        },
        parent_stable_id: Some(StableId("s3-root".into())),
        display_path: format!("{}/photos/", location.path.trim_end_matches('/')),
    };
    let file = ObjectRef {
        key: ObjectKey {
            stable_id: StableId("photo.jpg".into()),
            ..photos.key.clone()
        },
        parent_stable_id: Some(StableId("s3-root".into())),
        display_path: format!("{}/photo.jpg", location.path.trim_end_matches('/')),
        ..photos.clone()
    };
    assert!(runtime.is_directory_object(&root).await.unwrap());
    assert!(runtime.is_directory_object(&photos).await.unwrap());
    assert!(!runtime.is_directory_object(&file).await.unwrap());
    assert_eq!(
        stat_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "S3 roots and virtual prefixes must not issue HEAD requests"
    );
}
