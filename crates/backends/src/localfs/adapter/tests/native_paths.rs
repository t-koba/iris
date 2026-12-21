use super::*;

/// The fail-closed contract must hold even on filesystems (such as macOS APFS)
/// that never produce a lossy native name during listing: a lossy ObjectRef can
/// still arrive from a cache or foreign backend and must be refused.
#[cfg(any(unix, windows))]
#[tokio::test]
async fn lossy_object_ref_is_refused_without_a_native_name() {
    let root = TempDir::new().unwrap();
    let id = BackendId("lossy-ref".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let alias = root.path().join("native-\u{fffd}.txt");
    std::fs::write(&alias, b"replacement sibling B").unwrap();
    let object = ObjectRef {
        context: None,
        local_path_is_lossy: true,
        ..file_ref(&id, "native-\u{fffd}.txt")
    };

    assert_native_refusal(adapter.read(&object, None).await);
    assert_native_refusal(adapter.stat(&object).await);
    let copy_dst = file_ref(&id, "copy.txt");
    assert_native_refusal(
        adapter
            .copy(
                &object,
                &copy_dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await,
    );
    let rename_dst = file_ref(&id, "renamed.txt");
    assert_native_refusal(
        adapter
            .move_object(
                &object,
                &rename_dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await,
    );
    assert_native_refusal(adapter.delete(&object, DeleteMode::Permanent).await);

    assert_eq!(std::fs::read(&alias).unwrap(), b"replacement sibling B");
    assert!(!root.path().join("copy.txt").exists());
    assert!(!root.path().join("renamed.txt").exists());
}

#[cfg(all(any(unix, windows), not(target_os = "macos")))]
#[tokio::test]
async fn native_name_read_and_metadata_refuse_lossy_alias() {
    let (_root, adapter, object, native, alias) = native_name_fixture().await;
    assert_native_refusal(adapter.read(&object, None).await);
    assert_native_refusal(adapter.stat(&object).await);
    assert_eq!(std::fs::read(native).unwrap(), b"A");
    assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
}

#[cfg(all(any(unix, windows), not(target_os = "macos")))]
#[tokio::test]
async fn native_name_copy_refuses_lossy_alias() {
    let (root, adapter, object, native, alias) = native_name_fixture().await;
    let dst = file_ref(&object.key.backend_id, "copy.txt");
    assert_native_refusal(
        adapter
            .copy(
                &object,
                &dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await,
    );
    assert!(!root.path().join("copy.txt").exists());
    assert_eq!(std::fs::read(native).unwrap(), b"A");
    assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
}

#[cfg(all(any(unix, windows), not(target_os = "macos")))]
#[tokio::test]
async fn native_name_rename_refuses_lossy_alias() {
    let (root, adapter, object, native, alias) = native_name_fixture().await;
    let dst = file_ref(&object.key.backend_id, "renamed.txt");
    assert_native_refusal(
        adapter
            .move_object(
                &object,
                &dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await,
    );
    assert!(!root.path().join("renamed.txt").exists());
    assert_eq!(std::fs::read(native).unwrap(), b"A");
    assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
}

#[cfg(all(any(unix, windows), not(target_os = "macos")))]
#[tokio::test]
async fn native_name_delete_refuses_lossy_alias() {
    let (_root, adapter, object, native, alias) = native_name_fixture().await;
    assert_native_refusal(adapter.delete(&object, DeleteMode::Permanent).await);
    assert_eq!(std::fs::read(native).unwrap(), b"A");
    assert_eq!(std::fs::read(alias).unwrap(), b"replacement sibling B");
}

#[tokio::test]
async fn unicode_name_operations_round_trip() {
    let root = TempDir::new().unwrap();
    let id = BackendId("unicode".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    std::fs::write(root.path().join("日本語.txt"), b"unicode content").unwrap();
    let entries = adapter
        .list_names(&root_ref(&id), None)
        .await
        .unwrap()
        .entries;
    let source = &entries[0].name().object_ref;
    assert!(!source.local_path_is_lossy);
    assert_eq!(entries[0].name().name, "日本語.txt");
    let mut read = adapter.read(source, None).await.unwrap();
    let mut content = Vec::new();
    read.stream.read_to_end(&mut content).await.unwrap();
    assert_eq!(content, b"unicode content");
    assert_eq!(
        adapter.stat(source).await.unwrap().size,
        Some(content.len() as u64)
    );
    let dst = file_ref(&id, "複製.txt");
    adapter
        .copy(
            source,
            &dst,
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("複製.txt")).unwrap(),
        content
    );
    let renamed = file_ref(&id, "改名.txt");
    adapter
        .move_object(
            source,
            &renamed,
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .unwrap();
    assert!(!root.path().join("日本語.txt").exists());
    assert_eq!(
        std::fs::read(root.path().join("改名.txt")).unwrap(),
        content
    );
    adapter
        .delete(&renamed, DeleteMode::Permanent)
        .await
        .unwrap();
    assert!(!root.path().join("改名.txt").exists());
}

#[tokio::test]
async fn mkdir_refuses_names_that_are_not_one_directory_entry() {
    let root = TempDir::new().unwrap();
    let id = BackendId("mkdir-containment".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let parent = root_ref(&id);

    for name in ["../escape", "nested/child", "", ".", ".."] {
        assert!(
            adapter.mkdir(&parent, name).await.is_err(),
            "mkdir must refuse {name:?}"
        );
    }

    assert!(!root.path().parent().unwrap().join("escape").exists());
    assert!(!root.path().join("nested").exists());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn missing_objects_are_reported_as_not_found() {
    let root = TempDir::new().unwrap();
    let id = BackendId("localfs-not-found".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let missing = file_ref(&id, "missing.txt");

    assert!(matches!(
        adapter.stat(&missing).await,
        Err(BackendError::NotFound { .. })
    ));
    assert!(matches!(
        adapter.read(&missing, None).await,
        Err(BackendError::NotFound { .. })
    ));
    assert!(matches!(
        adapter.delete(&missing, DeleteMode::Permanent).await,
        Err(BackendError::NotFound { .. })
    ));
}
