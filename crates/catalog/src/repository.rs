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
    thumbnail_cache_dir: Option<PathBuf>,
}

impl CatalogRepository {
    pub fn open(db_path: &Path) -> Result<Self, CatalogError> {
        let conn = schema::open(Some(db_path), CATALOG_MMAP_BYTES)?;
        Self::from_connection(
            conn,
            Some(
                db_path
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join("thumbnail-cache"),
            ),
        )
    }

    pub fn open_in_memory() -> Result<Self, CatalogError> {
        Self::open_in_memory_with_cache_dir(None)
    }

    pub fn open_in_memory_with_thumbnail_cache_dir(cache_dir: &Path) -> Result<Self, CatalogError> {
        Self::open_in_memory_with_cache_dir(Some(cache_dir))
    }

    fn open_in_memory_with_cache_dir(cache_dir: Option<&Path>) -> Result<Self, CatalogError> {
        let conn = schema::open(None, CATALOG_MMAP_BYTES)?;
        Self::from_connection(conn, cache_dir.map(Path::to_owned))
    }

    fn from_connection(
        conn: Connection,
        thumbnail_cache_dir: Option<PathBuf>,
    ) -> Result<Self, CatalogError> {
        discard_legacy_staging(&conn)?;
        Ok(Self {
            conn,
            thumbnail_cache_dir,
        })
    }

    /// Resolves a persisted thumbnail only when it is a regular file inside the owned cache.
    pub fn owned_thumbnail_file_path(&self, path: &Path) -> Option<PathBuf> {
        let cache_dir = self.thumbnail_cache_dir.as_deref()?;
        schema::owned_thumbnail_file_path(path, cache_dir)
            .ok()
            .flatten()
    }

    pub fn evict(&self) -> Result<u64, CatalogError> {
        Ok(crate::cache_policy::CachePolicy::default()
            .run_eviction(&self.conn, self.thumbnail_cache_dir.as_deref())?)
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
mod tests;
