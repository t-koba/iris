use crate::schema;
use iris_core_domain::types::metadata::MetadataLevel;
use iris_core_domain::types::thumbnail::ImageFormat;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod conversions;
mod objects;
mod snapshots;
mod thumbnails;

/// Sentinel stable id used to reserve a snapshot generation while a listing is in progress.
pub(crate) const SNAPSHOT_RESERVATION_STABLE_ID: &str = "__iris_snapshot_reservation__";

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("directory snapshot generation {generation} has no staging reservation")]
    SnapshotReservationMissing { generation: u64 },
}

#[derive(Clone, Debug)]
pub struct CachedObject {
    pub backend_id: String,
    pub stable_id: String,
    pub display_path: String,
    pub size: Option<u64>,
    pub mtime: Option<SystemTime>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub cached_level: MetadataLevel,
    pub last_accessed: SystemTime,
}

#[derive(Clone, Debug)]
pub struct ThumbnailEntry {
    pub backend_id: String,
    pub stable_id: String,
    pub dimension: u32,
    pub format: ImageFormat,
    pub cache_file_path: PathBuf,
    pub byte_size: u64,
    pub generated_at: SystemTime,
    pub source_size: Option<u64>,
    pub source_mtime: Option<SystemTime>,
    pub source_etag: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DirectorySnapshot {
    pub backend_id: String,
    pub dir_stable_id: String,
    pub generation: u64,
    pub item_count: u64,
    pub snapshot_at: SystemTime,
    pub is_complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedDirectoryEntry {
    pub local_path_is_lossy: bool,
    pub stable_id: String,
    pub display_path: String,
    pub name: String,
    pub is_dir: bool,
    pub is_type_known: bool,
    pub metadata_level: MetadataLevel,
    pub size: Option<u64>,
    pub mtime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub is_symlink: bool,
    pub symlink_target: Option<String>,
    pub is_inaccessible: bool,
}

/// A small mmap saves virtual memory; hot pages are already in SQLite's page cache.
const CATALOG_MMAP_BYTES: u64 = 32 * 1024 * 1024;

/// SQLite cache index for listings and thumbnails.
pub struct CatalogRepository {
    conn: Connection,
}

impl CatalogRepository {
    pub fn open(db_path: &Path) -> Result<Self, CatalogError> {
        let conn = schema::open(Some(db_path), CATALOG_MMAP_BYTES)?;
        discard_legacy_staging(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, CatalogError> {
        let conn = schema::open(None, CATALOG_MMAP_BYTES)?;
        discard_legacy_staging(&conn)?;
        Ok(Self { conn })
    }

    pub fn evict(&self) -> Result<u64, CatalogError> {
        Ok(crate::cache_policy::CachePolicy::default().run_eviction(&self.conn)?)
    }

    /// Recreates the database so browsing continues after cache corruption.
    pub fn rebuild(db_path: &Path) -> Result<Self, CatalogError> {
        if db_path.exists() {
            std::fs::remove_file(db_path)?;
        }
        Self::open(db_path)
    }
}

/// Earlier versions staged listings in the main database. Such generations were never
/// committed; drop them once on open so an upgrade cannot leave them accumulating forever.
fn discard_legacy_staging(conn: &Connection) -> Result<(), CatalogError> {
    conn.execute(
        "DELETE FROM directory_snapshot_entries
         WHERE (backend_id, dir_stable_id, generation) IN (
             SELECT backend_id, dir_stable_id, generation FROM directory_snapshot_entries
             WHERE stable_id = ?1
         )",
        [SNAPSHOT_RESERVATION_STABLE_ID],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use tempfile::tempdir;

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
                .append_snapshot_entries(
                    "local",
                    "root-id",
                    generation,
                    std::slice::from_ref(&entry),
                )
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
        repo.upsert_object(&object("a", "/virtual/same")).unwrap();
        repo.upsert_object(&object("b", "/virtual/same")).unwrap();
        let dir = tempdir().unwrap();
        for stable_id in ["a", "b"] {
            let thumb_path = dir.path().join(format!("{stable_id}-thumb.jpg"));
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
        assert!(!dir.path().join("a-thumb.jpg").exists());
        assert!(repo.get_thumbnail("remote-1", "b", 256).unwrap().is_some());
        assert!(dir.path().join("b-thumb.jpg").exists());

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
        let repo = CatalogRepository::open_in_memory().unwrap();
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

        let dir = tempdir().unwrap();
        let thumb_path = dir.path().join("gone-thumb.jpg");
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
}
