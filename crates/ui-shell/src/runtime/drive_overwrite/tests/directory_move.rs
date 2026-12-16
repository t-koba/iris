use super::*;

#[tokio::test]
async fn directory_move_keeps_a_remote_child_added_after_enumeration() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("copied.bin", AFTER)]);
    let (source, source_backend) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_004);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    lock(&fixture.drive.0).source_children.push(File {
        object: ObjectRef {
            key: ObjectKey {
                backend_id: source_backend,
                stable_id: StableId("late-child".into()),
            },
            parent_stable_id: Some(StableId(TEST_SOURCE_DIR.into())),
            display_path: "test-source/unvisited.bin".into(),
            context: None,
            local_path_is_lossy: false,
        },
        bytes: RACED.to_vec(),
    });
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error.message().contains("Drive Move source changed"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 2);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.created_files.len(), 1);
    assert_eq!(
        drive.created_files[0].object.display_path,
        "new-folder/copied.bin"
    );
    assert_eq!(drive.created_files[0].bytes, AFTER);
    assert!(drive
        .source_children
        .iter()
        .any(
            |child| child.object.display_path == "test-source/unvisited.bin"
                && child.bytes == RACED
        ));
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_refreshes_an_empty_remote_source_before_removing_it() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[]);
    let (source, source_backend) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("empty-folder");
    let job_id = JobId(9_101_010);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach remote source cleanup: {result:?}"),
    }
    lock(&fixture.drive.0).source_children.push(File {
        object: ObjectRef {
            key: ObjectKey {
                backend_id: source_backend,
                stable_id: StableId("late-child".into()),
            },
            parent_stable_id: Some(StableId(TEST_SOURCE_DIR.into())),
            display_path: "test-source/late.bin".into(),
            context: None,
            local_path_is_lossy: false,
        },
        bytes: RACED.to_vec(),
    });
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error.message().contains("source changed before deletion"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_files.is_empty());
    assert_eq!(drive.remove_empty_directory_calls, 0);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_uses_exact_identity_without_recursive_delete() {
    for race in [true, false] {
        let fixture = Fixture::new();
        let source = fixture.ordered_source_directory(&[if race {
            ("late.bin", RACED)
        } else {
            ("copied.bin", AFTER)
        }]);
        if race {
            // A concurrent child must move with its parent, not be erased by cleanup.
            let mut drive = lock(&fixture.drive.0);
            drive.late_source_child = drive.source_children.pop();
        }
        lock(&fixture.drive.0).can_rename = true;
        let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
        let job_id = JobId(9_101_011);
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let outcome = Arc::clone(&fixture.runtime)
            .apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem {
                    source,
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: false,
                },
                true,
                ConflictResolution::Fail,
                0,
            )
            .await
            .expect("Google Drive moves the folder by exact identity");

        assert!(outcome.applied);
        assert_eq!(
            outcome.installed_path.as_deref(),
            Some(destination.to_string_lossy().as_ref())
        );
        let drive = lock(&fixture.drive.0);
        let moved = drive
            .source_directory
            .as_ref()
            .expect("folder is preserved");
        assert_eq!(moved.display_path, destination.to_string_lossy());
        assert_eq!(moved.key.stable_id.0, TEST_SOURCE_DIR);
        assert_eq!(moved.parent_stable_id, Some(StableId("root".into())));
        assert!(drive.created_folder.is_none());
        assert!(drive.created_files.is_empty());
        assert!(drive.trashed_ids.is_empty());
        assert_eq!(drive.remove_empty_directory_calls, 0);
        assert!(drive.late_source_child.is_none());
        let [child] = drive.source_children.as_slice() else {
            panic!("the original or concurrent child must remain under the moved folder");
        };
        assert_eq!(
            child.object.display_path,
            if race {
                "new-folder/late.bin"
            } else {
                "new-folder/copied.bin"
            }
        );
        assert_eq!(child.bytes, if race { RACED } else { AFTER });
        fixture.runtime.cancel_job(&job_id);
    }
}

#[tokio::test]
async fn remote_directory_move_checks_cleanup_before_trashing_children() {
    use crate::runtime::negative_cache::NegativeCacheKind;
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    for race in [true, false] {
        let fixture = Fixture::new();
        let mut children = vec![("copied.bin", AFTER)];
        if race {
            children.push(("late.bin", RACED));
        }
        let source = fixture.ordered_source_directory(&children);
        let (source, source_backend) = fixture.register_remote_source_backend(source);
        let mut late_child = if race {
            Some(
                lock(&fixture.drive.0)
                    .source_children
                    .pop()
                    .expect("late child prepared"),
            )
        } else {
            None
        };
        lock(&fixture.drive.0).supports_remove_empty_directory = race;
        let source_path = source.display_path.clone();
        let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
        let job_id = JobId(if race { 9_101_012 } else { 9_101_013 });
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let pause = install_drive_move_cleanup_pause(&job_id);
        let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            true,
            ConflictResolution::Fail,
            0,
        ));
        tokio::select! {
            () = pause.entered.notified() => {}
            result = &mut transfer => panic!("transfer did not reach remote source cleanup: {result:?}"),
        }
        fixture.runtime.remember_negative_path(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        );
        assert!(fixture.runtime.negative_cache_contains(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        ));
        // This child is hidden from the listing until the atomic empty-only probe.
        if let Some(child) = late_child.take() {
            lock(&fixture.drive.0).late_source_child = Some(child);
        }
        pause.release.notify_one();
        let error = transfer.await.unwrap().unwrap_err();
        if race {
            assert!(
                error.message().contains("source changed before deletion"),
                "{error:?}"
            );
        } else {
            assert!(
                error
                    .message()
                    .contains("could not safely remove source directory"),
                "{error:?}"
            );
        }

        let drive = lock(&fixture.drive.0);
        let source_directory = drive
            .source_directory
            .as_ref()
            .expect("source directory remains after incomplete Move");
        assert_eq!(source_directory.key.backend_id, source_backend);
        assert_eq!(source_directory.display_path, source_path);
        assert_eq!(drive.remove_empty_directory_calls, 1);
        assert_eq!(drive.created_files.len(), 1);
        assert_eq!(drive.created_files[0].bytes, AFTER);
        assert!(drive.created_folder.is_some());
        assert!(drive.trashed_ids.is_empty());
        assert!(drive.late_source_child.is_none());
        if race {
            assert_eq!(drive.source_children.len(), 2);
            assert!(drive.source_children.iter().any(|child| {
                child.object.display_path == "test-source/late.bin" && child.bytes == RACED
            }));
        } else {
            let [child] = drive.source_children.as_slice() else {
                panic!("unsupported cleanup must not trash the copied source child");
            };
            assert_eq!(child.object.display_path, "test-source/copied.bin");
            assert_eq!(child.bytes, AFTER);
        }
        drop(drive);
        assert!(!fixture.runtime.negative_cache_contains(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        ));
        fixture.runtime.cancel_job(&job_id);
    }
}

#[tokio::test]
async fn directory_move_deletes_remote_tree_after_verified_copies() {
    let fixture = Fixture::new();
    let source =
        fixture.ordered_source_directory(&[("a-first.bin", AFTER), ("b-second.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_007);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let outcome = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            true,
            ConflictResolution::Fail,
            0,
        )
        .await
        .expect("verified copies and atomic empty-only cleanup complete the Move");

    assert!(outcome.applied);
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_none());
    assert!(drive.source_children.is_empty());
    assert_eq!(
        drive.trashed_ids,
        [
            StableId("test-child-0".into()),
            StableId("test-child-1".into())
        ]
    );
    assert_eq!(drive.remove_empty_directory_calls, 2);
    assert_eq!(drive.created_files.len(), 2);
    let mut names = drive
        .created_files
        .iter()
        .map(|file| file.object.display_path.clone())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "new-folder/a-first.bin".to_string(),
            "new-folder/b-second.bin".to_string()
        ]
    );
    for file in &drive.created_files {
        assert_eq!(file.bytes, AFTER);
    }
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_preserves_source_when_remote_destination_changes_after_copy() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("victim.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_008);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive Move cleanup: {result:?}"),
    }
    // The copy already reached Drive; changing it must block source deletion.
    lock(&fixture.drive.0).created_files[0].bytes = RACED.to_vec();
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("verify")
            || error.message().contains("mismatch")
            || error.message().contains("Drive Move"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.source_children[0].bytes, AFTER);
    assert_eq!(drive.created_files[0].bytes, RACED);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_overwrite_keeps_remote_source_when_destination_changes_before_cleanup() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("target.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    let job_id = JobId(9_101_009);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Overwrite,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive Move cleanup: {result:?}"),
    }
    lock(&fixture.drive.0).target.bytes = RACED.to_vec();
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error
            .message()
            .contains("destination changed before source deletion"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.source_children[0].bytes, AFTER);
    assert_eq!(drive.target.bytes, RACED);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_skip_preserves_even_the_remote_source_child_that_was_copied() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("skipped.bin", AFTER), ("copied.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let root = virtual_root_path(&fixture.target.key.backend_id);
    let destination = root.join("new-folder");
    let mut raced = fixture.target.clone();
    raced.key.stable_id = StableId("concurrent-id".into());
    raced.display_path = "new-folder/skipped.bin".into();
    raced.parent_stable_id = Some(StableId("created-folder-id".into()));
    let guidance = fixture.runtime.backend_error_guidance();
    let job_id = JobId(9_101_005);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Skip,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    lock(&fixture.drive.0).created_files.push(File {
        object: raced,
        bytes: RACED.to_vec(),
    });
    fixture
        .runtime
        .ensure_transfer_destination_listing(destination.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    pause.release.notify_one();
    let outcome = transfer
        .await
        .unwrap()
        .expect("a skipped child is a successful partial operation");

    assert!(!outcome.applied);
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.source_children.len(), 2);
    assert_eq!(drive.writes, 1);
    assert_eq!(drive.created_files[0].bytes, RACED);
    assert_eq!(
        drive.created_files[1].object.display_path,
        "new-folder/copied.bin"
    );
    assert_eq!(drive.created_files[1].bytes, AFTER);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn local_directory_move_to_drive_fails_closed_before_overwrite() {
    for (index, with_child) in [true, false].into_iter().enumerate() {
        let fixture = Fixture::new();
        let source = tempfile::tempdir().unwrap();
        let source_file = source.path().join("target.bin");
        if with_child {
            std::fs::write(&source_file, AFTER).unwrap();
        }
        let source_ref = ObjectRef {
            display_path: source.path().to_str().unwrap().into(),
            ..fixture
                .runtime
                .object_ref_for_drop_path(source.path())
                .unwrap()
        };
        let job_id = JobId(9_101_006 + index as u64);
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let (outcome, receipts) = Arc::clone(&fixture.runtime)
            .apply_pending_item_recording(
                job_id.clone(),
                0,
                (
                    PendingFileItem {
                        source: source_ref,
                        destination_path: virtual_root_path(&fixture.target.key.backend_id)
                            .to_string_lossy()
                            .into_owned(),
                        installed_path: None,
                        undoable: false,
                    },
                    None,
                    None,
                ),
                true,
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await;
        let error = outcome.expect_err("LocalFS cross-backend directory Move is unsupported");
        assert_eq!(
            error,
            crate::runtime::TransferFailure::Error(
                fixture
                    .runtime
                    .backend_error_guidance()
                    .cross_backend_move_unsupported
                    .clone(),
            )
        );
        assert!(receipts.is_empty());
        assert!(source.path().is_dir());
        if with_child {
            assert_eq!(std::fs::read(&source_file).unwrap(), AFTER);
        }
        fixture.assert_target(&fixture.target, BEFORE, 0);
        let drive = lock(&fixture.drive.0);
        assert!(drive.created_files.is_empty());
        assert!(drive.trashed_ids.is_empty());
        drop(drive);
        fixture.runtime.cancel_job(&job_id);
    }
}
