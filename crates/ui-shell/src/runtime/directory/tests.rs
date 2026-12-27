use super::*;

#[test]
fn remote_breadcrumbs_preserve_ancestor_object_context() {
    use iris_core_domain::types::object::ObjectContext;

    let runtime = AppRuntime::initialize();
    let backend_id = BackendId("breadcrumb-drive".into());
    let root_id = StableId("root".into());
    let folder_id = StableId("folder".into());
    let child_id = StableId("child".into());
    let folder_context = ObjectContext::new(String::from("folder-resource-key"));
    let child_context = ObjectContext::new(String::from("child-resource-key"));
    {
        let mut known = runtime
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let paths = known.entry(backend_id.clone()).or_default();
        paths.remember_listed("folder", &folder_id, &root_id, Some(&folder_context));
        paths.remember_listed("folder/child", &child_id, &folder_id, Some(&child_context));
    }
    let child = Arc::new(ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: child_id,
        },
        parent_stable_id: Some(folder_id),
        display_path: runtime.absolute_display_path(&backend_id, "folder/child"),
        local_path_is_lossy: false,
        context: Some(child_context),
    });

    let breadcrumbs = runtime.breadcrumbs_for_directory(&DirectoryTarget::Object(child));
    let DirectoryTarget::Object(folder) = &breadcrumbs[1].target else {
        panic!("remote folder breadcrumb should have an exact object reference");
    };
    assert_eq!(
        folder
            .context
            .as_ref()
            .and_then(|context| context.downcast_ref::<String>())
            .map(String::as_str),
        Some("folder-resource-key")
    );
}

#[cfg(unix)]
#[test]
fn local_breadcrumbs_start_at_the_root() {
    assert_eq!(
        local_breadcrumbs(Path::new("/Users/me"))
            .into_iter()
            .map(|segment| (segment.name, segment.target.display_path().to_owned()))
            .collect::<Vec<_>>(),
        vec![
            ("/".to_string(), "/".to_string()),
            ("Users".to_string(), "/Users".to_string()),
            ("me".to_string(), "/Users/me".to_string()),
        ]
    );
}

#[cfg(windows)]
#[test]
fn local_breadcrumbs_start_at_the_drive() {
    assert_eq!(
        local_breadcrumbs(Path::new(r"C:\Users"))
            .into_iter()
            .map(|segment| (segment.name, segment.target.display_path().to_owned()))
            .collect::<Vec<_>>(),
        vec![
            ("C:".to_string(), r"C:\".to_string()),
            ("Users".to_string(), r"C:\Users".to_string()),
        ]
    );
}

#[cfg(windows)]
#[test]
fn local_breadcrumbs_merges_root_into_the_drive_crumb() {
    assert_eq!(
        local_breadcrumbs(Path::new(r"C:\"))
            .into_iter()
            .map(|segment| (segment.name, segment.target.display_path().to_owned()))
            .collect::<Vec<_>>(),
        vec![("C:".to_string(), r"C:\".to_string())]
    );
}

#[tokio::test]
async fn batch_stat_pairs_files_folders_and_errors_with_their_objects() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_path = temp.path().join("file.txt");
    let dir_path = temp.path().join("folder");
    std::fs::write(&file_path, b"contents").expect("write file");
    std::fs::create_dir(&dir_path).expect("create dir");

    let runtime = AppRuntime::initialize_in(temp.path());
    let missing = temp.path().join("missing");
    let objects = [&file_path, &missing, &dir_path]
        .map(|path| crate::test_support::local_object_ref(&path.to_string_lossy()));
    let results = runtime
        .stat_objects(objects.to_vec(), &runtime.backend_error_guidance())
        .await;
    assert_eq!(results.len(), objects.len());
    let metadata = |index: usize| {
        &results
            .iter()
            .find(|(object, _)| object.key == objects[index].key)
            .expect("missing stat result")
            .1
    };
    assert!(metadata(1).is_err());
    let file_metadata = metadata(0).as_ref().expect("file metadata");
    assert!(!file_metadata.is_dir);
    assert_eq!(file_metadata.size, Some(8));
    assert_eq!(file_metadata.level, MetadataLevel::L1);

    let dir_metadata = metadata(2).as_ref().expect("dir metadata");
    assert!(dir_metadata.is_dir);
    assert_eq!(dir_metadata.size, None);
    assert_eq!(dir_metadata.level, MetadataLevel::L1);
}

#[test]
fn record_directory_snapshot_persists_complete_item_count() {
    let runtime = AppRuntime::initialize();
    let backend_id = BackendId("snapshot-test".to_string());
    let stable_id = StableId(format!(
        "dir-{}",
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos()
    ));

    runtime.record_directory_snapshot(&backend_id, &stable_id, 7, true);

    let snapshot = runtime
        .catalog()
        .get_snapshot(&backend_id.0, &stable_id.0)
        .expect("load snapshot")
        .expect("snapshot exists");
    assert_eq!(snapshot.item_count, 7);
    assert!(snapshot.is_complete);
}

#[test]
fn cancelled_snapshot_write_reclaims_its_staging_rows() {
    let runtime = AppRuntime::initialize();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_string_lossy().to_string();
    let backend_id = runtime.backend_id_for_path(temp.path());
    let parent_stable_id = runtime.stable_id_for_path(temp.path());
    let entry = iris_core_domain::types::list::ListEntry {
        object_ref: ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("pending-id".to_string()),
            },
            parent_stable_id: Some(parent_stable_id.clone()),
            display_path: temp
                .path()
                .join("pending.txt")
                .to_string_lossy()
                .to_string(),
        },
        sort_name_key: iris_core_domain::types::list::ListEntry::sort_name_key_for("pending.txt"),
        sort_extension_key: iris_core_domain::types::list::ListEntry::sort_extension_key_for(
            "pending.txt",
        ),
        name: "pending.txt".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(1),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
        annotation: None,
    };
    let mut write = runtime
        .begin_directory_snapshot_for_path(&root)
        .expect("snapshot generation");
    let generation = write.generation;
    assert!(write.push(&entry));
    assert!(write.flush());
    drop(write);

    // Generations come from a durable counter and are never reused. A cancelled write
    // leaves no committed listing behind, and the next write still gets a fresh number.
    assert!(runtime
        .catalog()
        .get_snapshot_entries(&backend_id.0, &parent_stable_id.0)
        .expect("catalog read")
        .is_none_or(|entries| entries.is_empty()));
    let next = runtime
        .begin_directory_snapshot_for_path(&root)
        .expect("next snapshot generation");
    assert!(next.generation > generation);
    drop(next);
}

#[test]
fn cached_s3_entries_restore_size_hints_into_object_context() {
    let runtime = AppRuntime::initialize();
    let backend_id = BackendId("s3:test".into());
    let parent_stable_id = StableId("root".into());
    let key = ObjectKey {
        backend_id: backend_id.clone(),
        stable_id: parent_stable_id.clone(),
    };
    let mut entry = iris_core_domain::types::list::ListEntry::new(
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("source".into()),
            },
            parent_stable_id: Some(parent_stable_id.clone()),
            display_path: "/synthetic/source.txt".into(),
        },
        "source.txt".into(),
        false,
    );
    entry.metadata_level = MetadataLevel::L1;
    entry.size = Some(12);
    let mut write = runtime
        .begin_directory_snapshot(&backend_id, &parent_stable_id)
        .expect("snapshot generation");
    assert!(write.push(&entry));
    assert!(write.complete());

    let cached_entries = runtime.cached_entries_for_key(&key, true);
    let [cached] = cached_entries.as_slice() else {
        panic!("expected one cached entry");
    };
    assert_eq!(
        cached
            .object_ref
            .context
            .as_ref()
            .and_then(|context| {
                context.downcast_ref::<iris_core_domain::types::object::ObjectSizeHint>()
            })
            .map(|hint| hint.0),
        Some(12)
    );
}

#[test]
fn cached_directory_entries_restore_completed_generation_and_filter_hidden_items() {
    let runtime = AppRuntime::initialize();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_string_lossy().to_string();
    let backend_id = runtime.backend_id_for_path(temp.path());
    let parent_stable_id = runtime.stable_id_for_path(temp.path());
    let entry = |name: &str, stable_id: &str| iris_core_domain::types::list::ListEntry {
        object_ref: ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId(stable_id.to_string()),
            },
            parent_stable_id: Some(parent_stable_id.clone()),
            display_path: temp.path().join(name).to_string_lossy().to_string(),
        },
        sort_name_key: iris_core_domain::types::list::ListEntry::sort_name_key_for(name),
        sort_extension_key: iris_core_domain::types::list::ListEntry::sort_extension_key_for(name),
        name: name.to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(12),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
        annotation: None,
    };
    let entries = [
        entry("visible.txt", "visible-id"),
        entry(".hidden", "hidden-id"),
    ];
    let mut write = runtime
        .begin_directory_snapshot_for_path(&root)
        .expect("snapshot generation");
    assert!(entries.iter().all(|entry| write.push(entry)));
    assert!(write.complete());
    let key = ObjectKey {
        backend_id: backend_id.clone(),
        stable_id: parent_stable_id.clone(),
    };
    assert!(runtime.has_recent_complete_directory_snapshot(&key));

    let visible = runtime.cached_directory_entries(&root, false);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].name, "visible.txt");
    assert_eq!(visible[0].size, Some(12));
    assert!(visible[0].object_ref.context.is_none());

    let all = runtime.cached_directory_entries(&root, true);
    assert_eq!(all.len(), 2);

    let mut snapshot = runtime
        .catalog()
        .get_snapshot(&backend_id.0, &parent_stable_id.0)
        .expect("load snapshot")
        .expect("snapshot exists");
    snapshot.snapshot_at =
        SystemTime::now() - DIRECTORY_SNAPSHOT_FAST_PATH_TTL - Duration::from_secs(1);
    runtime
        .catalog()
        .upsert_snapshot(&snapshot)
        .expect("age snapshot");
    assert!(!runtime.has_recent_complete_directory_snapshot(&key));
}

#[test]
fn drive_ordinary_snapshot_fast_path_reuses_matching_prefix() {
    use iris_catalog::repository::CachedDirectoryEntry;

    let runtime = AppRuntime::initialize();
    let backend_id = BackendId("google-drive:test".to_string());
    let folder = StableId("folder-id".to_string());
    let empty = StableId("empty-id".to_string());
    let parent_row = |stable_id: &str, path: &str, name: &str| CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: stable_id.to_string(),
        display_path: path.to_string(),
        name: name.to_string(),
        is_dir: true,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let root_rows = [
        parent_row("folder-id", "/Drive/Folder", "Folder"),
        parent_row("empty-id", "/Drive/Empty", "Empty"),
    ];
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, "root")
        .expect("begin root snapshot");
    runtime
        .catalog()
        .append_snapshot_entries(&backend_id.0, "root", generation, &root_rows)
        .expect("append root folders");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, "root", generation)
        .expect("complete root snapshot");
    let folder_object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: folder.clone(),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: "/Drive/Folder".to_string(),
        context: None,
        local_path_is_lossy: false,
    };
    let child = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "child-id".to_string(),
        display_path: "/Drive/Folder/Child.txt".to_string(),
        name: "Child.txt".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(1),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, &folder.0)
        .expect("begin folder snapshot");
    runtime
        .catalog()
        .append_snapshot_entries(&backend_id.0, &folder.0, generation, &[child])
        .expect("append folder child");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, &folder.0, generation)
        .expect("complete folder snapshot");
    assert!(!runtime.drive_directory_needs_revalidation(&folder_object));
    assert!(runtime.has_recent_complete_directory_snapshot_for_object(&folder_object));
    let cached = runtime.cached_entries_for_object(&folder_object, true);
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].name, "Child.txt");

    // An ordinary empty folder keeps the fast path: no rows to mismatch and no
    // alias to force revalidation.
    let empty_object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: empty.clone(),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: "/Drive/Empty".to_string(),
        context: None,
        local_path_is_lossy: false,
    };
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, &empty.0)
        .expect("begin empty snapshot");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, &empty.0, generation)
        .expect("complete empty snapshot");
    assert!(!runtime.drive_directory_needs_revalidation(&empty_object));
    assert!(runtime.has_recent_complete_directory_snapshot_for_object(&empty_object));
    assert!(runtime
        .cached_entries_for_object(&empty_object, true)
        .is_empty());
}

#[test]
fn drive_shortcut_alias_bypasses_stale_snapshot_and_prefix_mismatch_revalidates() {
    use iris_catalog::repository::CachedDirectoryEntry;

    let runtime = AppRuntime::initialize();
    let backend_id = BackendId("google-drive:test".to_string());
    // The parent snapshot holds the exact alias row (`is_symlink && is_dir`).
    let alias_row = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "alias-id".to_string(),
        display_path: "/Drive/Alias".to_string(),
        name: "Alias".to_string(),
        is_dir: true,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: true,
        symlink_target: None,
        is_inaccessible: false,
    };
    let physical_row = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "physical-id".to_string(),
        display_path: "/Drive/Folder".to_string(),
        name: "Folder".to_string(),
        is_dir: true,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, "root")
        .expect("begin parent snapshot");
    runtime
        .catalog()
        .append_snapshot_entries(
            &backend_id.0,
            "root",
            generation,
            &[alias_row, physical_row],
        )
        .expect("append parent rows");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, "root", generation)
        .expect("complete parent snapshot");
    // The alias target contents are stale as soon as the shortcut retargets.
    let stale_child = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "child-id".to_string(),
        display_path: "/Drive/Alias/Child.txt".to_string(),
        name: "Child.txt".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(1),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, "alias-id")
        .expect("begin alias snapshot");
    runtime
        .catalog()
        .append_snapshot_entries(&backend_id.0, "alias-id", generation, &[stale_child])
        .expect("append stale child");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, "alias-id", generation)
        .expect("complete alias snapshot");
    let alias_object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("alias-id".to_string()),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: "/Drive/Alias".to_string(),
        context: None,
        local_path_is_lossy: false,
    };
    assert!(runtime.drive_directory_needs_revalidation(&alias_object));
    assert!(!runtime.has_recent_complete_directory_snapshot_for_object(&alias_object));
    assert!(runtime
        .cached_entries_for_object(&alias_object, true)
        .is_empty());

    // A physical folder reached through another alias must not reuse rows stored
    // under a different logical prefix.
    let mismatched_child = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "other-child".to_string(),
        display_path: "/Drive/Other/Child.txt".to_string(),
        name: "Child.txt".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(1),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = runtime
        .catalog()
        .begin_snapshot_generation(&backend_id.0, "physical-id")
        .expect("begin physical snapshot");
    runtime
        .catalog()
        .append_snapshot_entries(
            &backend_id.0,
            "physical-id",
            generation,
            &[mismatched_child],
        )
        .expect("append mismatched child");
    runtime
        .catalog()
        .complete_snapshot_generation(&backend_id.0, "physical-id", generation)
        .expect("complete physical snapshot");
    let physical_object = ObjectRef {
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("physical-id".to_string()),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: "/Drive/Folder".to_string(),
        context: None,
        local_path_is_lossy: false,
    };
    assert!(!runtime.drive_directory_needs_revalidation(&physical_object));
    assert!(!runtime.has_recent_complete_directory_snapshot_for_object(&physical_object));
    assert!(runtime
        .cached_entries_for_object(&physical_object, true)
        .is_empty());
    assert!(!runtime
        .known_remote_paths
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&backend_id)
        .is_some_and(|paths| paths.paths().any(|path| path == "/Drive/Other/Child.txt")));
}

#[test]
fn path_completion_candidates_include_catalog_prefix_matches() {
    let runtime = AppRuntime::initialize();
    let unique = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_nanos();
    let root = format!("/tmp/iris-path-completion-{unique}");
    let child = format!("{root}/child");
    runtime
        .catalog()
        .upsert_object(&CachedObject {
            backend_id: "local".to_string(),
            stable_id: format!("path-completion-{unique}"),
            display_path: child.clone(),
            size: None,
            mtime: None,
            content_type: None,
            etag: None,
            cached_level: MetadataLevel::L1,
            last_accessed: SystemTime::now(),
        })
        .expect("catalog object insert");

    let candidates = runtime.path_completion_candidates(&format!("{root}/ch"), &root, 8);

    assert!(candidates.contains(&child));
}
