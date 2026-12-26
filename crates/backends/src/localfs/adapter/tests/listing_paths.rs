use super::*;

#[cfg(windows)]
#[tokio::test]
async fn windows_listing_includes_hidden_metadata_and_defers_junction_targets() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::write(root.join("hidden.txt"), b"hidden").unwrap();
    std::fs::create_dir(root.join("folder")).unwrap();
    for command in ["attrib +h hidden.txt", "mklink /J junction folder"] {
        assert!(std::process::Command::new("cmd.exe")
            .args(["/D", "/C"])
            .args(command.split_ascii_whitespace())
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }
    let id = BackendId("windows-listing".into());
    let adapter = LocalFsAdapter::new(root.into(), id.clone());
    let page = adapter.list_names(&root_ref(&id), None).await.unwrap();
    let entry = |name: &str| {
        page.entries
            .iter()
            .find(|item| item.name().name == name)
            .unwrap()
    };
    let ListedEntry::WithMeta(file) = entry("hidden.txt") else {
        panic!("missing file metadata")
    };
    let metadata = std::fs::metadata(root.join("hidden.txt")).unwrap();
    assert_eq!(file.size, Some(6));
    assert_eq!(file.mtime, metadata.modified().ok());
    assert_eq!(file.ctime, metadata.created().ok());
    let ListedEntry::NameOnly(link) = entry("junction") else {
        panic!("junction was hydrated")
    };
    assert!(link.is_dir && link.is_symlink);
}

#[tokio::test]
async fn list_uses_localfs_cursor_between_pages() {
    let temp_dir = TempDir::new().expect("temp dir");
    create_flat_files(temp_dir.path(), LOCAL_LIST_PAGE_SIZE + 7).await;
    let backend_id = BackendId("localfs-cursor-test".to_string());
    let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
    let root = root_ref(&backend_id);

    let first_page = adapter.list_names(&root, None).await.expect("first page");
    assert_eq!(first_page.entries.len(), LOCAL_LIST_PAGE_SIZE);
    let cursor = first_page.next_cursor.expect("next cursor");
    assert!(cursor.0.starts_with(LOCAL_LIST_CURSOR_PREFIX));

    let second_page = adapter
        .list_names(&root, Some(cursor))
        .await
        .expect("second page");
    assert_eq!(second_page.entries.len(), 7);
    assert!(second_page.next_cursor.is_none());
}

#[tokio::test]
async fn abandoned_list_cursors_are_bounded() {
    let temp_dir = TempDir::new().expect("temp dir");
    create_flat_files(temp_dir.path(), LOCAL_LIST_PAGE_SIZE + 1).await;
    let backend_id = BackendId("localfs-cursor-bound-test".to_string());
    let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
    let root = root_ref(&backend_id);

    for _ in 0..(MAX_ACTIVE_LIST_CURSORS + 8) {
        let page = adapter.list_names(&root, None).await.expect("first page");
        assert!(page.next_cursor.is_some());
    }

    let registry = adapter.list_cursors.lock().await;
    assert!(registry.states.len() <= MAX_ACTIVE_LIST_CURSORS);
}

#[tokio::test]
async fn list_page_exactly_full_ends_without_a_next_cursor() {
    let temp_dir = TempDir::new().expect("temp dir");
    create_flat_files(temp_dir.path(), LOCAL_LIST_PAGE_SIZE).await;
    let backend_id = BackendId("localfs-page-boundary-test".to_string());
    let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
    let root = root_ref(&backend_id);

    let page = adapter.list_names(&root, None).await.expect("only page");
    assert_eq!(page.entries.len(), LOCAL_LIST_PAGE_SIZE);
    assert!(page.next_cursor.is_none());
}

#[test]
fn failed_local_file_type_lookup_is_inaccessible_and_unknown() {
    let backend_id = BackendId("localfs-unknown-type-test".to_string());
    let parent = StableId("parent".to_string());
    let path = Path::new("unknown-entry");
    let entry = local_name_entry(
        &backend_id,
        path,
        "unknown-entry".to_string(),
        &parent,
        "unknown-entry".to_string(),
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "file type unavailable",
        ))
        .into(),
        None,
    );
    let name = entry.name();

    assert!(!name.is_type_known);
    assert!(name.is_inaccessible);
    assert!(!name.is_dir);
    assert!(!name.is_symlink);
    assert_eq!(name.name, "unknown-entry");
}

#[cfg(unix)]
#[tokio::test]
async fn list_leaves_symlink_directory_kind_for_stat_hydration() {
    let temp_dir = TempDir::new().expect("temp dir");
    fs::create_dir(temp_dir.path().join("target-dir"))
        .await
        .expect("create target dir");
    std::os::unix::fs::symlink("target-dir", temp_dir.path().join("link-to-dir"))
        .expect("create symlink");

    let backend_id = BackendId("localfs-symlink-kind-test".to_string());
    let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
    let root = root_ref(&backend_id);

    let page = adapter.list_names(&root, None).await.expect("list root");
    let link_entry = page
        .entries
        .iter()
        .find(|entry| entry.name().name == "link-to-dir")
        .expect("symlink entry");

    assert!(link_entry.name().is_symlink);
    assert!(!link_entry.name().is_dir);
    assert_eq!(link_entry.metadata_level(), MetadataLevel::L0);
    assert!(
        iris_core_domain::types::list::ListEntry::from_listed_entry(link_entry.clone())
            .metadata_pending()
    );

    let metadata = adapter
        .stat(&link_entry.name().object_ref)
        .await
        .expect("stat symlink");
    assert!(metadata.is_dir);
    assert_eq!(metadata.size, None);
}

#[cfg(unix)]
#[tokio::test]
async fn permanent_delete_removes_links_but_never_their_targets() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let target_dir = temp_dir.path().join("target-dir");
    std::fs::create_dir(&target_dir).expect("create target dir");
    std::fs::write(target_dir.join("keep.txt"), b"keep").expect("write kept file");
    std::os::unix::fs::symlink("target-dir", temp_dir.path().join("dir-link")).expect("dir link");
    std::os::unix::fs::symlink("missing", temp_dir.path().join("dangling")).expect("dangling link");

    let backend_id = BackendId("localfs-delete-link-test".to_string());
    let adapter = LocalFsAdapter::new(temp_dir.path().to_path_buf(), backend_id.clone());
    for name in ["dir-link", "dangling"] {
        let object = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId(name.to_string()),
            },
            parent_stable_id: None,
            display_path: name.to_string(),
        };
        adapter
            .delete(&object, DeleteMode::Permanent)
            .await
            .unwrap_or_else(|error| panic!("delete {name}: {error}"));
        assert!(std::fs::symlink_metadata(temp_dir.path().join(name)).is_err());
    }

    assert!(target_dir.join("keep.txt").exists());
}

#[tokio::test]
async fn list_uses_path_keys_without_native_context() {
    use crate::localfs::move_pin::native_file_id;
    use iris_core_domain::backend_adapter::BackendAdapter;
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("a.txt"), b"a").unwrap();
    std::fs::write(temp.path().join("b.txt"), b"b").unwrap();
    std::fs::create_dir(temp.path().join("sub")).unwrap();
    std::fs::write(temp.path().join("sub").join("c.txt"), b"c").unwrap();
    let id = BackendId("list-native".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    let root = root_ref(&id);
    let page = adapter.list_names(&root, None).await.unwrap();
    assert!(!page.entries.is_empty());
    for entry in &page.entries {
        let name = &entry.name();
        let full = temp.path().join(&name.object_ref.display_path);
        // Directory-entry key: path-encoded, never the native file id.
        let expected_key = StableId(iris_platform_integration::staging::encode_path(&full));
        assert_eq!(
            name.object_ref.key.stable_id, expected_key,
            "listed {} must use its path-encoded entry key",
            name.name
        );
        assert!(
            !name.is_inaccessible,
            "accessible entry must not be marked inaccessible"
        );
        assert!(
            name.is_type_known,
            "listed {} must stay typed in the name-only fast path",
            name.name
        );
        // Name-only fast path: no listing carries a native identity, not
        // even regular files. `pin_move_source` captures the identity
        // from the pinned handle at pin time.
        assert!(
            native_file_id(&name.object_ref).is_none(),
            "listed {} must leave native context absent",
            name.name
        );
    }
    // Distinct files have distinct entry keys; same file re-listed is stable.
    let ids: Vec<_> = page
        .entries
        .iter()
        .map(|e| e.name().object_ref.key.stable_id.clone())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.dedup_by(|a, b| a.0 == b.0);
    assert_eq!(sorted.len(), ids.len(), "entry keys must distinguish files");
}

#[cfg(unix)]
#[tokio::test]
async fn list_distinguishes_hardlinks_and_symlinks_by_path_key() {
    use crate::localfs::move_pin::native_file_id;
    use iris_core_domain::backend_adapter::BackendAdapter;
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("regular.txt"), b"shared").unwrap();
    std::fs::hard_link(
        temp.path().join("regular.txt"),
        temp.path().join("hardlink.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink("regular.txt", temp.path().join("link.txt")).unwrap();
    std::os::unix::fs::symlink("missing-target", temp.path().join("dangling.txt")).unwrap();
    let id = BackendId("list-links".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    let page = adapter.list_names(&root_ref(&id), None).await.unwrap();
    assert_eq!(page.entries.len(), 4);
    let by_name = |name: &str| {
        page.entries
            .iter()
            .find(|entry| entry.name().name == name)
            .unwrap_or_else(|| panic!("listed {name}"))
            .name()
            .clone()
    };
    let regular = by_name("regular.txt");
    let hardlink = by_name("hardlink.txt");
    let link = by_name("link.txt");
    let dangling = by_name("dangling.txt");
    // Each directory entry has a distinct path-encoded key, even the two
    // names sharing one inode.
    let mut keys = vec![
        regular.object_ref.key.stable_id.clone(),
        hardlink.object_ref.key.stable_id.clone(),
        link.object_ref.key.stable_id.clone(),
        dangling.object_ref.key.stable_id.clone(),
    ];
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    keys.dedup_by(|a, b| a.0 == b.0);
    assert_eq!(keys.len(), 4, "entry keys must distinguish every name");
    // Name-only fast path: hardlink aliases keep distinct entry keys and
    // leave native context absent; the pin captures the native identity
    // from the handle at pin time instead of reading it from the listing.
    for listed in [&regular, &hardlink] {
        assert!(!listed.is_symlink, "{} must not be a symlink", listed.name);
        assert!(
            listed.is_type_known,
            "{} must stay typed in the name-only fast path",
            listed.name
        );
        assert!(
            !listed.is_inaccessible,
            "{} must not be marked inaccessible",
            listed.name
        );
        assert!(
            native_file_id(&listed.object_ref).is_none(),
            "{} must leave native context absent",
            listed.name
        );
    }
    assert!(!regular.is_symlink);
    assert!(!hardlink.is_symlink);
    // Symlinks (including the dangling link) stay symlinks from the
    // no-follow file type, with no native context and distinct keys.
    for listed in [&link, &dangling] {
        assert!(listed.is_symlink, "{} must stay a symlink", listed.name);
        assert!(
            !listed.is_inaccessible,
            "{} must not be marked inaccessible",
            listed.name
        );
        assert!(
            native_file_id(&listed.object_ref).is_none(),
            "{} must not carry a native identity",
            listed.name
        );
    }
}

#[test]
fn adapter_retains_trusted_root_identity_at_selection() {
    let temp = TempDir::new().unwrap();
    let id = BackendId("root-id".into());
    // Existing root: trusted native identity is retained.
    std::fs::write(temp.path().join("x"), b"x").unwrap();
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    let expected = get_stable_id(temp.path()).unwrap();
    assert_eq!(adapter.pinned_root_id, Some(expected));
    // Missing root: no trusted identity, pin still fails closed later.
    let missing = temp.path().join("missing-root");
    let adapter_missing = LocalFsAdapter::new(missing, id.clone());
    assert_eq!(adapter_missing.pinned_root_id, None);
}

#[cfg(not(windows))]
#[tokio::test]
async fn move_source_pin_stays_disabled_and_fails_closed_off_ntfs() {
    use crate::localfs::move_pin::native_file_context;
    use iris_core_domain::backend_adapter::BackendAdapter;
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("file"), b"data").unwrap();
    let id = BackendId("pin-disabled".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    // Capabilities remain disabled: no cross-backend Move is claimed.
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);
    // Directory-entry key with the native identity only in context.
    let path_key = StableId(iris_platform_integration::staging::encode_path(
        &temp.path().join("file"),
    ));
    let native = get_stable_id(&temp.path().join("file")).unwrap();
    let source = ObjectRef {
        context: Some(native_file_context(native)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: id.clone(),
            stable_id: path_key,
        },
        parent_stable_id: None,
        display_path: "file".to_string(),
    };
    // A contextless path-key ref reaches the platform pin: the actual
    // identity is captured from the final no-follow handle at pin time.
    let bare = ObjectRef {
        context: None,
        ..source.clone()
    };
    #[cfg(not(windows))]
    assert!(
        matches!(
            adapter.pin_move_source(&bare).await,
            Err(BackendError::Unsupported {
                operation: "pin immutable move source"
            })
        ),
        "contextless pin must reach the platform pin"
    );
    #[cfg(windows)]
    let _ = adapter.pin_move_source(&bare).await;
    // A foreign nonempty context is never trusted as an identity.
    let foreign_pin = ObjectRef {
        context: Some(iris_core_domain::types::object::ObjectContext::new(
            "not-a-pin".to_string(),
        )),
        ..source.clone()
    };
    assert!(
        matches!(
            adapter.pin_move_source(&foreign_pin).await,
            Err(BackendError::Unsupported {
                operation: "pin immutable move source with foreign context"
            })
        ),
        "pin with foreign context must fail closed"
    );
    // A shared native ID is insufficient when the ObjectKey names a
    // different directory entry: bind the path-key to the displayed path.
    // The hardlink listing fixture keeps distinct entry keys with native
    // context absent; the pin captures the identity from the handle and
    // still binds it to the requested path.
    let mismatched_entry = ObjectRef {
        display_path: "alias".to_string(),
        ..source.clone()
    };
    assert!(matches!(
        adapter.pin_move_source(&mismatched_entry).await,
        Err(BackendError::Unsupported {
            operation: "local move source entry key does not match its path"
        })
    ));
    // Off Windows (or off NTFS) the pin fails closed without deleting.
    let pinned = adapter.pin_move_source(&source).await;
    #[cfg(not(windows))]
    assert!(
        matches!(
            pinned,
            Err(BackendError::Unsupported {
                operation: "pin immutable move source"
            })
        ),
        "non-Windows pin must fail closed: {pinned:?}"
    );
    #[cfg(windows)]
    let _ = pinned;
    assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"data");
    // Foreign context types are not pins: path operations still apply,
    // while pin lifecycle methods fail closed.
    let unbound = ObjectRef {
        context: Some(iris_core_domain::types::object::ObjectContext::new(
            "not-a-pin".to_string(),
        )),
        ..source.clone()
    };
    assert!(adapter.stat(&unbound).await.is_ok());
    assert!(adapter.delete_pinned_move_source(&unbound).await.is_err());
    assert!(adapter.release_move_source_pin(&unbound).await.is_err());
}
