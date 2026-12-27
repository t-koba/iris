use super::*;

#[tokio::test]
async fn native_directory_reparse_points_are_not_traversed_and_delete_as_links() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::ReparsePoint).await;
    let backend_id = BackendId("smb:reparse".into());
    let adapter = SmbAdapter::new(config, backend_id.clone());
    let root = object_ref(&backend_id, "");
    let page = adapter
        .list_names(&root, None)
        .await
        .expect("list reparse point");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].metadata_level(), MetadataLevel::L0);
    let link = page.entries[0].name();
    assert_eq!(link.name, "junction");
    assert!(link.is_symlink);
    assert!(!link.is_dir);

    let object = link.object_ref.clone();
    let metadata = adapter.stat(&object).await.expect("stat reparse point");
    assert!(!metadata.is_dir);
    adapter
        .delete(&object, DeleteMode::Permanent)
        .await
        .expect("delete the reparse point");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_mkdir_uses_smb_actor_session() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::Mkdir).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    let created = adapter
        .mkdir(&object_ref(&backend_id, "folder"), "new-dir")
        .await
        .expect("mkdir");

    assert_eq!(created.display_path, "folder/new-dir");
    assert_eq!(
        created.parent_stable_id,
        Some(StableId("folder".to_string()))
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_move_directory_reparse_uses_directory_kind_without_following_target() {
    let (config, server_task) =
        start_fake_native_server(FakeNativeScenario::MoveDirectoryReparse).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    adapter
        .move_object(
            &object_ref(&backend_id, "junction"),
            &object_ref(&backend_id, "renamed-junction"),
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .expect("rename directory reparse point");

    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_recursive_delete_holds_ancestors_and_deletes_in_postorder() {
    check_recursive_delete(RecursiveDeleteCase::Normal)
        .await
        .unwrap();
}

#[tokio::test]
async fn native_recursive_delete_never_enumerates_a_swapped_link_target() {
    check_recursive_delete(RecursiveDeleteCase::SwappedTarget)
        .await
        .unwrap();
}

#[tokio::test]
async fn native_recursive_delete_does_not_descend_into_a_replaced_directory() {
    let error = check_recursive_delete(RecursiveDeleteCase::ReplacedChild)
        .await
        .expect_err("a directory rebound to a different file ID must not be traversed");
    assert!(
        format!("{error:?}").contains("changed file identity"),
        "{error:?}"
    );
}

#[tokio::test]
async fn native_recursive_delete_refuses_children_without_file_ids() {
    let error = check_recursive_delete(RecursiveDeleteCase::MissingChildId)
        .await
        .expect_err("a directory entry without a file ID cannot be safely rebound");
    assert!(
        format!("{error:?}").contains("cannot verify file identity"),
        "{error:?}"
    );
}

#[tokio::test]
async fn native_recursive_delete_of_missing_path_remains_not_found() {
    let error = check_recursive_delete(RecursiveDeleteCase::MissingTarget)
        .await
        .expect_err("missing target should remain not found");
    assert!(matches!(error, BackendError::NotFound { .. }));
}

#[tokio::test]
async fn native_recursive_delete_of_unreadable_file_remains_supported() {
    check_recursive_delete(RecursiveDeleteCase::UnreadableTarget)
        .await
        .expect("delete-only access should suffice for a file");
}

#[tokio::test]
async fn native_recursive_delete_refuses_unsafe_or_unlocked_ancestors() {
    for case in [
        RecursiveDeleteCase::ReparseAncestor,
        RecursiveDeleteCase::BusyAncestor,
    ] {
        assert!(matches!(
            check_recursive_delete(case).await,
            Err(BackendError::Internal(_))
        ));
    }
}

#[tokio::test]
async fn native_remove_empty_directory_uses_server_disposition_without_listing() {
    for nonempty in [false, true] {
        let (config, server_task) =
            start_fake_native_server(FakeNativeScenario::RemoveEmptyDirectory { nonempty }).await;
        let backend_id = BackendId("smb:native".into());
        let adapter = SmbAdapter::new(config, backend_id.clone());
        let removed = adapter
            .remove_empty_directory(&object_ref(&backend_id, "folder"))
            .await
            .expect("empty-only directory removal");
        assert_eq!(removed, !nonempty);
        server_task.await.expect("server task");
    }
}
