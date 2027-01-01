use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// LRU, size-limit and TTL eviction for the catalog.
pub struct CachePolicy {
    pub max_entries: u64,
    pub max_thumbnail_bytes: u64,
    pub ttl: Duration,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_thumbnail_bytes: 1_024 * 1_024 * 1_024, // 1 GB
            ttl: Duration::from_secs(30 * 24 * 3600),   // 30 days
        }
    }
}

impl CachePolicy {
    pub fn evict_expired(
        &self,
        conn: &Connection,
        owned_thumbnail_dir: Option<&Path>,
    ) -> Result<u64, rusqlite::Error> {
        let cutoff_secs = now_secs() - self.ttl.as_secs() as i64;
        delete_thumbnails_for_object_query(
            conn,
            "SELECT backend_id, stable_id FROM cached_objects WHERE last_accessed_secs < ?1",
            [cutoff_secs],
            owned_thumbnail_dir,
        )?;
        let deleted = conn.execute(
            "DELETE FROM cached_objects WHERE last_accessed_secs < ?1",
            [cutoff_secs],
        )?;
        Ok(deleted as u64)
    }

    pub fn evict_lru(
        &self,
        conn: &Connection,
        owned_thumbnail_dir: Option<&Path>,
    ) -> Result<u64, rusqlite::Error> {
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM cached_objects", [], |row| row.get(0))?;
        if count <= self.max_entries as i64 {
            return Ok(0);
        }
        let excess = count - self.max_entries as i64;
        delete_thumbnails_for_object_query(
            conn,
            "SELECT backend_id, stable_id FROM cached_objects ORDER BY last_accessed_secs ASC LIMIT ?1",
            [excess],
            owned_thumbnail_dir,
        )?;
        let deleted = conn.execute(
            "DELETE FROM cached_objects WHERE rowid IN (
                SELECT rowid FROM cached_objects ORDER BY last_accessed_secs ASC LIMIT ?1
            )",
            [excess],
        )?;
        Ok(deleted as u64)
    }

    pub fn evict_thumbnail_bytes(
        &self,
        conn: &Connection,
        owned_thumbnail_dir: Option<&Path>,
    ) -> Result<u64, rusqlite::Error> {
        let total_bytes: i64 = conn.query_row(
            "SELECT COALESCE(SUM(byte_size), 0) FROM thumbnail_entries",
            [],
            |row| row.get(0),
        )?;

        if total_bytes <= self.max_thumbnail_bytes as i64 {
            return Ok(0);
        }

        let mut reclaimed = 0i64;
        let mut to_delete = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT backend_id, stable_id, dimension, cache_file_path, byte_size
             FROM thumbnail_entries
             ORDER BY generated_at_secs ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;

        for row in rows {
            let (backend_id, stable_id, dimension, cache_file_path, byte_size) = row?;
            to_delete.push((
                backend_id,
                stable_id,
                dimension,
                PathBuf::from(cache_file_path),
            ));
            reclaimed += byte_size.max(0);
            if total_bytes - reclaimed <= self.max_thumbnail_bytes as i64 {
                break;
            }
        }

        if let Some(owned_thumbnail_dir) = owned_thumbnail_dir {
            for (_, _, _, cache_file_path) in &to_delete {
                if let Ok(Some(path)) =
                    crate::schema::owned_thumbnail_file_path(cache_file_path, owned_thumbnail_dir)
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }

        let mut deleted = 0u64;
        for (backend_id, stable_id, dimension, _) in to_delete {
            deleted += conn.execute(
                "DELETE FROM thumbnail_entries
                 WHERE backend_id = ?1 AND stable_id = ?2 AND dimension = ?3",
                rusqlite::params![backend_id, stable_id, dimension],
            )? as u64;
        }

        Ok(deleted)
    }

    /// Expired committed listings and their entries are removed together in one savepoint,
    /// without waiting for the same directory to be listed again. In-progress staging lives
    /// in each writer's TEMP database and is never visible here.
    pub fn evict_expired_snapshots(&self, conn: &Connection) -> Result<u64, rusqlite::Error> {
        let cutoff_secs = now_secs() - self.ttl.as_secs() as i64;
        conn.execute_batch("SAVEPOINT iris_snapshot_eviction")?;
        match self.delete_expired_snapshots(conn, cutoff_secs) {
            Ok(deleted) => {
                conn.execute_batch("RELEASE iris_snapshot_eviction")?;
                Ok(deleted)
            }
            Err(error) => {
                let _ = conn.execute_batch(
                    "ROLLBACK TO iris_snapshot_eviction; RELEASE iris_snapshot_eviction",
                );
                Err(error)
            }
        }
    }

    fn delete_expired_snapshots(
        &self,
        conn: &Connection,
        cutoff_secs: i64,
    ) -> Result<u64, rusqlite::Error> {
        let mut statement = conn.prepare(
            "SELECT backend_id, dir_stable_id, generation FROM directory_snapshots
             WHERE snapshot_at_secs < ?1",
        )?;
        let expired = statement
            .query_map([cutoff_secs], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for (backend_id, dir_stable_id, generation) in &expired {
            // Only the expired committed generation belongs to this snapshot. Other
            // generations may be staged by a listing that is still in progress.
            conn.execute(
                "DELETE FROM directory_snapshot_entries
                 WHERE backend_id = ?1 AND dir_stable_id = ?2 AND generation = ?3",
                rusqlite::params![backend_id, dir_stable_id, generation],
            )?;
            conn.execute(
                "DELETE FROM directory_snapshots
                 WHERE backend_id = ?1 AND dir_stable_id = ?2 AND generation = ?3
                   AND snapshot_at_secs < ?4",
                rusqlite::params![backend_id, dir_stable_id, generation, cutoff_secs],
            )?;
        }

        Ok(expired.len() as u64)
    }

    pub fn run_eviction(
        &self,
        conn: &Connection,
        owned_thumbnail_dir: Option<&Path>,
    ) -> Result<u64, rusqlite::Error> {
        let snapshots = self.evict_expired_snapshots(conn)?;
        let expired = self.evict_expired(conn, owned_thumbnail_dir)?;
        let lru = self.evict_lru(conn, owned_thumbnail_dir)?;
        let thumbnails = self.evict_thumbnail_bytes(conn, owned_thumbnail_dir)?;
        Ok(snapshots + expired + lru + thumbnails)
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn delete_thumbnails_for_object_query<P>(
    conn: &Connection,
    object_query: &str,
    params: P,
    owned_thumbnail_dir: Option<&Path>,
) -> Result<(), rusqlite::Error>
where
    P: rusqlite::Params,
{
    let query = format!(
        "SELECT cache_file_path
         FROM thumbnail_entries
         WHERE (backend_id, stable_id) IN ({})",
        object_query
    );

    let mut stmt = conn.prepare(&query)?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(0))?;
    if let Some(owned_thumbnail_dir) = owned_thumbnail_dir {
        for row in rows {
            let path = PathBuf::from(row?);
            if let Ok(Some(path)) =
                crate::schema::owned_thumbnail_file_path(&path, owned_thumbnail_dir)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;
    use tempfile::tempdir;

    #[test]
    fn evict_expired_snapshots_removes_committed_rows_without_a_revisit() {
        let conn = schema::open(None, 0).expect("open in-memory sqlite");
        conn.execute_batch(
            "INSERT INTO directory_snapshots
                (backend_id, dir_stable_id, generation, item_count, snapshot_at_secs, is_complete)
             VALUES ('local', 'stale', 1, 1, 1, 1),
                    ('local', 'fresh', 1, 1, 9999999999, 1);
             INSERT INTO directory_snapshot_entries
                (backend_id, dir_stable_id, generation, stable_id, display_path, name,
                 is_dir, metadata_level)
             VALUES ('local', 'stale', 1, 'old', '/stale', 'stale', 0, 0),
                    ('local', 'fresh', 1, 'new', '/fresh', 'fresh', 0, 0);",
        )
        .expect("insert snapshots");

        let policy = CachePolicy {
            ttl: Duration::from_secs(60),
            ..Default::default()
        };
        assert_eq!(policy.evict_expired_snapshots(&conn).expect("evict"), 1);
        let snapshots: i64 = conn
            .query_row("SELECT COUNT(*) FROM directory_snapshots", [], |row| {
                row.get(0)
            })
            .expect("count snapshots");
        let entries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM directory_snapshot_entries",
                [],
                |row| row.get(0),
            )
            .expect("count entries");
        assert_eq!((snapshots, entries), (1, 1));
        let fresh: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM directory_snapshots WHERE dir_stable_id = 'fresh'",
                [],
                |row| row.get(0),
            )
            .expect("fresh snapshot survives");
        assert_eq!(fresh, 1);
    }

    #[test]
    fn evict_thumbnail_bytes_removes_only_files_in_the_owned_cache() {
        let conn = schema::open(None, 0).expect("open in-memory sqlite");

        let dir = tempdir().expect("create tempdir");
        let cache_dir = dir.path().join("thumbnail-cache");
        std::fs::create_dir(&cache_dir).expect("create cache directory");
        let owned_path = cache_dir.join("owned.jpg");
        let outside_path = dir.path().join("outside.jpg");
        std::fs::write(&owned_path, vec![7u8; 16]).expect("write owned thumbnail");
        std::fs::write(&outside_path, vec![8u8; 16]).expect("write outside thumbnail");

        for stable_id in ["owned", "outside"] {
            conn.execute(
                "INSERT INTO cached_objects (backend_id, stable_id, display_path, cached_level, last_accessed_secs)
                 VALUES ('local', ?1, '/tmp/photo', 1, 1)",
                [stable_id],
            )
            .expect("insert cached object");
            let path = if stable_id == "owned" {
                &owned_path
            } else {
                &outside_path
            };
            conn.execute(
                "INSERT INTO thumbnail_entries (backend_id, stable_id, dimension, format, cache_file_path, byte_size, generated_at_secs, source_etag)
                 VALUES ('local', ?1, 256, 'jpeg', ?2, 16, 1, NULL)",
                rusqlite::params![stable_id, path.to_string_lossy().to_string()],
            )
            .expect("insert thumbnail entry");
        }

        let policy = CachePolicy {
            max_entries: 100,
            max_thumbnail_bytes: 0,
            ttl: Duration::from_secs(60),
        };
        let deleted = policy
            .evict_thumbnail_bytes(&conn, Some(&cache_dir))
            .expect("evict thumbnail bytes");

        assert_eq!(deleted, 2);
        assert!(!owned_path.exists());
        assert!(outside_path.exists());
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM thumbnail_entries", [], |row| {
                row.get(0)
            })
            .expect("query remaining rows");
        assert_eq!(remaining, 0);
    }

    #[cfg(unix)]
    #[test]
    fn evict_thumbnail_bytes_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let conn = schema::open(None, 0).expect("open in-memory sqlite");
        let dir = tempdir().expect("create tempdir");
        let cache_dir = dir.path().join("thumbnail-cache");
        std::fs::create_dir(&cache_dir).expect("create cache directory");
        let target = dir.path().join("outside.jpg");
        let link = cache_dir.join("linked.jpg");
        std::fs::write(&target, vec![8u8; 16]).expect("write outside thumbnail");
        symlink(&target, &link).expect("create thumbnail symlink");
        conn.execute(
            "INSERT INTO cached_objects (backend_id, stable_id, display_path, cached_level, last_accessed_secs)
             VALUES ('local', 'linked', '/tmp/photo', 1, 1)",
            [],
        )
        .expect("insert cached object");
        conn.execute(
            "INSERT INTO thumbnail_entries (backend_id, stable_id, dimension, format, cache_file_path, byte_size, generated_at_secs, source_etag)
             VALUES ('local', 'linked', 256, 'jpeg', ?1, 16, 1, NULL)",
            [link.to_string_lossy().to_string()],
        )
        .expect("insert thumbnail entry");

        let policy = CachePolicy {
            max_entries: 100,
            max_thumbnail_bytes: 0,
            ttl: Duration::from_secs(60),
        };
        assert_eq!(
            policy
                .evict_thumbnail_bytes(&conn, Some(&cache_dir))
                .unwrap(),
            1
        );
        assert!(link.exists());
        assert!(target.exists());
    }
}
