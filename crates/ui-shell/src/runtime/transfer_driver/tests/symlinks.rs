use super::*;

#[cfg(unix)]
#[tokio::test]
async fn dangling_destination_symlink_honors_copy_conflict_policies() {
    let runtime = app_runtime();
    for (index, resolution) in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
        ConflictResolution::Overwrite,
    ]
    .into_iter()
    .enumerate()
    {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("copy.txt");
        let first_candidate = temp.path().join("copy (1).txt");
        let renamed = temp.path().join("copy (2).txt");
        std::fs::write(temp.path().join("payload"), b"source content").unwrap();
        std::os::unix::fs::symlink("payload", &source).unwrap();
        std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
        std::os::unix::fs::symlink("other-missing-target", &first_candidate).unwrap();

        // Read metadata still follows links and may cache a missing target. Neither
        // that negative cache nor a dangling Rename candidate may hide occupied entries.
        assert!(runtime
            .stat_path(
                destination.to_str().unwrap(),
                &runtime.backend_error_guidance()
            )
            .await
            .unwrap()
            .is_none());
        let result = Arc::clone(runtime)
            .apply_pending_item(
                JobId(9_000_010 + index as u64),
                0,
                PendingFileItem::new(
                    local_ref(&source),
                    destination.to_string_lossy().into_owned(),
                ),
                false,
                resolution.clone(),
                0,
            )
            .await;
        if matches!(resolution, ConflictResolution::Fail) {
            assert!(result
                .unwrap_err()
                .message()
                .contains("destination already exists"));
        } else {
            result.unwrap();
        }
        let expected_target = if matches!(resolution, ConflictResolution::Overwrite) {
            Path::new("payload")
        } else {
            Path::new("old-missing-target")
        };
        assert_eq!(std::fs::read_link(&destination).unwrap(), expected_target);
        assert_eq!(
            std::fs::read_link(&first_candidate).unwrap(),
            Path::new("other-missing-target")
        );
        if matches!(resolution, ConflictResolution::Rename) {
            assert_eq!(std::fs::read_link(&renamed).unwrap(), Path::new("payload"));
        } else {
            assert!(std::fs::symlink_metadata(&renamed).is_err());
        }
        assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("payload"));
        assert_eq!(std::fs::read(&source).unwrap(), b"source content");
        assert!(!temp.path().join("old-missing-target").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_after_destination_resolution_does_not_mutate_symlink_transfer() {
    let runtime = app_runtime();
    for (index, is_move) in [false, true].into_iter().enumerate() {
        let job_id = JobId(9_000_030 + index as u64);
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::write(temp.path().join("payload"), b"target bytes").unwrap();
        std::os::unix::fs::symlink("payload", &source).unwrap();
        std::fs::write(&destination, b"existing destination").unwrap();

        let hook = install_post_resolution_pause(&job_id);
        let pending = tokio::spawn(Arc::clone(runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem::new(
                local_ref(&source),
                destination.to_string_lossy().into_owned(),
            ),
            is_move,
            ConflictResolution::Overwrite,
            0,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), hook.entered.notified())
            .await
            .expect("symlink transfer reached the cancellation checkpoint");

        runtime.cancel_job(&job_id);
        hook.release.notify_one();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), pending)
            .await
            .expect("canceled symlink transfer returned")
            .expect("transfer task did not panic");
        assert!(result
            .expect_err("cancellation must prevent symlink mutation")
            .message()
            .contains("transfer canceled"));
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"existing destination"
        );
        assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("payload"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_recreation_rejects_conflicts_appearing_after_preflight() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    std::fs::write(temp.path().join("payload"), b"content").unwrap();
    std::os::unix::fs::symlink("payload", &source).unwrap();
    std::os::unix::fs::symlink("missing", &destination).unwrap();
    for resolution in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
    ] {
        // Invoke the mutation branch directly, as if the entry appeared after resolution.
        assert!(app_runtime()
            .transfer_local_symlink(&local_ref(&source), &destination, false, &resolution)
            .await
            .is_err());
        assert_eq!(
            std::fs::read_link(&destination).unwrap(),
            Path::new("missing")
        );
        assert!(!temp.path().join("missing").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn destination_probe_errors_are_not_absence() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let parent = temp.path().join("loop");
    let destination = parent.join("destination");
    std::os::unix::fs::symlink("missing", &source).unwrap();
    // Unlike chmod-based denial, a looping parent reliably errors even as root.
    std::os::unix::fs::symlink("loop", &parent).unwrap();
    let probe_error = std::fs::symlink_metadata(&destination).unwrap_err();
    assert_ne!(probe_error.kind(), std::io::ErrorKind::NotFound);
    assert!(app_runtime()
        .destination_entry_exists(&destination, &app_runtime().backend_error_guidance())
        .await
        .is_err());
    for resolution in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
        ConflictResolution::Overwrite,
    ] {
        assert!(Arc::clone(app_runtime())
            .apply_pending_item(
                JobId(9_000_020),
                0,
                PendingFileItem::new(
                    local_ref(&source),
                    destination.to_string_lossy().into_owned()
                ),
                false,
                resolution,
                0,
            )
            .await
            .is_err());
    }
    assert_eq!(std::fs::read_link(&parent).unwrap(), Path::new("loop"));
    assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("missing"));
}

#[cfg(unix)]
#[test]
fn symlink_creation_failure_preserves_existing_file_or_dangling_link() {
    for dangling in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        if dangling {
            std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
        } else {
            std::fs::write(&destination, b"original bytes").unwrap();
        }
        let error = recreate_symlink_with(
            &destination,
            true,
            |staged| {
                assert_ne!(staged, destination);
                assert_eq!(staged.parent(), destination.parent());
                // A missing parent forces a real creation error even when run as root.
                std::os::unix::fs::symlink("new-target", staged.join("missing/link"))
            },
            |_, _| panic!("creation failed: must not commit"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        if dangling {
            assert_eq!(
                std::fs::read_link(&destination).unwrap(),
                Path::new("old-missing-target")
            );
        } else {
            assert_eq!(std::fs::read(&destination).unwrap(), b"original bytes");
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn symlink_commit_failure_preserves_destination_and_removes_staging() {
    for dangling in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        if dangling {
            std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
        } else {
            std::fs::write(&destination, b"original bytes").unwrap();
        }
        let error = recreate_symlink_with(
            &destination,
            true,
            |staged| std::os::unix::fs::symlink("new-target", staged),
            |staged, dst| {
                assert_eq!(dst, destination);
                assert_eq!(std::fs::read_link(staged).unwrap(), Path::new("new-target"));
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected replace failure (e.g. Windows sharing lock)",
                ))
            },
        )
        .unwrap_err();
        // Occupancy must stop the caller from falling back through the original entry.
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        if dangling {
            assert_eq!(
                std::fs::read_link(&destination).unwrap(),
                Path::new("old-missing-target")
            );
        } else {
            assert_eq!(std::fs::read(&destination).unwrap(), b"original bytes");
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn symlink_commit_refuses_a_racing_directory_and_removes_staging() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("destination");
    let error = recreate_symlink_with(
        &destination,
        true,
        |staged| {
            std::fs::create_dir(&destination).unwrap();
            std::fs::write(destination.join("keep"), b"original bytes").unwrap();
            std::os::unix::fs::symlink("new-target", staged)
        },
        |staged, dst| std::fs::rename(staged, dst),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read(destination.join("keep")).unwrap(),
        b"original bytes"
    );
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn recreating_a_symlink_replaces_a_file_but_never_a_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let link = temp.path().join("link");
    std::os::unix::fs::symlink("target.txt", &link).expect("create link");

    let over_file = temp.path().join("over-file");
    std::fs::write(&over_file, b"old").expect("write file");
    recreate_symlink(&link, &over_file, true).expect("replace file");
    assert_eq!(
        std::fs::read_link(&over_file).expect("read link"),
        Path::new("target.txt")
    );

    let over_dir = temp.path().join("over-dir");
    std::fs::create_dir(&over_dir).expect("create dir");
    assert!(recreate_symlink(&link, &over_dir, true).is_err());
    assert!(over_dir.is_dir());
}
