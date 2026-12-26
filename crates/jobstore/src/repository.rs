use crate::schema;
use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskKind, TaskState};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use tracing::debug;

mod range_sessions;

#[derive(Debug, thiserror::Error)]
pub enum JobStoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct PersistedJob {
    pub id: JobId,
    pub state: JobState,
    pub created_at: String,
    pub updated_at: String,
    pub description: String,
    /// Whether the move keeps a retained source (Windows retained Move). Rows
    /// written before the column existed load as ordinary operations.
    pub retained_move: bool,
    pub tasks: Vec<PersistedTask>,
}

#[derive(Clone, Debug)]
pub struct PersistedTask {
    /// Serialized local source evidence for a replay, independent of job progress.
    pub replay_source: Option<String>,
    pub id: TaskId,
    pub job_id: JobId,
    pub kind: TaskKind,
    pub state: TaskState,
    pub src_backend: Option<String>,
    pub src_stable_id: Option<String>,
    pub src_display_path: Option<String>,
    pub dst_backend: Option<String>,
    pub dst_stable_id: Option<String>,
    pub dst_display_path: Option<String>,
    /// The path actually installed on completion; null for legacy tasks whose
    /// installation path was never recorded.
    pub installed_path: Option<String>,
    pub bytes_total: u64,
    pub bytes_completed: u64,
    pub error_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistedChunkState {
    Pending,
    Running,
    Completed,
    Failed,
}

/// Chunk state for resumable transfers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedChunkStateRow {
    pub job_id: JobId,
    pub entry_index: u64,
    pub offset: u64,
    pub len: u64,
    pub state: PersistedChunkState,
    pub etag: Option<String>,
    pub checksum: Option<String>,
}

pub enum UploadCleanup {
    Job(JobId),
    Backend(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedMultipartUpload {
    pub job_id: JobId,
    pub entry_index: u64,
    pub destination_backend: String,
    pub destination_path: String,
    pub source_identity: Option<String>,
    pub upload_id: String,
    pub total_len: u64,
    pub part_size: u64,
    /// A rejected completion may only be aborted, never recovered as a successful copy.
    pub cleanup_pending: bool,
}

/// The row is durable before staging is created. Its binding covers the exact
/// job, entry, source version, destination and range layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedRangeSession {
    pub job_id: JobId,
    pub entry_index: u64,
    pub session_id: String,
    pub binding: String,
    pub staging_path: String,
    pub file_identity: Option<String>,
    pub total_len: u64,
}

/// Pre-rename intent. Both paths are staging::encode_path locators. A rename
/// stays on one volume, so the three native file indices share its serial.
/// Deliberately not Debug: the locators contain private paths.
#[derive(Clone, PartialEq, Eq)]
pub struct MoveRecovery {
    pub recovery_id: String,
    pub original_path: String,
    pub retained_path: String,
    pub volume: u64,
    pub original_parent: u64,
    pub recovery_parent: u64,
    pub source: u64,
}

impl MoveRecovery {
    fn from_row(row: &rusqlite::Row<'_>) -> Result<Self, JobStoreError> {
        let intent = MoveRecovery {
            recovery_id: row.get(0)?,
            original_path: row.get(1)?,
            retained_path: row.get(2)?,
            volume: row.get::<_, i64>(3)? as u64,
            original_parent: row.get::<_, i64>(4)? as u64,
            recovery_parent: row.get::<_, i64>(5)? as u64,
            source: row.get::<_, i64>(6)? as u64,
        };
        intent.paths()?;
        Ok(intent)
    }

    pub fn locator(path: &Path) -> String {
        iris_platform_integration::staging::encode_path(path)
    }

    /// Validate the intent and decode its (original, retained) native paths.
    pub fn paths(&self) -> Result<(PathBuf, PathBuf), JobStoreError> {
        use iris_platform_integration::staging::{decode_path, encode_path};
        let invalid = || JobStoreError::Io(std::io::Error::other("invalid move recovery intent"));
        let file = |locator: &str| {
            let path = decode_path(locator).map_err(|_| invalid())?;
            let bytes = path.as_os_str().as_encoded_bytes();
            if !path.is_absolute()
                || bytes.contains(&0)
                || !path
                    .file_name()
                    .is_some_and(|name| bytes.ends_with(name.as_encoded_bytes()))
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                || encode_path(&path) != locator
            {
                return Err(invalid());
            }
            Ok(path)
        };
        let original = file(&self.original_path)?;
        let retained = file(&self.retained_path)?;
        if self.recovery_id.trim().is_empty()
            || self.recovery_id.contains('\0')
            || original.parent() == retained.parent()
            || self.original_parent == self.recovery_parent
            || self.source == self.original_parent
            || self.source == self.recovery_parent
            || [self.original_parent, self.recovery_parent, self.source].contains(&0)
        {
            return Err(invalid());
        }
        Ok((original, retained))
    }
}

/// The job store is small; 16 MB of mmap is enough.
const JOBSTORE_MMAP_BYTES: u64 = 16 * 1024 * 1024;

/// SQLite job store; lets jobs be restored after an app restart.
pub struct JobStoreRepository {
    conn: Connection,
}

impl JobStoreRepository {
    pub fn open(db_path: &Path) -> Result<Self, JobStoreError> {
        Ok(Self {
            conn: schema::open(Some(db_path), JOBSTORE_MMAP_BYTES)?,
        })
    }

    pub(crate) fn open_reader(path: &Path) -> Result<Self, JobStoreError> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // Keep the version check, job and task queries on one snapshot until drop.
        conn.execute_batch("BEGIN DEFERRED")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != schema::SCHEMA_VERSION {
            return Err(JobStoreError::Database(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(format!(
                    "Unsupported database version {version}; expected {}",
                    schema::SCHEMA_VERSION
                )),
            )));
        }
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, JobStoreError> {
        Ok(Self {
            conn: schema::open(None, JOBSTORE_MMAP_BYTES)?,
        })
    }

    fn full_sync<T>(
        &self,
        write: impl FnOnce() -> Result<T, JobStoreError>,
    ) -> Result<T, JobStoreError> {
        let synchronous: i64 = self
            .conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))?;
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        let result = write();
        self.conn.pragma_update(None, "synchronous", synchronous)?;
        result
    }

    pub(crate) fn disk_path(&self) -> Option<&Path> {
        self.conn
            .path()
            .filter(|path| !path.is_empty())
            .map(Path::new)
    }

    fn require_recovery_store(&self) -> Result<(), JobStoreError> {
        if self.disk_path().is_none() {
            return Err(JobStoreError::Io(std::io::Error::other(
                "move recovery requires a persistent database",
            )));
        }
        Ok(())
    }

    /// Must succeed before renaming the source. Never replace an earlier intent.
    pub fn insert_move_recovery(&self, intent: &MoveRecovery) -> Result<(), JobStoreError> {
        self.change_recovery(intent, "INSERT INTO move_recoveries
            (recovery_id, original_path, retained_path, volume, original_parent, recovery_parent, source)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
    }

    /// Only after resolution; a stale or missing intent fails closed.
    pub fn remove_move_recovery(&self, intent: &MoveRecovery) -> Result<(), JobStoreError> {
        self.change_recovery(
            intent,
            "DELETE FROM move_recoveries WHERE recovery_id = ?1
            AND original_path = ?2 AND retained_path = ?3 AND volume = ?4
            AND original_parent = ?5 AND recovery_parent = ?6 AND source = ?7",
        )
    }

    fn change_recovery(&self, intent: &MoveRecovery, sql: &str) -> Result<(), JobStoreError> {
        self.require_recovery_store()?;
        intent.paths()?;
        self.full_sync(|| {
            // Preserve all unsigned identity bits in SQLite's signed integers.
            let changed = self.conn.execute(
                sql,
                rusqlite::params![
                    intent.recovery_id,
                    intent.original_path,
                    intent.retained_path,
                    intent.volume as i64,
                    intent.original_parent as i64,
                    intent.recovery_parent as i64,
                    intent.source as i64
                ],
            )?;
            if changed != 1 {
                return Err(JobStoreError::Io(std::io::Error::other(
                    "move recovery intent changed",
                )));
            }
            Ok(())
        })
    }

    pub fn move_recovery(&self, id: &str) -> Result<Option<MoveRecovery>, JobStoreError> {
        self.require_recovery_store()?;
        let mut query = self.conn.prepare(
            "SELECT recovery_id, original_path, retained_path, volume,
            original_parent, recovery_parent, source FROM move_recoveries WHERE recovery_id = ?1",
        )?;
        let mut rows = query.query([id])?;
        rows.next()?.map(MoveRecovery::from_row).transpose()
    }

    /// Whether any journal row still refers to `(volume, recovery_parent)`.
    /// Unsigned identities are preserved in SQLite's signed integers exactly
    /// like [`Self::insert_move_recovery`]. Callers treat lookup failure as
    /// referenced: preservation is the safe default.
    pub fn move_recovery_referenced(
        &self,
        volume: u64,
        recovery_parent: u64,
    ) -> Result<bool, JobStoreError> {
        self.require_recovery_store()?;
        let mut query = self.conn.prepare(
            "SELECT 1 FROM move_recoveries WHERE volume = ?1 AND recovery_parent = ?2 LIMIT 1",
        )?;
        let mut rows = query.query(rusqlite::params![volume as i64, recovery_parent as i64])?;
        Ok(rows.next()?.is_some())
    }

    /// Resume strictly after the last returned recovery ID, or start with None.
    pub fn move_recoveries(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<MoveRecovery>, JobStoreError> {
        self.require_recovery_store()?;
        let mut query = self.conn.prepare(
            "SELECT recovery_id, original_path, retained_path, volume,
            original_parent, recovery_parent, source FROM move_recoveries
            WHERE recovery_id > ?1 ORDER BY recovery_id LIMIT ?2",
        )?;
        let mut rows = query.query((after.unwrap_or_default(), limit))?;
        let mut page = Vec::new();
        while let Some(row) = rows.next()? {
            page.push(MoveRecovery::from_row(row)?);
        }
        Ok(page)
    }

    pub fn save_job(&self, job: &PersistedJob) -> Result<(), JobStoreError> {
        if matches!(job.state, JobState::Completed | JobState::Canceled) {
            return self.update_job_state(&job.id, &job.state, &job.updated_at);
        }
        let tx = self.conn.unchecked_transaction()?;

        let saved = tx.execute(
            "INSERT INTO persisted_jobs (id, state, created_at, updated_at, description, retained_move)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (id) DO UPDATE SET
                state = excluded.state,
                updated_at = excluded.updated_at,
                description = excluded.description,
                retained_move = excluded.retained_move
             WHERE persisted_jobs.state NOT IN ('Completed','Canceled')",
            rusqlite::params![
                job.id.0 as i64,
                job_state_to_str(&job.state),
                job.created_at,
                job.updated_at,
                job.description,
                i64::from(job.retained_move),
            ],
        )?;

        if saved == 0 {
            return Err(std::io::Error::other("job ID reserved for transfer cleanup").into());
        }
        for task in &job.tasks {
            tx.execute(
                "INSERT INTO persisted_tasks (id, job_id, kind, state, src_backend, src_stable_id, src_display_path, dst_backend, dst_stable_id, dst_display_path, installed_path, bytes_total, bytes_completed, error_message, replay_source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT (id) DO UPDATE SET
                    state = excluded.state,
                    bytes_completed = excluded.bytes_completed,
                    error_message = excluded.error_message,
                    installed_path = COALESCE(excluded.installed_path, persisted_tasks.installed_path)",
                rusqlite::params![
                    task.id.0 as i64,
                    job.id.0 as i64,
                    task_kind_to_str(&task.kind),
                    task_state_to_str(&task.state),
                    task.src_backend,
                    task.src_stable_id,
                    task.src_display_path,
                    task.dst_backend,
                    task.dst_stable_id,
                    task.dst_display_path,
                    task.installed_path,
                    task.bytes_total as i64,
                    task.bytes_completed as i64,
                    task.error_message,
                    task.replay_source,
                ],
            )?;
        }

        tx.commit()?;
        debug!(
            job_id = job.id.0,
            task_count = job.tasks.len(),
            state = ?job.state,
            "jobstore.save_job"
        );
        Ok(())
    }

    pub fn load_job(&self, job_id: &JobId) -> Result<Option<PersistedJob>, JobStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT state, created_at, updated_at, description, retained_move
             FROM persisted_jobs WHERE id = ?1 AND state NOT IN ('Completed','Canceled')",
        )?;

        let job_result = stmt.query_row(rusqlite::params![job_id.0 as i64], |row| {
            let state_str: String = row.get(0)?;
            Ok(PersistedJob {
                id: job_id.clone(),
                state: str_to_job_state(&state_str),
                created_at: row.get(1)?,
                updated_at: row.get(2)?,
                description: row.get(3)?,
                retained_move: row.get::<_, i64>(4)? != 0,
                tasks: Vec::new(),
            })
        });

        let mut job = match job_result {
            Ok(j) => j,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(JobStoreError::Database(e)),
        };

        job.tasks = self.load_tasks(job_id)?;
        Ok(Some(job))
    }

    pub(crate) fn job_ids(&self) -> Result<Vec<(JobId, bool)>, JobStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, state IN ('Completed','Canceled') FROM persisted_jobs")?;
        let ids = stmt.query_map([], |row| {
            Ok((JobId(row.get::<_, i64>(0)? as u64), row.get(1)?))
        })?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    pub fn load_all_incomplete_jobs(&self) -> Result<Vec<PersistedJob>, JobStoreError> {
        self.load_incomplete_jobs(|_| true)
    }

    pub(crate) fn load_incomplete_jobs(
        &self,
        include: impl Fn(&JobId) -> bool,
    ) -> Result<Vec<PersistedJob>, JobStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, state, created_at, updated_at, description, retained_move
             FROM persisted_jobs WHERE state NOT IN ('Completed','Canceled')",
        )?;

        let job_rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let state_str: String = row.get(1)?;
            Ok(PersistedJob {
                id: JobId(id as u64),
                state: str_to_job_state(&state_str),
                created_at: row.get(2)?,
                updated_at: row.get(3)?,
                description: row.get(4)?,
                retained_move: row.get::<_, i64>(5)? != 0,
                tasks: Vec::new(),
            })
        })?;

        let mut jobs = Vec::new();
        for row in job_rows {
            let mut job = row?;
            if !include(&job.id) {
                continue;
            }
            job.tasks = self.load_tasks(&job.id)?;
            jobs.push(job);
        }
        Ok(jobs)
    }

    pub fn update_task_progress(
        &self,
        task_id: &TaskId,
        bytes_completed: u64,
    ) -> Result<(), JobStoreError> {
        self.conn.execute(
            "UPDATE persisted_tasks SET bytes_completed = ?1 WHERE id = ?2",
            rusqlite::params![bytes_completed as i64, task_id.0 as i64],
        )?;
        debug!(
            task_id = task_id.0,
            bytes_completed, "jobstore.update_task_progress"
        );
        Ok(())
    }

    pub fn update_task_state(
        &self,
        task_id: &TaskId,
        state: &TaskState,
        error_message: Option<&str>,
    ) -> Result<(), JobStoreError> {
        self.update_task_state_with_installed_path(task_id, state, error_message, None)
    }

    /// Records the installed path only on completion. Other states must not
    /// overwrite durable evidence from an earlier attempt.
    pub fn update_task_state_with_installed_path(
        &self,
        task_id: &TaskId,
        state: &TaskState,
        error_message: Option<&str>,
        installed_path: Option<&str>,
    ) -> Result<(), JobStoreError> {
        self.conn.execute(
            "UPDATE persisted_tasks SET state = ?1, error_message = ?2,
             installed_path = CASE WHEN ?1 = 'Completed' THEN ?4 ELSE installed_path END
             WHERE id = ?3",
            rusqlite::params![
                task_state_to_str(state),
                error_message,
                task_id.0 as i64,
                installed_path
            ],
        )?;
        debug!(
            task_id = task_id.0,
            state = ?state,
            has_error = error_message.is_some(),
            has_installed_path = installed_path.is_some(),
            "jobstore.update_task_state"
        );
        Ok(())
    }

    pub fn update_job_state(
        &self,
        job_id: &JobId,
        state: &JobState,
        updated_at: &str,
    ) -> Result<(), JobStoreError> {
        self.record_job_state(job_id, state, updated_at)?;
        if matches!(state, JobState::Completed | JobState::Canceled) {
            self.retire_finished(job_id)?;
        }
        Ok(())
    }

    pub(crate) fn record_job_state(
        &self,
        job_id: &JobId,
        state: &JobState,
        updated_at: &str,
    ) -> Result<(), JobStoreError> {
        // Commit the stop decision before cleanup. Even a locked or replaced
        // stage must never turn Cancel into Resume on the next launch.
        self.conn.execute(
            "UPDATE persisted_jobs SET state = ?1, updated_at = ?2 WHERE id = ?3
             AND state NOT IN ('Completed','Canceled')",
            rusqlite::params![job_state_to_str(state), updated_at, job_id.0 as i64],
        )?;
        Ok(())
    }

    pub(crate) fn retire_finished(&self, job_id: &JobId) -> Result<(), JobStoreError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        self.cleanup_range_sessions(job_id)?;
        self.prune_finished(job_id)?;
        tx.commit()?;
        Ok(())
    }

    // A multipart upload can still need a remote abort. Never cascade the
    // last handle to that session or the proof for an owned range stage.
    fn prune_finished(&self, job: &JobId) -> Result<(), JobStoreError> {
        self.conn.execute(
            "DELETE FROM persisted_jobs WHERE id = ?1 AND state IN ('Completed','Canceled')
             AND NOT EXISTS (SELECT 1 FROM persisted_multipart_uploads WHERE job_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM persisted_range_sessions WHERE job_id = ?1)",
            [job.0 as i64],
        )?;
        Ok(())
    }

    pub fn upsert_chunk_state(&self, chunk: &PersistedChunkStateRow) -> Result<(), JobStoreError> {
        self.conn.execute(
            "INSERT INTO persisted_task_chunks (job_id, entry_index, offset, chunk_len, state, etag, checksum)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (job_id, entry_index, offset) DO UPDATE SET
                chunk_len = excluded.chunk_len,
                state = excluded.state,
                etag = excluded.etag,
                checksum = excluded.checksum",
            rusqlite::params![
                chunk.job_id.0 as i64,
                chunk.entry_index as i64,
                chunk.offset as i64,
                chunk.len as i64,
                chunk_state_to_str(&chunk.state),
                chunk.etag,
                chunk.checksum,
            ],
        )?;
        debug!(
            job_id = chunk.job_id.0,
            entry_index = chunk.entry_index,
            offset = chunk.offset,
            len = chunk.len,
            state = ?chunk.state,
            "jobstore.upsert_chunk_state"
        );
        Ok(())
    }

    pub fn load_chunk_states(
        &self,
        job_id: &JobId,
    ) -> Result<Vec<PersistedChunkStateRow>, JobStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT entry_index, offset, chunk_len, state, etag, checksum
             FROM persisted_task_chunks
             WHERE job_id = ?1
             ORDER BY entry_index ASC, offset ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![job_id.0 as i64], |row| {
            let entry_index: i64 = row.get(0)?;
            let offset: i64 = row.get(1)?;
            let len: i64 = row.get(2)?;
            let state: String = row.get(3)?;
            Ok(PersistedChunkStateRow {
                job_id: job_id.clone(),
                entry_index: entry_index as u64,
                offset: offset as u64,
                len: len as u64,
                state: str_to_chunk_state(&state),
                etag: row.get(4)?,
                checksum: row.get(5)?,
            })
        })?;

        let mut chunks = Vec::new();
        for row in rows {
            chunks.push(row?);
        }
        Ok(chunks)
    }

    pub fn save_multipart_upload(
        &self,
        upload: &PersistedMultipartUpload,
    ) -> Result<(), JobStoreError> {
        self.conn.execute(
            "INSERT INTO persisted_multipart_uploads
                (job_id, entry_index, destination_backend, destination_path, source_identity, upload_id, total_len, part_size, cleanup_pending)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (job_id, entry_index) DO UPDATE SET
                destination_backend = excluded.destination_backend,
                destination_path = excluded.destination_path,
                source_identity = excluded.source_identity,
                upload_id = excluded.upload_id,
                total_len = excluded.total_len,
                part_size = excluded.part_size,
                cleanup_pending = excluded.cleanup_pending",
            rusqlite::params![
                upload.job_id.0 as i64,
                upload.entry_index as i64,
                upload.destination_backend,
                upload.destination_path,
                upload.source_identity,
                upload.upload_id,
                upload.total_len as i64,
                upload.part_size as i64,
                upload.cleanup_pending,
            ],
        )?;
        Ok(())
    }

    fn multipart_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedMultipartUpload> {
        Ok(PersistedMultipartUpload {
            job_id: JobId(row.get::<_, i64>(0)? as u64),
            entry_index: row.get::<_, i64>(1)? as u64,
            destination_backend: row.get(2)?,
            destination_path: row.get(3)?,
            source_identity: row.get(4)?,
            upload_id: row.get(5)?,
            total_len: row.get::<_, i64>(6)? as u64,
            part_size: row.get::<_, i64>(7)? as u64,
            cleanup_pending: row.get(8)?,
        })
    }

    pub fn load_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<Option<PersistedMultipartUpload>, JobStoreError> {
        use rusqlite::OptionalExtension;
        Ok(self.conn.query_row(
            "SELECT job_id, entry_index, destination_backend, destination_path, source_identity, upload_id, total_len, part_size, cleanup_pending
             FROM persisted_multipart_uploads WHERE job_id = ?1 AND entry_index = ?2",
            [job_id.0 as i64, entry_index as i64], Self::multipart_row,
        ).optional()?)
    }

    pub(crate) fn finished_uploads(
        &self,
        scope: UploadCleanup,
    ) -> Result<Vec<PersistedMultipartUpload>, JobStoreError> {
        let (column, value) = match scope {
            UploadCleanup::Job(job) => ("job_id", rusqlite::types::Value::Integer(job.0 as i64)),
            UploadCleanup::Backend(id) => ("destination_backend", rusqlite::types::Value::Text(id)),
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT job_id, entry_index, destination_backend, destination_path, source_identity, upload_id, total_len, part_size, cleanup_pending
             FROM persisted_multipart_uploads JOIN persisted_jobs ON id = job_id
             WHERE state IN ('Canceled','Completed') AND {column} = ?1"))?;
        let rows = stmt.query_map([value], Self::multipart_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn remove_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
        expected: &str,
    ) -> Result<(), JobStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        self.conn.execute(
            "DELETE FROM persisted_multipart_uploads WHERE job_id = ?1 AND entry_index = ?2 AND upload_id = ?3",
            rusqlite::params![job_id.0 as i64, entry_index as i64, expected],
        )?;
        self.prune_finished(job_id)?;
        tx.commit()?;
        Ok(())
    }

    fn load_tasks(&self, job_id: &JobId) -> Result<Vec<PersistedTask>, JobStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, state, src_backend, src_stable_id, src_display_path, dst_backend, dst_stable_id, dst_display_path, bytes_total, bytes_completed, error_message, installed_path, replay_source
             FROM persisted_tasks WHERE job_id = ?1",
        )?;

        let rows = stmt.query_map(rusqlite::params![job_id.0 as i64], |row| {
            let id: i64 = row.get(0)?;
            let kind_str: String = row.get(1)?;
            let state_str: String = row.get(2)?;
            let bytes_total: i64 = row.get(9)?;
            let bytes_completed: i64 = row.get(10)?;

            Ok(PersistedTask {
                replay_source: row.get(13)?,
                id: TaskId(id as u64),
                job_id: job_id.clone(),
                kind: str_to_task_kind(&kind_str),
                state: str_to_task_state(&state_str),
                src_backend: row.get(3)?,
                src_stable_id: row.get(4)?,
                src_display_path: row.get(5)?,
                dst_backend: row.get(6)?,
                dst_stable_id: row.get(7)?,
                dst_display_path: row.get(8)?,
                bytes_total: bytes_total as u64,
                bytes_completed: bytes_completed as u64,
                error_message: row.get(11)?,
                installed_path: row.get(12)?,
            })
        })?;

        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }
}

fn job_state_to_str(state: &JobState) -> &'static str {
    match state {
        JobState::Queued => "Queued",
        JobState::Running => "Running",
        JobState::Paused => "Paused",
        JobState::Verifying => "Verifying",
        JobState::WaitingRemote => "WaitingRemote",
        JobState::UnknownRemoteState => "UnknownRemoteState",
        JobState::Completed => "Completed",
        JobState::Failed => "Failed",
        JobState::Canceled => "Canceled",
    }
}

fn str_to_job_state(s: &str) -> JobState {
    match s {
        "Queued" => JobState::Queued,
        "Running" => JobState::Running,
        "Paused" => JobState::Paused,
        "Verifying" => JobState::Verifying,
        "WaitingRemote" => JobState::WaitingRemote,
        "Completed" => JobState::Completed,
        "Failed" => JobState::Failed,
        "Canceled" => JobState::Canceled,
        // Unknown persisted states become UnknownRemoteState so the caller re-checks them.
        _ => JobState::UnknownRemoteState,
    }
}

fn task_kind_to_str(kind: &TaskKind) -> &'static str {
    match kind {
        TaskKind::Copy => "Copy",
        TaskKind::Move => "Move",
        TaskKind::Mkdir => "Mkdir",
        TaskKind::VerifyLight => "VerifyLight",
        TaskKind::VerifyStrong => "VerifyStrong",
        TaskKind::DeleteSource => "DeleteSource",
    }
}

fn str_to_task_kind(s: &str) -> TaskKind {
    match s {
        "Move" => TaskKind::Move,
        "Mkdir" => TaskKind::Mkdir,
        "VerifyLight" => TaskKind::VerifyLight,
        "VerifyStrong" => TaskKind::VerifyStrong,
        "DeleteSource" => TaskKind::DeleteSource,
        _ => TaskKind::Copy,
    }
}

fn task_state_to_str(state: &TaskState) -> &'static str {
    match state {
        TaskState::Pending => "Pending",
        TaskState::Running => "Running",
        TaskState::Completed => "Completed",
        TaskState::Failed => "Failed",
        TaskState::Skipped => "Skipped",
    }
}

fn str_to_task_state(s: &str) -> TaskState {
    match s {
        "Pending" => TaskState::Pending,
        "Running" => TaskState::Running,
        "Completed" => TaskState::Completed,
        "Skipped" => TaskState::Skipped,
        _ => TaskState::Failed,
    }
}

fn chunk_state_to_str(state: &PersistedChunkState) -> &'static str {
    match state {
        PersistedChunkState::Pending => "Pending",
        PersistedChunkState::Running => "Running",
        PersistedChunkState::Completed => "Completed",
        PersistedChunkState::Failed => "Failed",
    }
}

fn str_to_chunk_state(s: &str) -> PersistedChunkState {
    match s {
        "Pending" => PersistedChunkState::Pending,
        "Running" => PersistedChunkState::Running,
        "Completed" => PersistedChunkState::Completed,
        _ => PersistedChunkState::Failed,
    }
}

#[cfg(test)]
pub(super) mod tests;
