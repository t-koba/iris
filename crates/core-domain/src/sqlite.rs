//! SQLite setup shared by the catalog and the job store.

use rusqlite::Connection;
use std::path::Path;
use std::time::Duration;

pub enum VersionMismatch {
    Rebuild,
    Refuse,
}

/// Only an empty, unversioned database is fresh. Existing stores choose whether
/// their contents can be discarded when the schema version differs.
pub fn open(
    path: Option<&Path>,
    mmap_bytes: u64,
    schema_version: i64,
    schema: &str,
    mismatch: VersionMismatch,
) -> rusqlite::Result<Connection> {
    let mut conn = match path {
        Some(path) => {
            let conn = Connection::open(path)?;
            conn.execute_batch(&format!(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA cache_size=-8192;
                 PRAGMA mmap_size={mmap_bytes};"
            ))?;
            conn
        }
        None => {
            let conn = Connection::open_in_memory()?;
            conn.execute_batch("PRAGMA cache_size=-2048;")?;
            conn
        }
    };
    // Keep the collation name for existing SQL, but its semantics are byte equality
    // on every platform. No client-OS normalization policy is applied here.
    conn.create_collation(
        crate::path_identity::PATH_IDENTITY_COLLATION,
        crate::path_identity::compare,
    )?;
    conn.execute_batch("PRAGMA temp_store=MEMORY;")?;
    conn.busy_timeout(Duration::from_secs(5))?;

    // Keep version checking and initialization atomic: a failed first open
    // must not leave a partially populated, unversioned store.
    conn.pragma_update(None, "foreign_keys", false)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != schema_version {
        match mismatch {
            VersionMismatch::Rebuild => drop_all_tables(&tx)?,
            VersionMismatch::Refuse => {
                if version != 0 || tx.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                        Some(format!(
                            "Unsupported database version {version}; expected {schema_version}"
                        )),
                    ));
                }
            }
        }
    }
    tx.execute_batch(schema)?;
    tx.pragma_update(None, "user_version", schema_version)?;
    tx.commit()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// Foreign keys are off during the drop so table order does not matter.
fn drop_all_tables(conn: &Connection) -> rusqlite::Result<()> {
    let tables = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for table in tables {
        conn.execute_batch(&format!("DROP TABLE \"{}\";", table.replace('"', "\"\"")))?;
    }
    Ok(())
}
