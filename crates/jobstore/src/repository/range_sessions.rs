//! Persistence of resumable range-transfer sessions.

use super::*;

impl JobStoreRepository {
    pub fn save_range_session(&self, session: &PersistedRangeSession) -> Result<(), JobStoreError> {
        if session.file_identity.is_some() {
            return Err(JobStoreError::Io(std::io::Error::other(
                "new range session already has file identity",
            )));
        }
        // Insert only: a competing attempt must not replace another owner's journal.
        let inserted = self.conn.execute(
            "INSERT INTO persisted_range_sessions (job_id, entry_index, session_id, binding, staging_path, total_len)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 FROM persisted_jobs WHERE id = ?1 AND state NOT IN ('Completed', 'Canceled')",
            rusqlite::params![session.job_id.0 as i64, session.entry_index as i64, session.session_id, session.binding, session.staging_path, session.total_len as i64],
        )?;
        if inserted != 1 {
            return Err(JobStoreError::Io(std::io::Error::other(
                "range session requires a resumable job",
            )));
        }
        // The row is committed before filesystem creation. Reacquire a write
        // transaction and recheck it so deletion cannot race creation, while a
        // crash can never leave unjournaled staging behind.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if self
            .load_range_session(&session.job_id, session.entry_index)?
            .as_ref()
            != Some(session)
        {
            return Err(JobStoreError::Io(std::io::Error::other(
                "range session was removed before creation",
            )));
        }
        if let Err(error) = iris_platform_integration::staging::OwnedStage::create(
            &iris_platform_integration::staging::decode_path(&session.staging_path)?,
            &session.binding,
            session.total_len,
        ) {
            // Creation cleans its own partial directory. If cleanup cannot finish,
            // retain the durable intent so a later attempt can safely recover it.
            if error.kind() != std::io::ErrorKind::AlreadyExists
                && self
                    .cleanup_range_session(&session.job_id, session.entry_index)
                    .is_ok()
            {
                tx.commit()?;
            }
            return Err(error.into());
        }
        tx.commit()?;
        Ok(())
    }

    /// Bind only the exact observed session; never replace an existing proof.
    pub fn bind_range_file_identity(
        &self,
        session: &PersistedRangeSession,
        identity: &str,
    ) -> Result<(), JobStoreError> {
        // The file may be installed immediately after this acknowledgement.
        // Unlike ordinary progress rows, this proof must survive a power loss.
        let result = self.full_sync(|| {
            Ok(self.conn.execute(
                "UPDATE persisted_range_sessions SET file_identity = ?1
             WHERE job_id = ?2 AND entry_index = ?3 AND session_id = ?4
             AND binding = ?5 AND staging_path = ?6 AND total_len = ?7
             AND file_identity IS ?8 AND (file_identity IS NULL OR file_identity = ?1)",
                rusqlite::params![
                    identity,
                    session.job_id.0 as i64,
                    session.entry_index as i64,
                    session.session_id,
                    session.binding,
                    session.staging_path,
                    session.total_len as i64,
                    session.file_identity
                ],
            )?)
        })?;
        if result != 1 {
            return Err(JobStoreError::Io(std::io::Error::other(
                "range file identity changed",
            )));
        }
        Ok(())
    }

    /// Validates every completed checksum and advances a durable session marker
    /// in one FULL-synchronous transaction before the stage may be installed.
    /// The marker write forces a WAL commit that synchronizes prior NORMAL writes.
    pub fn persist_range_chunk_checksums(
        &self,
        session: &PersistedRangeSession,
        ranges: &[(u64, u64)],
    ) -> Result<(), JobStoreError> {
        use rusqlite::OptionalExtension;

        let invalid = || {
            JobStoreError::Io(std::io::Error::other(
                "range checksum journal does not match installation plan",
            ))
        };
        let job_id = i64::try_from(session.job_id.0).map_err(|_| invalid())?;
        let entry_index = i64::try_from(session.entry_index).map_err(|_| invalid())?;
        if ranges.is_empty() || i64::try_from(session.total_len).is_err() {
            return Err(invalid());
        }
        let mut next_offset = 0u64;
        for (offset, len) in ranges {
            if *offset != next_offset
                || *len == 0
                || i64::try_from(*offset).is_err()
                || i64::try_from(*len).is_err()
            {
                return Err(invalid());
            }
            next_offset = offset.checked_add(*len).ok_or_else(invalid)?;
        }
        if next_offset != session.total_len {
            return Err(invalid());
        }

        let stage_etag = format!("stage:{}", session.session_id);
        self.full_sync(|| {
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if self
                .load_range_session(&session.job_id, session.entry_index)?
                .as_ref()
                != Some(session)
            {
                return Err(JobStoreError::Io(std::io::Error::other(
                    "range session changed before checksum durability barrier",
                )));
            }
            let row_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM persisted_task_chunks
                 WHERE job_id = ?1 AND entry_index = ?2 AND etag = ?3",
                rusqlite::params![job_id, entry_index, stage_etag],
                |row| row.get(0),
            )?;
            if usize::try_from(row_count).ok() != Some(ranges.len()) {
                return Err(invalid());
            }

            for (offset, len) in ranges {
                let row = tx
                    .query_row(
                        "SELECT chunk_len, state, etag, checksum
                         FROM persisted_task_chunks
                         WHERE job_id = ?1 AND entry_index = ?2 AND offset = ?3",
                        rusqlite::params![job_id, entry_index, *offset as i64],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                            ))
                        },
                    )
                    .optional()?
                    .ok_or_else(invalid)?;
                let (stored_len, state, etag, checksum) = row;
                let valid_checksum = checksum.as_deref().is_some_and(|value| {
                    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
                if stored_len != *len as i64
                    || state != "Completed"
                    || etag.as_deref() != Some(stage_etag.as_str())
                    || !valid_checksum
                {
                    return Err(invalid());
                }
            }
            let marked = tx.execute(
                "UPDATE persisted_range_sessions
                 SET checksum_barrier_generation = checksum_barrier_generation + 1
                 WHERE job_id = ?1 AND entry_index = ?2 AND session_id = ?3
                   AND binding = ?4 AND staging_path = ?5 AND total_len = ?6
                   AND file_identity IS ?7
                   AND typeof(checksum_barrier_generation) = 'integer'
                   AND checksum_barrier_generation >= 0
                   AND checksum_barrier_generation < ?8",
                rusqlite::params![
                    job_id,
                    entry_index,
                    session.session_id,
                    session.binding,
                    session.staging_path,
                    session.total_len as i64,
                    session.file_identity,
                    i64::MAX
                ],
            )?;
            if marked != 1 {
                return Err(invalid());
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load_range_session(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<Option<PersistedRangeSession>, JobStoreError> {
        use rusqlite::OptionalExtension;
        Ok(self.conn.query_row(
            "SELECT session_id, binding, staging_path, total_len, file_identity FROM persisted_range_sessions WHERE job_id = ?1 AND entry_index = ?2",
            rusqlite::params![job_id.0 as i64, entry_index as i64],
            |row| Ok(PersistedRangeSession { job_id: job_id.clone(), entry_index, session_id: row.get(0)?, binding: row.get(1)?, staging_path: row.get(2)?, total_len: row.get::<_, i64>(3)? as u64, file_identity: row.get(4)? }),
        ).optional()?)
    }

    pub fn remove_range_session(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<(), JobStoreError> {
        self.remove_range_session_checked(job_id, entry_index, None)
    }

    /// A transfer may discard only the exact session it observed, not a successor
    /// admitted by another attempt between its read and this write transaction.
    pub fn discard_range_session(
        &self,
        session: &PersistedRangeSession,
    ) -> Result<(), JobStoreError> {
        self.remove_range_session_checked(&session.job_id, session.entry_index, Some(session))
    }

    fn remove_range_session_checked(
        &self,
        job_id: &JobId,
        entry_index: u64,
        expected: Option<&PersistedRangeSession>,
    ) -> Result<(), JobStoreError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if let Some(expected) = expected {
            if self.load_range_session(job_id, entry_index)?.as_ref() != Some(expected) {
                return Err(JobStoreError::Io(std::io::Error::other(
                    "range session changed before cleanup",
                )));
            }
        }
        self.cleanup_range_session(job_id, entry_index)?;
        self.prune_finished(job_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Caller holds the write transaction, excluding new session admission until
    /// both filesystem cleanup and journal deletion have completed.
    fn cleanup_range_session(&self, job_id: &JobId, entry_index: u64) -> Result<(), JobStoreError> {
        if let Some(session) = self.load_range_session(job_id, entry_index)? {
            iris_platform_integration::staging::remove(
                &iris_platform_integration::staging::decode_path(&session.staging_path)?,
                &session.binding,
                session.total_len,
            )?;
        }
        for table in ["persisted_range_sessions", "persisted_task_chunks"] {
            self.conn.execute(
                &format!("DELETE FROM {table} WHERE job_id = ?1 AND entry_index = ?2"),
                rusqlite::params![job_id.0 as i64, entry_index as i64],
            )?;
        }
        Ok(())
    }

    pub(super) fn cleanup_range_sessions(&self, job_id: &JobId) -> Result<(), JobStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT entry_index FROM persisted_range_sessions WHERE job_id = ?1")?;
        let entries = stmt
            .query_map([job_id.0 as i64], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for entry in entries {
            self.cleanup_range_session(job_id, entry as u64)?;
        }
        Ok(())
    }
}
