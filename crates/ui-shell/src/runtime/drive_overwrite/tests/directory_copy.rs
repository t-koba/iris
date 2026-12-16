use super::*;

#[tokio::test]
async fn directory_copy_rolls_back_new_drive_children_after_later_overwrite_failure() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[
        ("a-new.bin", b"new child"),
        ("b-overwrite.bin", b"replacement"),
    ]);
    let (source, _) = fixture.register_remote_source_backend(source);
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.object.display_path = "b-overwrite.bin".into();
        drive.write_fault = WriteFault::BeforeCommit;
    }
    let job_id = JobId(9_101_000);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    let result = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await;
    let error = result.unwrap_err();
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.writes, 2, "both children tried to write: {error:?}");
    assert_eq!(drive.source_children[0].bytes, b"new child");
    assert_eq!(drive.source_children[1].bytes, b"replacement");
    assert!(drive.created_files.is_empty());
    assert_eq!(drive.trashed_ids, [StableId("created-id-1".into())]);
    assert_eq!(
        drive.target.object.key.stable_id,
        StableId("target-id".into())
    );
    assert_eq!(drive.target.bytes, BEFORE);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_empty_created_drive_folder_during_rollback() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("a-fail.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    lock(&fixture.drive.0).write_fault = WriteFault::CreateFails;
    let job_id = JobId(9_101_001);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);

    let error = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Skip,
            0,
        )
        .await
        .unwrap_err();

    assert!(
        error.message().contains("synthetic create failure"),
        "{error:?}"
    );
    assert!(
        error
            .message()
            .contains("cannot safely trash created Drive directory"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_folder.is_some());
    assert!(drive.created_files.is_empty());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_late_child_added_after_empty_rollback_probe() {
    use crate::runtime::transfer_driver::tests::{
        install_directory_child_pause, install_drive_folder_rollback_pause,
    };

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("a-owned.bin", AFTER), ("b-gone.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_011);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let child_pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = child_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }

    let rollback_pause = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_children.remove(1);
        install_drive_folder_rollback_pause(&job_id)
    };
    child_pause.release.notify_one();
    tokio::select! {
        () = rollback_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive folder rollback: {result:?}"),
    }

    let late_child = {
        let mut late = fixture.target.clone();
        late.key.stable_id = StableId("late-child-id".into());
        late.display_path = "new-folder/late.bin".into();
        late.parent_stable_id = Some(StableId("created-folder-id".into()));
        lock(&fixture.drive.0).created_files.push(File {
            object: late.clone(),
            bytes: RACED.to_vec(),
        });
        late
    };
    rollback_pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error
            .message()
            .contains("cannot safely trash created Drive directory"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.trashed_ids, [StableId("created-id-1".into())]);
    assert!(drive.created_folder.is_some());
    assert_eq!(drive.created_files.len(), 1);
    assert_ref(&drive.created_files[0].object, &late_child);
    assert_eq!(drive.created_files[0].bytes, RACED);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_created_file_when_write_has_no_etag() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    lock(&fixture.drive.0)
        .conditional_trash
        .as_mut()
        .unwrap()
        .omit_create_etag = true;
    let source = fixture.ordered_source_directory(&[("a-owned.bin", AFTER), ("b-gone.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_014);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let child_pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = child_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }

    lock(&fixture.drive.0).source_children.remove(1);
    child_pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("without a strong ETag"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.created_files.len(), 1);
    assert_eq!(drive.created_files[0].bytes, AFTER);
    assert!(drive.created_file_etags.is_empty());
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_folder.is_some());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_does_not_trash_concurrent_skipped_child_after_later_failure() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let root = virtual_root_path(&fixture.target.key.backend_id);
    let destination = root.join("new-folder");
    let source = fixture.ordered_source_directory(&[("a-raced.bin", AFTER), ("b-fail.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let mut raced = fixture.target.clone();
    raced.key.stable_id = StableId("concurrent-id".into());
    raced.display_path = "new-folder/a-raced.bin".into();
    raced.parent_stable_id = Some(StableId("created-folder-id".into()));
    let raced_path = root.join(&raced.display_path);
    lock(&fixture.drive.0).write_fault = WriteFault::CreateFails;
    let guidance = fixture.runtime.backend_error_guidance();
    fixture
        .runtime
        .ensure_transfer_destination_listing(root.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    // The child is necessarily absent before its parent is created.
    fixture.runtime.remember_negative_path(
        &raced.key.backend_id,
        raced_path.to_str().unwrap(),
        crate::runtime::NegativeCacheKind::MissingPath,
    );
    let job_id = JobId(9_101_002);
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
        false,
        ConflictResolution::Skip,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    assert!(!fixture
        .runtime
        .path_exists(&raced_path, &guidance)
        .await
        .unwrap());
    lock(&fixture.drive.0).created_files.push(File {
        object: raced.clone(),
        bytes: RACED.to_vec(),
    });
    // Publish the new listing entry and invalidate the negative cache before Skip checks it.
    fixture
        .runtime
        .ensure_transfer_destination_listing(destination.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    fixture
        .runtime
        .clear_negative_path(&raced.key.backend_id, raced_path.to_str().unwrap());
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("synthetic create failure"),
        "{error:?}"
    );
    assert!(
        error
            .message()
            .contains("created Drive directory was not empty during rollback"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.writes, 1, "only the later sibling tried to write");
    assert!(
        drive.trashed_ids.is_empty(),
        "Trashed IDs: {:?}",
        drive.trashed_ids
    );
    assert_eq!(drive.created_files.len(), 1);
    assert_ref(&drive.created_files[0].object, &raced);
    assert_eq!(drive.created_files[0].bytes, RACED);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_reports_an_unidentified_create_without_trashing_it() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("unidentified.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    lock(&fixture.drive.0).write_fault = WriteFault::CreateWithoutId;
    let job_id = JobId(9_101_003);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let error = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .unwrap_err();
    assert!(
        error.message().contains("no exact ID returned"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.created_files.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn drive_directory_cleanup_uses_each_copied_files_revision() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    for (index, captured) in [Some(ORIGINAL_REVISION), Some(NEWER_REVISION), None]
        .into_iter()
        .enumerate()
    {
        let f = Fixture::new();
        let source = f.ordered_source_directory(&[("copied.bin", AFTER)]);
        let (source, _) = f.register_remote_source_backend(source);
        {
            let mut state = lock(&f.drive.0);
            state.conditional_trash = Some(ConditionalTrash {
                etag: captured,
                edit_on_overwrite: false,
                omit_create_etag: false,
            });
            state.supports_remove_empty_directory = true;
        }
        let destination = virtual_root_path(&f.target.key.backend_id).join("new-folder");
        let job_id = JobId(9_101_030 + index as u64);
        f.runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let pause = install_drive_move_cleanup_pause(&job_id);
        let outcome = tokio::time::timeout(PROBE_TIMEOUT, async {
            let transfer = Arc::clone(&f.runtime).apply_pending_item(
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
            );
            let (outcome, ()) = tokio::join!(transfer, async {
                pause.entered.notified().await;
                let mut state = lock(&f.drive.0);
                assert_eq!(state.created_files[0].bytes, AFTER);
                state.conditional_trash.as_mut().unwrap().etag = Some(ORIGINAL_REVISION);
                pause.release.notify_one();
            });
            outcome
        })
        .await
        .expect("directory copy and cleanup should finish");
        let state = lock(&f.drive.0);
        assert_eq!(state.created_files[0].bytes, AFTER);
        match captured {
            Some(ORIGINAL_REVISION) => {
                assert!(
                    outcome
                        .expect("matching source ETag should allow cleanup")
                        .applied
                );
                assert!(state.source_directory.is_none());
                assert!(state.source_children.is_empty());
                assert_eq!(state.trashed_ids.len(), 1);
            }
            Some(_) => {
                let error = outcome.unwrap_err();
                assert!(
                    error
                        .message()
                        .to_lowercase()
                        .contains("source revision changed"),
                    "{error:?}"
                );
                assert!(state.source_directory.is_some());
                assert_eq!(state.source_children[0].bytes, AFTER);
                assert!(state.trashed_ids.is_empty());
            }
            None => {
                let error = outcome.unwrap_err();
                assert!(
                    error.message().to_lowercase().contains("strong etag"),
                    "{error:?}"
                );
                assert!(state.source_directory.is_some());
                assert_eq!(state.source_children[0].bytes, AFTER);
                assert!(state.trashed_ids.is_empty());
            }
        }
        drop(state);
        f.runtime.cancel_job(&job_id);
    }
}
