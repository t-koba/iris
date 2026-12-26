use iris_core_domain::sqlite::{self, VersionMismatch};
use rusqlite::Connection;
use std::path::Path;

pub(crate) const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
-- Originals can outlive even completed or canceled jobs. Never cascade these rows.
CREATE TABLE IF NOT EXISTS move_recoveries (
    recovery_id TEXT PRIMARY KEY NOT NULL CHECK (recovery_id <> ''),
    original_path TEXT NOT NULL,
    retained_path TEXT NOT NULL UNIQUE,
    volume INTEGER NOT NULL,
    original_parent INTEGER NOT NULL,
    recovery_parent INTEGER NOT NULL,
    source INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_move_recoveries_volume_parent
    ON move_recoveries(volume, recovery_parent);

CREATE TABLE IF NOT EXISTS persisted_jobs (
    id          INTEGER PRIMARY KEY,
    state       TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    description TEXT NOT NULL,
    retained_move INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS persisted_tasks (
    id              INTEGER PRIMARY KEY,
    job_id          INTEGER NOT NULL,
    kind            TEXT NOT NULL,
    state           TEXT NOT NULL,
    src_backend     TEXT,
    src_stable_id   TEXT,
    src_display_path TEXT,
    dst_backend     TEXT,
    dst_display_path TEXT,
    installed_path  TEXT,
    replay_source TEXT,
    error_message   TEXT,
    FOREIGN KEY (job_id) REFERENCES persisted_jobs (id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_persisted_tasks_job_id
    ON persisted_tasks (job_id);

CREATE TABLE IF NOT EXISTS persisted_task_chunks (
    job_id      INTEGER NOT NULL,
    entry_index INTEGER NOT NULL,
    offset      INTEGER NOT NULL,
    chunk_len   INTEGER NOT NULL,
    state       TEXT NOT NULL,
    etag        TEXT,
    checksum    TEXT,
    PRIMARY KEY (job_id, entry_index, offset),
    FOREIGN KEY (job_id) REFERENCES persisted_jobs (id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_persisted_task_chunks_job_id
    ON persisted_task_chunks (job_id);

CREATE TABLE IF NOT EXISTS persisted_range_sessions (
    job_id INTEGER NOT NULL,
    entry_index INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    binding TEXT NOT NULL,
    staging_path TEXT NOT NULL,
    total_len INTEGER NOT NULL,
    file_identity TEXT,
    checksum_barrier_generation INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, entry_index),
    FOREIGN KEY (job_id) REFERENCES persisted_jobs (id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS persisted_multipart_uploads (
    job_id          INTEGER NOT NULL,
    entry_index     INTEGER NOT NULL,
    destination_backend TEXT NOT NULL,
    destination_path TEXT NOT NULL,
    source_identity TEXT,
    upload_id       TEXT NOT NULL,
    total_len       INTEGER NOT NULL,
    part_size       INTEGER NOT NULL,
    cleanup_pending INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, entry_index),
    FOREIGN KEY (job_id) REFERENCES persisted_jobs (id) ON DELETE CASCADE
);
";

/// Refuse incompatible stores rather than orphan retained originals or unfinished uploads.
pub fn open(path: Option<&Path>, mmap_bytes: u64) -> rusqlite::Result<Connection> {
    let conn = sqlite::open(
        path,
        mmap_bytes,
        SCHEMA_VERSION,
        SCHEMA,
        VersionMismatch::Refuse,
    )?;
    // Migrate in place: rebuilding would orphan uploads and retained originals.
    // Serialize schema checks across windows, including removal of unused samples.
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
    for column in ["dst_stable_id", "bytes_total", "bytes_completed"] {
        if has_column(&conn, "persisted_tasks", column)? {
            conn.execute_batch(&format!("ALTER TABLE persisted_tasks DROP COLUMN {column}"))?;
        }
    }
    ensure_column(
        &conn,
        "persisted_tasks",
        "replay_source",
        "ALTER TABLE persisted_tasks ADD COLUMN replay_source TEXT;",
    )?;
    ensure_column(
        &conn,
        "persisted_tasks",
        "installed_path",
        "ALTER TABLE persisted_tasks ADD COLUMN installed_path TEXT;",
    )?;
    ensure_column(
        &conn,
        "persisted_multipart_uploads",
        "cleanup_pending",
        "ALTER TABLE persisted_multipart_uploads
         ADD COLUMN cleanup_pending INTEGER NOT NULL DEFAULT 0;",
    )?;
    ensure_column(
        &conn,
        "persisted_range_sessions",
        "file_identity",
        "ALTER TABLE persisted_range_sessions ADD COLUMN file_identity TEXT;",
    )?;
    ensure_column(
        &conn,
        "persisted_range_sessions",
        "checksum_barrier_generation",
        "ALTER TABLE persisted_range_sessions
         ADD COLUMN checksum_barrier_generation INTEGER NOT NULL DEFAULT 0;",
    )?;
    ensure_column(
        &conn,
        "persisted_jobs",
        "retained_move",
        "ALTER TABLE persisted_jobs
         ADD COLUMN retained_move INTEGER NOT NULL DEFAULT 0;",
    )?;
    tx.commit()?;
    Ok(conn)
}

/// Add a column that older stores lack. Legacy rows keep the column default:
/// a completed task has no durable proof of which sibling was installed.
fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) -> rusqlite::Result<()> {
    if !has_column(conn, table, column)? {
        conn.execute_batch(ddl)?;
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )
}
