use super::*;

#[tokio::test]
async fn retained_move_without_proposal_fails_closed_without_writes() {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_RETAINED_JOB: AtomicU64 = AtomicU64::new(9_700_100);
    let runtime = app_runtime();
    let job_id = JobId(NEXT_RETAINED_JOB.fetch_add(1, Ordering::Relaxed));
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"source content").unwrap();
    let expected = crate::i18n::tr("retained-move-expired");
    let (result, _) = std::sync::Arc::clone(runtime)
        .apply_pending_item_recording(
            job_id.clone(),
            0,
            (
                PendingFileItem::new(local_ref(&source), destination.to_str().unwrap().to_owned()),
                None,
                None,
            ),
            true,
            true,
            ConflictResolution::Fail,
            0,
        )
        .await;
    let error = result.expect_err("retained Move without a live proposal must fail closed");
    assert!(
        error.message().contains(&expected),
        "expired proposal error, got: {error}"
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"source content");
    assert!(
        !destination.exists(),
        "no destination write for an expired retained Move"
    );
    runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_paste_into_itself_is_rejected_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    assert_rejected_without_writes(&source, &source).await;
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn directory_paste_into_descendant_is_rejected_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    // Multiple absent components exercise nearest-existing-ancestor resolution.
    assert_rejected_without_writes(&source, &source.join("missing/copy")).await;
    assert!(!source.join("missing").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn directory_paste_via_symlink_alias_is_rejected_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let alias = temp.path().join("alias");
    std::fs::create_dir(&source).unwrap();
    std::os::unix::fs::symlink(&source, &alias).unwrap();
    assert_rejected_without_writes(&source, &alias).await;
    assert_rejected_without_writes(&source, &alias.join("missing/copy")).await;
    assert!(!source.join("missing").exists());
}

#[tokio::test]
async fn directory_copy_to_sibling_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    // A string prefix is not necessarily a path-component prefix.
    let destination = temp.path().join("source-copy");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file.txt"), b"content").unwrap();
    Arc::clone(app_runtime())
        .apply_pending_item(
            JobId(9_000_003),
            0,
            PendingFileItem::new(
                local_ref(&source),
                destination.to_string_lossy().into_owned(),
            ),
            false,
            ConflictResolution::Fail,
            0,
        )
        .await
        .expect("sibling copy succeeds");
    assert_eq!(
        std::fs::read(destination.join("file.txt")).unwrap(),
        b"content"
    );
    assert!(source.join("file.txt").exists());
}

#[tokio::test]
async fn directory_source_batch_declines_before_validation_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let sibling = temp.path().join("sibling");
    std::fs::create_dir(&source).unwrap();
    let items = [sibling.clone(), source.join("copy")].map(|destination| {
        PendingFileItem::new(
            local_ref(&source),
            destination.to_string_lossy().into_owned(),
        )
    });
    // The recursive destination would fail validation, but an aggregate batch cannot
    // own directory creation: it must be declined before validation or any transfer.
    let outcome = app_runtime()
        .try_rsync_batch(&items, false, &ConflictResolution::Overwrite)
        .await
        .expect("directory batch declined");
    assert!(outcome.is_none());
    assert!(!sibling.exists());
    assert_eq!(std::fs::read_dir(&source).unwrap().count(), 0);
}

#[tokio::test]
async fn file_source_batch_still_reaches_preflight_validation() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("photo.jpg");
    std::fs::write(&source, b"jpeg").unwrap();
    let mut source_ref = local_ref(&source);
    source_ref.local_path_is_lossy = true;
    let destination = temp.path().join("out").join("photo.jpg");
    let items = vec![PendingFileItem::new(
        source_ref,
        destination.to_string_lossy().into_owned(),
    )];

    let error = runtime_with_rsync_mapping(destination.parent().expect("destination parent"))
        .try_rsync_batch(&items, false, &ConflictResolution::Overwrite)
        .await
        .expect_err("regular files keep the batch fast path");
    assert!(error.contains("losslessly"), "{error}");
    assert!(!destination.parent().unwrap().exists());
}

#[tokio::test]
async fn remote_directory_destination_uses_backend_and_path_components() {
    let runtime = app_runtime();
    // Use the runtime's virtual root spelling instead of requiring a live remote adapter.
    let root = virtual_root_path(&BackendId("s3:test".into()));
    let mut source = local_ref(&root.join("folder"));
    source.key.backend_id = BackendId("s3:test".into());
    for destination in [root.join("folder"), root.join("folder/child")] {
        assert!(runtime
            .ensure_directory_destination_outside_source(&source, &destination)
            .await
            .is_err());
    }
    for destination in [
        root.join("folder-copy"),
        virtual_root_path(&BackendId("s3:other".into())).join("folder/child"),
    ] {
        runtime
            .ensure_directory_destination_outside_source(&source, &destination)
            .await
            .unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn overwrite_merge_does_not_follow_a_nested_destination_link() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    let archive = temp.path().join("archive");
    std::fs::create_dir_all(src.join("nested")).unwrap();
    std::fs::create_dir(&dst).unwrap();
    std::fs::create_dir(&archive).unwrap();
    std::fs::write(src.join("nested/file"), b"new").unwrap();
    std::fs::write(archive.join("file"), b"original").unwrap();
    std::os::unix::fs::symlink(&archive, dst.join("nested")).unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let error = Arc::clone(&runtime)
        .apply_pending_item(
            JobId(1),
            0,
            PendingFileItem::new(local_ref(&src), dst.to_string_lossy().into_owned()),
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains(&runtime.backend_error_guidance().unsafe_merge),
        "{error:?}"
    );
    assert_eq!(std::fs::read(archive.join("file")).unwrap(), b"original");
    assert_eq!(std::fs::read_link(dst.join("nested")).unwrap(), archive);
}

#[cfg(unix)]
#[tokio::test]
async fn folder_upload_never_expands_a_link_to_private_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let shared = temp.path().join("shared");
    let private = temp.path().join("private");
    for dir in [&project, &shared, &private] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(private.join("notes"), b"private").unwrap();
    std::os::unix::fs::symlink("../private", project.join("link")).unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let id = BackendId("test:shared".into());
    runtime.register_remote_backend(
        id.clone(),
        "shared".into(),
        StableId("root".into()),
        VolumeKind::OtherNetwork,
        Arc::new(LocalFsAdapter::new(shared.clone(), id.clone())),
    );
    let destination = runtime.absolute_display_path(&id, "project");
    let error = Arc::clone(&runtime)
        .apply_pending_item(
            JobId(1),
            0,
            PendingFileItem::new(local_ref(&project), destination),
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains(&runtime.backend_error_guidance().link_unsupported),
        "{error:?}"
    );
    assert!(!shared.join("project/link").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn copying_a_folder_keeps_symlinks_and_does_not_follow_a_link_to_an_ancestor() {
    let source_root = tempfile::tempdir().expect("source tempdir");
    let destination_root = tempfile::tempdir().expect("destination tempdir");
    let prefix = source_root.path().join("prefix");
    std::fs::create_dir_all(prefix.join("drive_c")).expect("create tree");
    std::fs::write(prefix.join("drive_c/app.exe"), b"binary").expect("write file");
    std::fs::create_dir(prefix.join("dosdevices")).expect("create dosdevices");
    // Wine maps a drive letter to the file system root; following it copies the whole disk.
    std::os::unix::fs::symlink("/", prefix.join("dosdevices/z:")).expect("link to root");
    std::os::unix::fs::symlink("../drive_c", prefix.join("dosdevices/c:")).expect("relative link");

    let destination = destination_root.path().join("prefix");
    tokio::time::timeout(
        Duration::from_secs(20),
        Arc::clone(app_runtime()).apply_pending_item(
            JobId(9_000_001),
            0,
            PendingFileItem::new(
                local_ref(&prefix),
                destination.to_string_lossy().into_owned(),
            ),
            false,
            ConflictResolution::Fail,
            0,
        ),
    )
    .await
    .expect("copy must not recurse through the root link")
    .expect("copy succeeds");

    assert_eq!(
        std::fs::read(destination.join("drive_c/app.exe")).expect("copied file"),
        b"binary"
    );
    assert_eq!(
        std::fs::read_link(destination.join("dosdevices/z:")).expect("root link"),
        Path::new("/")
    );
    assert_eq!(
        std::fs::read_link(destination.join("dosdevices/c:")).expect("relative link"),
        Path::new("../drive_c")
    );
}
