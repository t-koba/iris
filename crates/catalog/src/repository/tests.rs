use super::*;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

mod snapshot;

#[test]
fn test_upsert_and_get_object() {
    let repo = CatalogRepository::open_in_memory().unwrap();

    let obj = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "inode-123".to_string(),
        display_path: "photos/img001.jpg".to_string(),
        size: Some(1024),
        mtime: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1700000000)),
        content_type: Some("image/jpeg".to_string()),
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    };

    repo.upsert_object(&obj).unwrap();
    let loaded = repo.get_object("local-1", "inode-123").unwrap().unwrap();
    assert_eq!(loaded.display_path, "photos/img001.jpg");
    assert_eq!(loaded.size, Some(1024));
}

#[test]
fn batch_upsert_persists_all_objects_and_updates_existing_rows() {
    let repo = CatalogRepository::open_in_memory().unwrap();
    let object = |stable_id: &str, size: u64| CachedObject {
        backend_id: "remote".to_string(),
        stable_id: stable_id.to_string(),
        display_path: format!("folder/{stable_id}"),
        size: Some(size),
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    };

    repo.upsert_objects(&[object("one", 1), object("two", 2)])
        .unwrap();
    repo.upsert_objects(&[object("one", 10)]).unwrap();

    assert_eq!(
        repo.get_object("remote", "one").unwrap().unwrap().size,
        Some(10)
    );
    assert_eq!(
        repo.get_object("remote", "two").unwrap().unwrap().size,
        Some(2)
    );
}

#[test]
fn test_delete_object() {
    let repo = CatalogRepository::open_in_memory().unwrap();

    let obj = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "inode-456".to_string(),
        display_path: "file.txt".to_string(),
        size: Some(100),
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L0,
        last_accessed: SystemTime::now(),
    };

    repo.upsert_object(&obj).unwrap();
    assert!(repo.delete_object("local-1", "inode-456").unwrap());
    assert!(repo.get_object("local-1", "inode-456").unwrap().is_none());
}

#[test]
fn test_thumbnail_crud() {
    let repo = CatalogRepository::open_in_memory().unwrap();

    let obj = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "inode-789".to_string(),
        display_path: "photo.jpg".to_string(),
        size: Some(5000),
        mtime: None,
        content_type: Some("image/jpeg".to_string()),
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    };
    repo.upsert_object(&obj).unwrap();

    let entry = ThumbnailEntry {
        backend_id: "local-1".to_string(),
        stable_id: "inode-789".to_string(),
        dimension: 256,
        format: ImageFormat::Jpeg,
        cache_file_path: PathBuf::from("/cache/thumb/789_256.jpg"),
        byte_size: 32_768,
        generated_at: SystemTime::now(),
        source_size: Some(5_000),
        source_mtime: None,
        source_etag: None,
    };

    repo.upsert_thumbnail(&entry).unwrap();
    let loaded = repo
        .get_thumbnail("local-1", "inode-789", 256)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.format, ImageFormat::Jpeg);
    assert_eq!(
        loaded.cache_file_path,
        PathBuf::from("/cache/thumb/789_256.jpg")
    );
    assert_eq!(loaded.byte_size, 32_768);
    assert_eq!(loaded.source_size, Some(5_000));

    let list = repo.list_thumbnails("local-1", "inode-789").unwrap();
    assert_eq!(list.len(), 1);
}

#[test]
fn test_rebind_display_path_prefix_updates_descendants() {
    let repo = CatalogRepository::open_in_memory().unwrap();
    let now = SystemTime::now();
    let parent = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "dir-1".to_string(),
        display_path: "/old".to_string(),
        size: None,
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: now,
    };
    let child = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "file-1".to_string(),
        display_path: "/old/file.jpg".to_string(),
        size: Some(1),
        mtime: None,
        content_type: Some("image/jpeg".to_string()),
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: now,
    };
    repo.upsert_object(&parent).unwrap();
    repo.upsert_object(&child).unwrap();

    let updated = repo
        .rebind_display_path_prefix("local-1", "/old", "/new")
        .unwrap();

    assert_eq!(updated, 2);
    assert_eq!(
        repo.get_object("local-1", "dir-1")
            .unwrap()
            .unwrap()
            .display_path,
        "/new"
    );
    assert_eq!(
        repo.get_object("local-1", "file-1")
            .unwrap()
            .unwrap()
            .display_path,
        "/new/file.jpg"
    );
}

#[test]
fn list_object_display_paths_by_prefix_limits_ordered_matches() {
    let repo = CatalogRepository::open_in_memory().unwrap();
    let now = SystemTime::now();
    for (stable_id, display_path) in [
        ("dir-1", "/photos"),
        ("file-1", "/photos/a.jpg"),
        ("file-2", "/photos/b.jpg"),
        ("file-3", "/photoshoot/c.jpg"),
    ] {
        repo.upsert_object(&CachedObject {
            backend_id: "local-1".to_string(),
            stable_id: stable_id.to_string(),
            display_path: display_path.to_string(),
            size: None,
            mtime: None,
            content_type: None,
            etag: None,
            cached_level: MetadataLevel::L1,
            last_accessed: now,
        })
        .unwrap();
    }

    let matches = repo
        .list_object_display_paths_by_prefix("local-1", "/photos", 3)
        .unwrap();

    assert_eq!(
        matches,
        vec![
            "/photos".to_string(),
            "/photos/a.jpg".to_string(),
            "/photos/b.jpg".to_string()
        ]
    );
}

#[test]
fn reconcile_object_path_updates_only_the_exact_stable_id() {
    let repo = CatalogRepository::open_in_memory().unwrap();
    let now = SystemTime::now();
    let object = |stable_id: &str, display_path: &str| CachedObject {
        backend_id: "remote-1".to_string(),
        stable_id: stable_id.to_string(),
        display_path: display_path.to_string(),
        size: None,
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: now,
    };
    // Same display path under two distinct stable IDs (duplicate folders).
    repo.upsert_object(&object("a", "/virtual/same")).unwrap();
    repo.upsert_object(&object("b", "/virtual/same")).unwrap();
    repo.upsert_object(&object("a-child", "/virtual/same/leaf"))
        .unwrap();
    repo.upsert_object(&object("b-child", "/virtual/same/leaf"))
        .unwrap();

    // Rebind only the exact source ID; the same-path sibling is untouched.
    repo.reconcile_object_path("remote-1", "a", "/virtual/same", Some("/virtual/renamed"))
        .unwrap();
    repo.reconcile_object_path(
        "remote-1",
        "a-child",
        "/virtual/same/leaf",
        Some("/virtual/renamed/leaf"),
    )
    .unwrap();
    assert_eq!(
        repo.get_object("remote-1", "a")
            .unwrap()
            .unwrap()
            .display_path,
        "/virtual/renamed"
    );
    assert_eq!(
        repo.get_object("remote-1", "a-child")
            .unwrap()
            .unwrap()
            .display_path,
        "/virtual/renamed/leaf"
    );
    assert_eq!(
        repo.get_object("remote-1", "b")
            .unwrap()
            .unwrap()
            .display_path,
        "/virtual/same"
    );
    assert_eq!(
        repo.get_object("remote-1", "b-child")
            .unwrap()
            .unwrap()
            .display_path,
        "/virtual/same/leaf"
    );

    // A stale old path never rewrites the cached row.
    repo.reconcile_object_path("remote-1", "b", "/virtual/stale", Some("/virtual/other"))
        .unwrap();
    assert_eq!(
        repo.get_object("remote-1", "b")
            .unwrap()
            .unwrap()
            .display_path,
        "/virtual/same"
    );
}

#[test]
fn reconcile_object_path_deletes_only_the_exact_stable_id() {
    let dir = tempdir().unwrap();
    let cache_dir = dir.path().join("thumbnail-cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let repo = CatalogRepository::open_in_memory_with_thumbnail_cache_dir(&cache_dir).unwrap();
    let now = SystemTime::now();
    let object = |stable_id: &str, display_path: &str| CachedObject {
        backend_id: "remote-1".to_string(),
        stable_id: stable_id.to_string(),
        display_path: display_path.to_string(),
        size: None,
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: now,
    };
    repo.upsert_object(&object("a", "/virtual/same")).unwrap();
    repo.upsert_object(&object("b", "/virtual/same")).unwrap();
    for stable_id in ["a", "b"] {
        let thumb_path = cache_dir.join(format!("{stable_id}-thumb.jpg"));
        std::fs::write(&thumb_path, b"thumb").unwrap();
        repo.upsert_thumbnail(&ThumbnailEntry {
            backend_id: "remote-1".to_string(),
            stable_id: stable_id.to_string(),
            dimension: 256,
            format: ImageFormat::Jpeg,
            cache_file_path: thumb_path,
            byte_size: 5,
            generated_at: now,
            source_size: None,
            source_mtime: None,
            source_etag: None,
        })
        .unwrap();
    }

    // Retire only the exact old subtree; the sibling keeps its row and thumbnail.
    assert!(repo
        .reconcile_object_path("remote-1", "a", "/virtual/same", None)
        .unwrap());
    assert!(repo.get_object("remote-1", "a").unwrap().is_none());
    assert!(repo
        .get_object("remote-1", "b")
        .unwrap()
        .is_some_and(|object| object.display_path == "/virtual/same"));
    assert!(repo.get_thumbnail("remote-1", "a", 256).unwrap().is_none());
    assert!(!cache_dir.join("a-thumb.jpg").exists());
    assert!(repo.get_thumbnail("remote-1", "b", 256).unwrap().is_some());
    assert!(cache_dir.join("b-thumb.jpg").exists());

    // A database path outside the cache is never unlinked.
    repo.upsert_object(&object("c", "/virtual/outside"))
        .unwrap();
    let outside_path = dir.path().join("outside-thumb.jpg");
    std::fs::write(&outside_path, b"thumb").unwrap();
    repo.upsert_thumbnail(&ThumbnailEntry {
        backend_id: "remote-1".to_string(),
        stable_id: "c".to_string(),
        dimension: 256,
        format: ImageFormat::Jpeg,
        cache_file_path: outside_path.clone(),
        byte_size: 5,
        generated_at: now,
        source_size: None,
        source_mtime: None,
        source_etag: None,
    })
    .unwrap();
    assert!(repo
        .reconcile_object_path("remote-1", "c", "/virtual/outside", None)
        .unwrap());
    assert!(repo.get_thumbnail("remote-1", "c", 256).unwrap().is_none());
    assert!(outside_path.exists());

    // A mismatched old path never deletes.
    assert!(!repo
        .reconcile_object_path("remote-1", "b", "/virtual/stale", None)
        .unwrap());
    assert!(repo.get_object("remote-1", "b").unwrap().is_some());
}

#[test]
fn invalidate_snapshots_retires_only_exact_directory_ids() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let snapshot = |dir_stable_id: &str| DirectorySnapshot {
        backend_id: "remote-1".to_string(),
        dir_stable_id: dir_stable_id.to_string(),
        generation: 1,
        item_count: 1,
        snapshot_at: SystemTime::now(),
        is_complete: true,
    };
    for dir_stable_id in ["a", "b", "a-child"] {
        repo.upsert_snapshot(&snapshot(dir_stable_id)).unwrap();
    }
    // Committed entries for the retired IDs are removed without touching siblings.
    for dir_stable_id in ["a", "b"] {
        let generation = repo
            .begin_snapshot_generation("remote-1", dir_stable_id)
            .unwrap();
        repo.append_snapshot_entries(
            "remote-1",
            dir_stable_id,
            generation,
            &[CachedDirectoryEntry {
                local_path_is_lossy: false,
                stable_id: format!("{dir_stable_id}-child"),
                display_path: format!("/virtual/{dir_stable_id}/leaf"),
                name: "leaf".to_string(),
                is_dir: true,
                is_type_known: true,
                metadata_level: MetadataLevel::L1,
                size: None,
                mtime: None,
                ctime: None,
                is_symlink: false,
                symlink_target: None,
                is_inaccessible: false,
            }],
        )
        .unwrap();
        repo.complete_snapshot_generation("remote-1", dir_stable_id, generation)
            .unwrap();
    }
    assert!(repo
        .get_snapshot_entries("remote-1", "a")
        .unwrap()
        .is_some());
    assert!(repo
        .get_snapshot_entries("remote-1", "b")
        .unwrap()
        .is_some());
    // In-flight staging for the same backend is seeded alongside committed rows.
    let in_flight = repo.begin_snapshot_generation("remote-1", "a").unwrap();
    repo.append_snapshot_entries(
        "remote-1",
        "a",
        in_flight,
        &[CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "a-child".to_string(),
            display_path: "/virtual/same/leaf".to_string(),
            name: "leaf".to_string(),
            is_dir: true,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        }],
    )
    .unwrap();
    repo.invalidate_snapshots("remote-1", ["a", "a-child"])
        .unwrap();
    assert!(repo.get_snapshot("remote-1", "a").unwrap().is_none());
    assert!(repo
        .get_snapshot_entries("remote-1", "a")
        .unwrap()
        .is_none());
    assert!(repo.get_snapshot("remote-1", "a-child").unwrap().is_none());
    assert!(repo.get_snapshot("remote-1", "b").unwrap().is_some());
    assert!(repo
        .get_snapshot_entries("remote-1", "b")
        .unwrap()
        .is_some());
    // The retired in-flight generation is gone; completing it fails closed.
    assert!(repo
        .complete_snapshot_generation("remote-1", "a", in_flight)
        .is_err());
}

#[test]
fn cached_subtree_follows_exact_snapshot_parent_ids() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let mut repo = CatalogRepository::open(&db_path).unwrap();
    let backend = "remote-1";
    let entry = |stable_id: &str, path: &str, is_dir: bool| CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: stable_id.to_string(),
        display_path: path.to_string(),
        name: path.rsplit('/').next().unwrap().to_string(),
        is_dir,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    for (backend, parent, children) in [
        (
            backend,
            "a",
            vec![entry("a-child", "/virtual/same/leaf", true)],
        ),
        (
            backend,
            "a-child",
            vec![
                entry("a", "/virtual/same", true), // Cycle back to the root.
                entry("a-file", "/virtual/same/leaf/file.txt", false),
            ],
        ),
        (
            backend,
            "b",
            vec![entry("b-child", "/virtual/same/leaf", true)],
        ),
        (
            "remote-2",
            "a",
            vec![entry("other-child", "/virtual/same/leaf", true)],
        ),
        (
            backend,
            "a-file",
            vec![entry("unreachable", "/file/child", false)],
        ),
        (
            backend,
            "staged-dir",
            vec![entry("staged-child", "/staged/child", false)],
        ),
    ] {
        let generation = repo.begin_snapshot_generation(backend, parent).unwrap();
        repo.append_snapshot_entries(backend, parent, generation, &children)
            .unwrap();
        repo.complete_snapshot_generation(backend, parent, generation)
            .unwrap();
    }
    let in_flight = repo.begin_snapshot_generation(backend, "a").unwrap();
    repo.append_snapshot_entries(
        backend,
        "a",
        in_flight,
        &[
            entry("a-child", "/virtual/same/leaf", false), // Same ID, conflicting type.
            entry("staged-dir", "/staged", true),
        ],
    )
    .unwrap();
    repo.upsert_object(&CachedObject {
        backend_id: backend.into(),
        stable_id: "a-child".into(),
        display_path: "/cached/leaf".into(),
        size: None,
        mtime: None,
        content_type: None,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    })
    .unwrap();

    let mut subtree = repo.cached_subtree(backend, "a").unwrap();
    subtree.sort_unstable();
    let committed = [
        ("a".into(), None),
        ("a-child".into(), Some("/cached/leaf".into())),
        ("a-file".into(), None),
    ];
    assert_eq!(
        subtree,
        [
            committed.as_slice(),
            &[("staged-child".into(), None), ("staged-dir".into(), None)]
        ]
        .concat()
    );

    let other = CatalogRepository::open(&db_path).unwrap();
    let mut subtree = other.cached_subtree(backend, "a").unwrap();
    subtree.sort_unstable();
    assert_eq!(subtree, committed);
}

#[test]
fn test_delete_objects_by_display_path_prefix_removes_thumbnail_files() {
    let dir = tempdir().unwrap();
    let cache_dir = dir.path().join("thumbnail-cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let repo = CatalogRepository::open_in_memory_with_thumbnail_cache_dir(&cache_dir).unwrap();
    let now = SystemTime::now();
    let obj = CachedObject {
        backend_id: "local-1".to_string(),
        stable_id: "file-2".to_string(),
        display_path: "/gone/file.jpg".to_string(),
        size: Some(10),
        mtime: None,
        content_type: Some("image/jpeg".to_string()),
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: now,
    };
    repo.upsert_object(&obj).unwrap();

    let thumb_path = cache_dir.join("gone-thumb.jpg");
    std::fs::write(&thumb_path, b"thumb").unwrap();
    repo.upsert_thumbnail(&ThumbnailEntry {
        backend_id: "local-1".to_string(),
        stable_id: "file-2".to_string(),
        dimension: 256,
        format: ImageFormat::Jpeg,
        cache_file_path: thumb_path.clone(),
        byte_size: 5,
        generated_at: now,
        source_size: Some(10),
        source_mtime: None,
        source_etag: None,
    })
    .unwrap();

    let removed = repo
        .delete_objects_by_display_path_prefix("local-1", "/gone")
        .unwrap();

    assert_eq!(removed, vec!["file-2".to_string()]);
    assert!(repo.get_object("local-1", "file-2").unwrap().is_none());
    assert!(repo
        .get_thumbnail("local-1", "file-2", 256)
        .unwrap()
        .is_none());
    assert!(!thumb_path.exists());
}
