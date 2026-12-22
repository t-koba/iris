use super::*;

#[test]
fn test_snapshot_crud() {
    let repo = CatalogRepository::open_in_memory().unwrap();

    let snap = DirectorySnapshot {
        backend_id: "local-1".to_string(),
        dir_stable_id: "inode-100".to_string(),
        generation: 0,
        item_count: 42,
        snapshot_at: SystemTime::now(),
        is_complete: true,
    };

    repo.upsert_snapshot(&snap).unwrap();
    let loaded = repo.get_snapshot("local-1", "inode-100").unwrap().unwrap();
    assert_eq!(loaded.item_count, 42);
    assert!(loaded.is_complete);
}

#[test]
fn snapshot_generation_stays_visible_until_replacement_completes() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let first = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "first-id".to_string(),
        display_path: "/root/first.txt".to_string(),
        name: "first.txt".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(10),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let first_generation = repo.begin_snapshot_generation("local", "root-id").unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        first_generation,
        std::slice::from_ref(&first),
    )
    .unwrap();
    repo.complete_snapshot_generation("local", "root-id", first_generation)
        .unwrap();
    repo.upsert_snapshot(&DirectorySnapshot {
        backend_id: "local".to_string(),
        dir_stable_id: "root-id".to_string(),
        generation: 0,
        item_count: 1,
        snapshot_at: SystemTime::now(),
        is_complete: true,
    })
    .unwrap();
    assert_eq!(
        repo.get_snapshot("local", "root-id")
            .unwrap()
            .unwrap()
            .generation,
        first_generation
    );

    let second = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "second-id".to_string(),
        display_path: "/root/second".to_string(),
        name: "second".to_string(),
        is_dir: true,
        is_type_known: true,
        metadata_level: MetadataLevel::L0,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let second_generation = repo.begin_snapshot_generation("local", "root-id").unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        second_generation,
        std::slice::from_ref(&second),
    )
    .unwrap();

    assert_eq!(
        repo.get_snapshot_entries("local", "root-id")
            .unwrap()
            .unwrap(),
        vec![first]
    );

    repo.complete_snapshot_generation("local", "root-id", second_generation)
        .unwrap();
    assert_eq!(
        repo.get_snapshot_entries("local", "root-id")
            .unwrap()
            .unwrap(),
        vec![second]
    );
    assert!(second_generation > first_generation);
}

#[test]
fn snapshots_preserve_unknown_entry_types_without_trusting_cached_kind() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let entry = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "unknown-id".into(),
        display_path: "/root/unknown".into(),
        name: "unknown".into(),
        is_dir: true,
        is_type_known: false,
        metadata_level: MetadataLevel::L1,
        size: Some(24),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = repo.begin_snapshot_generation("remote", "root").unwrap();
    repo.append_snapshot_entries("remote", "root", generation, std::slice::from_ref(&entry))
        .unwrap();
    repo.complete_snapshot_generation("remote", "root", generation)
        .unwrap();

    let cached = repo
        .get_snapshot_entries("remote", "root")
        .unwrap()
        .unwrap();
    assert_eq!(cached, [entry]);
    assert_eq!(
        repo.snapshot_entry_kind("remote", "root", "unknown-id", "/root/unknown")
            .unwrap(),
        None
    );
}

#[test]
fn abandoned_generation_is_reclaimed_without_losing_the_committed_listing() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let entry = |name: &str| CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: format!("{name}-id"),
        display_path: format!("/root/{name}"),
        name: name.to_string(),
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

    let committed = repo.begin_snapshot_generation("local", "root-id").unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        committed,
        std::slice::from_ref(&entry("committed")),
    )
    .unwrap();
    repo.complete_snapshot_generation("local", "root-id", committed)
        .unwrap();

    let abandoned = repo.begin_snapshot_generation("local", "root-id").unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        abandoned,
        std::slice::from_ref(&entry("abandoned")),
    )
    .unwrap();
    assert_eq!(abandoned, committed + 1);

    repo.abandon_snapshot_generation("local", "root-id", abandoned)
        .unwrap();
    let recovered = repo.begin_snapshot_generation("local", "root-id").unwrap();
    assert!(recovered > abandoned);
    repo.abandon_snapshot_generation("local", "root-id", recovered)
        .unwrap();
    assert_eq!(
        repo.get_snapshot_entries("local", "root-id")
            .unwrap()
            .unwrap(),
        vec![entry("committed")]
    );
    let rows: i64 = repo
        .conn
        .query_row(
            "SELECT COUNT(*) FROM directory_snapshot_entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn snapshot_eviction_leaves_staging_alone_and_abandon_invalidates_writes() {
    for abandoned in [false, true] {
        let mut repo = CatalogRepository::open_in_memory().unwrap();
        let entry = |name: &str| CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: name.to_string(),
            display_path: format!("/root/{name}"),
            name: name.to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        // An expired committed listing gives eviction something to reclaim: no sleeps.
        repo.conn
            .execute_batch(
                "INSERT INTO directory_snapshots
                    (backend_id, dir_stable_id, generation, item_count, snapshot_at_secs, is_complete)
                 VALUES ('local', 'stale-id', 1, 1, 1, 1);
                 INSERT INTO directory_snapshot_entries
                    (backend_id, dir_stable_id, generation, stable_id, display_path, name,
                     is_dir, metadata_level)
                 VALUES ('local', 'stale-id', 1, 'old', '/stale/old', 'old', 0, 0);",
            )
            .unwrap();
        let committed = repo.begin_snapshot_generation("local", "root-id").unwrap();
        repo.append_snapshot_entries("local", "root-id", committed, &[entry("committed")])
            .unwrap();
        repo.complete_snapshot_generation("local", "root-id", committed)
            .unwrap();
        let staged = repo.begin_snapshot_generation("local", "root-id").unwrap();
        repo.append_snapshot_entries("local", "root-id", staged, &[entry("first-batch")])
            .unwrap();
        if abandoned {
            repo.abandon_snapshot_generation("local", "root-id", staged)
                .unwrap();
        }
        assert_eq!(repo.evict().unwrap(), 1);
        let staged_rows: i64 = repo
            .conn
            .query_row(
                "SELECT COUNT(*) FROM iris_snapshot_staging WHERE generation = ?1",
                [staged as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged_rows, if abandoned { 0 } else { 2 });
        let main_rows: i64 = repo
            .conn
            .query_row(
                "SELECT COUNT(*) FROM directory_snapshot_entries WHERE generation = ?1",
                [staged as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(main_rows, 0);
        assert_eq!(
            repo.get_snapshot_entries("local", "root-id")
                .unwrap()
                .unwrap(),
            vec![entry("committed")],
        );

        let append =
            repo.append_snapshot_entries("local", "root-id", staged, &[entry("second-batch")]);
        let empty_append = repo.append_snapshot_entries("local", "root-id", staged, &[]);
        let complete = repo.complete_snapshot_generation("local", "root-id", staged);
        let (expected_generation, expected_entries) = if abandoned {
            assert!(
                matches!(append, Err(CatalogError::SnapshotReservationMissing { generation }) if generation == staged)
            );
            assert!(
                matches!(empty_append, Err(CatalogError::SnapshotReservationMissing { generation }) if generation == staged)
            );
            assert!(
                matches!(complete, Err(CatalogError::SnapshotReservationMissing { generation }) if generation == staged)
            );
            (committed, vec![entry("committed")])
        } else {
            append.unwrap();
            empty_append.unwrap();
            assert_eq!(complete.unwrap().item_count, 2);
            (staged, vec![entry("first-batch"), entry("second-batch")])
        };
        let snapshot = repo.get_snapshot("local", "root-id").unwrap().unwrap();
        assert!(snapshot.is_complete);
        assert_eq!(snapshot.generation, expected_generation);
        assert_eq!(snapshot.item_count, expected_entries.len() as u64);
        assert_eq!(
            repo.get_snapshot_entries("local", "root-id")
                .unwrap()
                .unwrap(),
            expected_entries
        );
        let (snapshots, entries): (i64, i64) = repo
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM directory_snapshots),
                    (SELECT COUNT(*) FROM directory_snapshot_entries)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((snapshots, entries), (1, expected_entries.len() as i64));
    }
}

#[test]
fn opening_a_cache_discards_legacy_main_database_staging() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.sqlite3");
    {
        let repo = CatalogRepository::open(&db_path).unwrap();
        repo.conn
            .execute_batch(&format!(
                "INSERT INTO directory_snapshot_entries
                    (backend_id, dir_stable_id, generation, stable_id, display_path, name,
                     is_dir, metadata_level)
                 VALUES ('local', 'root-id', 7, '{SNAPSHOT_RESERVATION_STABLE_ID}', '', '', 0, 0);
                 INSERT INTO directory_snapshot_entries
                    (backend_id, dir_stable_id, generation, stable_id, display_path, name,
                     is_dir, metadata_level)
                 VALUES ('local', 'root-id', 7, 'staged-id', '/root/staged', 'staged', 0, 0);"
            ))
            .unwrap();
    }
    let repo = CatalogRepository::open(&db_path).unwrap();
    let rows: i64 = repo
        .conn
        .query_row(
            "SELECT COUNT(*) FROM directory_snapshot_entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn eviction_on_another_connection_does_not_delete_live_staging() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.sqlite3");
    let mut writer = CatalogRepository::open(&db_path).unwrap();
    let other = CatalogRepository::open(&db_path).unwrap();
    let entry = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "staged-id".to_string(),
        display_path: "/root/staged".to_string(),
        name: "staged".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: Some(7),
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    // An expired committed listing gives the other connection something to evict.
    writer
        .conn
        .execute_batch(
            "INSERT INTO directory_snapshots
                (backend_id, dir_stable_id, generation, item_count, snapshot_at_secs, is_complete)
             VALUES ('local', 'stale-id', 1, 1, 1, 1);
             INSERT INTO directory_snapshot_entries
                (backend_id, dir_stable_id, generation, stable_id, display_path, name,
                 is_dir, metadata_level)
             VALUES ('local', 'stale-id', 1, 'old', '/stale/old', 'old', 0, 0);",
        )
        .unwrap();

    let generation = writer
        .begin_snapshot_generation("local", "root-id")
        .unwrap();
    writer
        .append_snapshot_entries("local", "root-id", generation, std::slice::from_ref(&entry))
        .unwrap();
    // Age any main-database reservation the old design would have left behind, so a
    // TTL eviction on the other connection must not reclaim a writer that is still live.
    writer
        .conn
        .execute(
            "UPDATE directory_snapshot_entries SET mtime_secs = 1 WHERE stable_id = ?1",
            [SNAPSHOT_RESERVATION_STABLE_ID],
        )
        .unwrap();
    assert_eq!(other.evict().unwrap(), 1);
    for repo in [&writer, &other] {
        let staged: i64 = repo
            .conn
            .query_row(
                "SELECT COUNT(*) FROM directory_snapshot_entries WHERE generation = ?1",
                [generation as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged, 0);
        assert!(repo.get_snapshot("local", "root-id").unwrap().is_none());
    }

    let completed = writer
        .complete_snapshot_generation("local", "root-id", generation)
        .unwrap();
    assert_eq!(completed.item_count, 1);
    for repo in [&writer, &other] {
        let snapshot = repo.get_snapshot("local", "root-id").unwrap().unwrap();
        assert!(snapshot.is_complete);
        assert_eq!(snapshot.generation, generation);
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(
            repo.get_snapshot_entries("local", "root-id")
                .unwrap()
                .unwrap(),
            vec![entry.clone()]
        );
    }
}

#[test]
fn dropped_writer_leaves_no_staged_rows_and_generations_are_not_reused() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.sqlite3");
    let entry = CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "staged-id".to_string(),
        display_path: "/root/staged".to_string(),
        name: "staged".to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = {
        let mut writer = CatalogRepository::open(&db_path).unwrap();
        let generation = writer
            .begin_snapshot_generation("local", "root-id")
            .unwrap();
        writer
            .append_snapshot_entries("local", "root-id", generation, std::slice::from_ref(&entry))
            .unwrap();
        generation // Dropped without completion or abandon, like a crashed writer.
    };

    let mut reopened = CatalogRepository::open(&db_path).unwrap();
    let rows: i64 = reopened
        .conn
        .query_row(
            "SELECT COUNT(*) FROM directory_snapshot_entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    assert!(reopened.get_snapshot("local", "root-id").unwrap().is_none());

    let recovered = reopened
        .begin_snapshot_generation("local", "root-id")
        .unwrap();
    assert!(recovered > generation);
    reopened
        .abandon_snapshot_generation("local", "root-id", recovered)
        .unwrap();
    let next = reopened
        .begin_snapshot_generation("local", "root-id")
        .unwrap();
    assert!(next > recovered);
    reopened
        .abandon_snapshot_generation("local", "root-id", next)
        .unwrap();
    let count: i64 = reopened
        .conn
        .query_row(
            "SELECT next_generation FROM snapshot_generation_counter WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, next as i64);
}

#[test]
fn concurrent_generations_are_reserved_and_abandoned_independently() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let entry = |name: &str| CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: format!("{name}-id"),
        display_path: format!("/root/{name}"),
        name: name.to_string(),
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

    let first = repo.begin_snapshot_generation("local", "root-id").unwrap();
    let second = repo.begin_snapshot_generation("local", "root-id").unwrap();
    assert_ne!(first, second);
    repo.append_snapshot_entries(
        "local",
        "root-id",
        first,
        std::slice::from_ref(&entry("first")),
    )
    .unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        second,
        std::slice::from_ref(&entry("second")),
    )
    .unwrap();

    repo.abandon_snapshot_generation("local", "root-id", first)
        .unwrap();
    repo.complete_snapshot_generation("local", "root-id", second)
        .unwrap();
    assert_eq!(
        repo.get_snapshot_entries("local", "root-id")
            .unwrap()
            .unwrap(),
        vec![entry("second")]
    );
    let rows: i64 = repo
        .conn
        .query_row(
            "SELECT COUNT(*) FROM directory_snapshot_entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn snapshot_reservations_use_the_counter_and_fail_closed_at_exhaustion() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    repo.conn
        .execute(
            "UPDATE snapshot_generation_counter SET next_generation = 5 WHERE id = 1",
            [],
        )
        .unwrap();
    // Even a committed row with a much larger generation must not make the
    // reservation scan the catalog: the counter is the sole authority.
    repo.conn
        .execute(
            "INSERT INTO directory_snapshots
                (backend_id, dir_stable_id, generation, item_count, snapshot_at_secs, is_complete)
             VALUES ('local', 'other-id', 10000, 0, 0, 1)",
            [],
        )
        .unwrap();
    let generation = repo.begin_snapshot_generation("local", "root-id").unwrap();
    assert_eq!(generation, 6);
    repo.abandon_snapshot_generation("local", "root-id", generation)
        .unwrap();

    repo.conn
        .execute(
            "UPDATE snapshot_generation_counter SET next_generation = 9223372036854775807 WHERE id = 1",
            [],
        )
        .unwrap();
    assert!(repo.begin_snapshot_generation("local", "root-id").is_err());
}

#[test]
fn concurrent_generations_from_separate_connections_are_distinct() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.sqlite3");
    for _ in 0..20 {
        let barrier = Arc::new(Barrier::new(2));
        let mut first = CatalogRepository::open(&db_path).unwrap();
        let mut second = CatalogRepository::open(&db_path).unwrap();

        let first_barrier = Arc::clone(&barrier);
        let first_thread = std::thread::spawn(move || {
            first_barrier.wait();
            first.begin_snapshot_generation("local", "root-id")
        });
        let second_barrier = Arc::clone(&barrier);
        let second_thread = std::thread::spawn(move || {
            second_barrier.wait();
            second.begin_snapshot_generation("local", "root-id")
        });

        let first_generation = first_thread.join().unwrap().unwrap();
        let second_generation = second_thread.join().unwrap().unwrap();
        assert_ne!(first_generation, second_generation);
    }
}

#[test]
fn snapshot_keeps_distinct_paths_that_share_a_stable_id() {
    let mut repo = CatalogRepository::open_in_memory().unwrap();
    let entry = |name: &str| CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: "shared-inode".to_string(),
        display_path: format!("/root/{name}"),
        name: name.to_string(),
        is_dir: false,
        is_type_known: true,
        metadata_level: MetadataLevel::L0,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    };
    let generation = repo.begin_snapshot_generation("local", "root-id").unwrap();
    repo.append_snapshot_entries(
        "local",
        "root-id",
        generation,
        &[entry("first-link"), entry("second-link")],
    )
    .unwrap();
    let snapshot = repo
        .complete_snapshot_generation("local", "root-id", generation)
        .unwrap();

    assert_eq!(snapshot.item_count, 2);
    assert_eq!(
        repo.get_snapshot_entries("local", "root-id")
            .unwrap()
            .unwrap()
            .len(),
        2
    );
}
