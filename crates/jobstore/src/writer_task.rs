use crate::repository::{
    JobStoreError, JobStoreRepository, MoveRecovery, PersistedChunkStateRow, PersistedJob,
    PersistedMultipartUpload, PersistedRangeSession,
};
use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskState};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::warn;

const WRITE_CHANNEL_CAPACITY: usize = 1024;

/// Bounds collection of each writer batch, measured from its first command.
///
/// The default is a 16 ms window and at most 1024 commands. Store constructors
/// reject zero windows, zero command limits, and windows that overflow `Instant`.
#[derive(Clone, Copy, Debug)]
pub struct WriterBatchPolicy {
    /// Maximum collection time from receipt of the first command.
    pub window: Duration,
    /// Maximum commands per batch, including barriers and the first command.
    pub max_commands: usize,
}

impl Default for WriterBatchPolicy {
    fn default() -> Self {
        Self {
            window: Duration::from_millis(16),
            max_commands: 1024,
        }
    }
}

impl WriterBatchPolicy {
    fn validate(self) -> Result<(), JobStoreError> {
        if self.window.is_zero()
            || self.max_commands == 0
            || Instant::now().checked_add(self.window).is_none()
        {
            return Err(JobStoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "writer batch policy requires a nonzero, representable window and command limit",
            )));
        }
        Ok(())
    }
}

enum WriteCommand {
    Read(Box<dyn FnOnce(&JobStoreRepository) + Send>),
    InsertMoveRecovery {
        intent: MoveRecovery,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    RemoveMoveRecovery {
        intent: MoveRecovery,
        guard: Box<dyn Send>,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    SaveJob {
        job: PersistedJob,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    UpdateTaskProgress {
        task_id: TaskId,
        bytes_completed: u64,
    },
    UpdateTaskState {
        task_id: TaskId,
        state: TaskState,
        error_message: Option<String>,
        installed_path: Option<String>,
    },
    UpdateJobState {
        job_id: JobId,
        state: JobState,
        updated_at: String,
    },
    UpsertChunkState {
        chunk: PersistedChunkStateRow,
    },
    SaveRangeSession {
        session: PersistedRangeSession,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    BindRangeFileIdentity {
        session: PersistedRangeSession,
        identity: String,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    PersistRangeChunkChecksums {
        session: PersistedRangeSession,
        ranges: Vec<(u64, u64)>,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    RemoveRangeSession {
        job_id: JobId,
        entry_index: u64,
        expected: Option<PersistedRangeSession>,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    SaveMultipartUpload {
        upload: PersistedMultipartUpload,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    RemoveMultipartUpload {
        job_id: JobId,
        entry_index: u64,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    Flush {
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    Shutdown,
}

pub struct JobStore {
    reader_db_path: Option<std::path::PathBuf>,
    writer: JobStoreWriterTask,
}

impl JobStore {
    pub fn open(db_path: &Path) -> Result<Self, JobStoreError> {
        Self::open_with_policy(db_path, WriterBatchPolicy::default())
    }

    /// Open a store with bounded writer batches. Invalid policies return an
    /// `InvalidInput` I/O error before opening the database.
    pub fn open_with_policy(
        db_path: &Path,
        policy: WriterBatchPolicy,
    ) -> Result<Self, JobStoreError> {
        policy.validate()?;
        let repository = JobStoreRepository::open(db_path)?;
        Ok(Self {
            // Reopen the resolved filename, not a relative path or writer URI.
            reader_db_path: repository.disk_path().map(Path::to_path_buf),
            writer: JobStoreWriterTask::spawn(repository, policy)?,
        })
    }

    /// Isolated, volatile store. Move recovery requires a persistent database.
    pub fn open_in_memory() -> Result<Self, JobStoreError> {
        Self::open_in_memory_with_policy(WriterBatchPolicy::default())
    }

    /// Like `open_in_memory`, with the policy validation of `open_with_policy`.
    pub fn open_in_memory_with_policy(policy: WriterBatchPolicy) -> Result<Self, JobStoreError> {
        policy.validate()?;
        Ok(Self {
            reader_db_path: None,
            writer: JobStoreWriterTask::spawn(JobStoreRepository::open_in_memory()?, policy)?,
        })
    }

    /// Whether SQLite opened a named database that can be reopened for recovery.
    pub fn is_file_backed(&self) -> bool {
        self.reader_db_path.is_some()
    }

    /// Wait for a durable insert; never overwrite an existing intent.
    pub fn insert_move_recovery(&self, intent: &MoveRecovery) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::InsertMoveRecovery {
                intent: intent.clone(),
                ack,
            })
    }

    /// Wait for durable removal of the exact resolved intent.
    /// The writer holds the caller's proof through removal and drops it before
    /// replying. A timeout does not cancel queued work: the outcome is unknown.
    /// Reload the journal after the writer drains before deciding what to do.
    pub fn remove_move_recovery(
        &self,
        intent: &MoveRecovery,
        guard: impl Send + 'static,
    ) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::RemoveMoveRecovery {
                intent: intent.clone(),
                guard: Box::new(guard),
                ack,
            })
    }

    /// Read one validated intent by its exact recovery ID.
    pub fn move_recovery(&self, id: &str) -> Result<Option<MoveRecovery>, JobStoreError> {
        let id = id.to_owned();
        self.with_reader(move |reader| reader.move_recovery(&id))
    }

    /// Read at most `limit` intents strictly after `after`, starting with `None`.
    pub fn move_recoveries(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<MoveRecovery>, JobStoreError> {
        let after = after.map(str::to_owned);
        self.with_reader(move |reader| reader.move_recoveries(after.as_deref(), limit))
    }

    /// Whether any durable intent still refers to `(volume, recovery_parent)`.
    /// Lookup failure must be treated as referenced: preservation is the safe
    /// default.
    pub fn move_recovery_referenced(
        &self,
        volume: u64,
        recovery_parent: u64,
    ) -> Result<bool, JobStoreError> {
        self.with_reader(move |reader| reader.move_recovery_referenced(volume, recovery_parent))
    }

    pub fn save_job(&self, job: &PersistedJob) -> Result<(), JobStoreError> {
        self.writer.save_job(job.clone())
    }

    pub fn load_job(&self, job_id: &JobId) -> Result<Option<PersistedJob>, JobStoreError> {
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_job(&job_id))
    }

    pub fn load_all_incomplete_jobs(&self) -> Result<Vec<PersistedJob>, JobStoreError> {
        self.with_reader(JobStoreRepository::load_all_incomplete_jobs)
    }

    pub fn update_task_progress(
        &self,
        task_id: &TaskId,
        bytes_completed: u64,
    ) -> Result<(), JobStoreError> {
        self.writer
            .update_task_progress(task_id.clone(), bytes_completed)
    }

    pub fn update_task_state(
        &self,
        task_id: &TaskId,
        state: &TaskState,
        error_message: Option<&str>,
    ) -> Result<(), JobStoreError> {
        self.update_task_state_with_installed_path(task_id, state, error_message, None)
    }

    pub fn update_task_state_with_installed_path(
        &self,
        task_id: &TaskId,
        state: &TaskState,
        error_message: Option<&str>,
        installed_path: Option<&str>,
    ) -> Result<(), JobStoreError> {
        self.writer.update_task_state(
            task_id.clone(),
            state.clone(),
            error_message.map(str::to_string),
            installed_path.map(str::to_string),
        )
    }

    pub fn update_job_state(
        &self,
        job_id: &JobId,
        state: &JobState,
        updated_at: &str,
    ) -> Result<(), JobStoreError> {
        self.writer
            .update_job_state(job_id.clone(), state.clone(), updated_at.to_string())
    }

    pub fn upsert_chunk_state(&self, chunk: &PersistedChunkStateRow) -> Result<(), JobStoreError> {
        self.writer.upsert_chunk_state(chunk.clone())
    }

    pub fn flush(&self) -> Result<(), JobStoreError> {
        self.writer.flush()
    }

    pub fn load_chunk_states(
        &self,
        job_id: &JobId,
    ) -> Result<Vec<PersistedChunkStateRow>, JobStoreError> {
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_chunk_states(&job_id))
    }

    pub fn save_range_session(&self, session: &PersistedRangeSession) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::SaveRangeSession {
                session: session.clone(),
                ack,
            })
    }

    pub fn bind_range_file_identity(
        &self,
        session: &PersistedRangeSession,
        identity: &str,
    ) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::BindRangeFileIdentity {
                session: session.clone(),
                identity: identity.into(),
                ack,
            })
    }

    /// Commit the complete checksum set for this staging session with FULL
    /// synchronous durability before its data is installed at the final path.
    pub fn persist_range_chunk_checksums(
        &self,
        session: &PersistedRangeSession,
        ranges: &[(u64, u64)],
    ) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::PersistRangeChunkChecksums {
                session: session.clone(),
                ranges: ranges.to_vec(),
                ack,
            })
    }

    pub fn load_range_session(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<Option<PersistedRangeSession>, JobStoreError> {
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_range_session(&job_id, entry_index))
    }

    pub fn remove_range_session(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::RemoveRangeSession {
                job_id: job_id.clone(),
                entry_index,
                expected: None,
                ack,
            })
    }

    pub fn discard_range_session(
        &self,
        session: &PersistedRangeSession,
    ) -> Result<(), JobStoreError> {
        self.writer
            .send_with_ack(|ack| WriteCommand::RemoveRangeSession {
                job_id: session.job_id.clone(),
                entry_index: session.entry_index,
                expected: Some(session.clone()),
                ack,
            })
    }

    pub fn save_multipart_upload(
        &self,
        upload: &PersistedMultipartUpload,
    ) -> Result<(), JobStoreError> {
        self.writer.save_multipart_upload(upload.clone())
    }

    pub fn load_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<Option<PersistedMultipartUpload>, JobStoreError> {
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_multipart_upload(&job_id, entry_index))
    }

    pub fn remove_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<(), JobStoreError> {
        self.writer
            .remove_multipart_upload(job_id.clone(), entry_index)
    }

    fn with_reader<T: Send + 'static>(
        &self,
        read: impl FnOnce(&JobStoreRepository) -> Result<T, JobStoreError> + Send + 'static,
    ) -> Result<T, JobStoreError> {
        if let Some(path) = &self.reader_db_path {
            return read(&JobStoreRepository::open_reader(path)?);
        }
        // A new connection would see a different temporary or in-memory database.
        self.writer.send_with_ack(|ack| {
            WriteCommand::Read(Box::new(move |repository| {
                let _ = ack.send(read(repository));
            }))
        })
    }
}

struct JobStoreWriterTask {
    tx: SyncSender<WriteCommand>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl JobStoreWriterTask {
    fn spawn(
        repository: JobStoreRepository,
        policy: WriterBatchPolicy,
    ) -> Result<Self, JobStoreError> {
        let (tx, rx) = mpsc::sync_channel(WRITE_CHANNEL_CAPACITY);
        let join_handle = thread::Builder::new()
            .name("iris-jobstore-writer".to_string())
            .spawn(move || writer_loop(repository, rx, policy))
            .map_err(JobStoreError::Io)?;
        Ok(Self {
            tx,
            join_handle: Mutex::new(Some(join_handle)),
        })
    }

    fn save_job(&self, job: PersistedJob) -> Result<(), JobStoreError> {
        self.send_with_ack(|ack| WriteCommand::SaveJob { job, ack })
    }

    fn update_task_progress(
        &self,
        task_id: TaskId,
        bytes_completed: u64,
    ) -> Result<(), JobStoreError> {
        self.send(WriteCommand::UpdateTaskProgress {
            task_id,
            bytes_completed,
        })
    }

    fn update_task_state(
        &self,
        task_id: TaskId,
        state: TaskState,
        error_message: Option<String>,
        installed_path: Option<String>,
    ) -> Result<(), JobStoreError> {
        self.send(WriteCommand::UpdateTaskState {
            task_id,
            state,
            error_message,
            installed_path,
        })
    }

    fn update_job_state(
        &self,
        job_id: JobId,
        state: JobState,
        updated_at: String,
    ) -> Result<(), JobStoreError> {
        self.send(WriteCommand::UpdateJobState {
            job_id,
            state,
            updated_at,
        })
    }

    fn upsert_chunk_state(&self, chunk: PersistedChunkStateRow) -> Result<(), JobStoreError> {
        self.send(WriteCommand::UpsertChunkState { chunk })
    }

    fn save_multipart_upload(&self, upload: PersistedMultipartUpload) -> Result<(), JobStoreError> {
        self.send_with_ack(|ack| WriteCommand::SaveMultipartUpload { upload, ack })
    }

    fn remove_multipart_upload(
        &self,
        job_id: JobId,
        entry_index: u64,
    ) -> Result<(), JobStoreError> {
        self.send_with_ack(|ack| WriteCommand::RemoveMultipartUpload {
            job_id,
            entry_index,
            ack,
        })
    }

    fn flush(&self) -> Result<(), JobStoreError> {
        self.send_with_ack(|ack| WriteCommand::Flush { ack })
    }

    fn send(&self, command: WriteCommand) -> Result<(), JobStoreError> {
        self.tx.send(command).map_err(writer_channel_error)
    }

    fn send_with_ack<T>(
        &self,
        command: impl FnOnce(mpsc::Sender<Result<T, JobStoreError>>) -> WriteCommand,
    ) -> Result<T, JobStoreError> {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.send(command(ack_tx))?;
        ack_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(writer_channel_error)?
    }
}

impl Drop for JobStoreWriterTask {
    fn drop(&mut self) {
        let _ = self.tx.send(WriteCommand::Shutdown);
        let _ = self
            .join_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

// The first command counts toward the limit, including when it is Shutdown.
fn collect_batch(
    first_command: WriteCommand,
    rx: &Receiver<WriteCommand>,
    policy: WriterBatchPolicy,
) -> (Vec<WriteCommand>, bool) {
    let deadline = Instant::now() + policy.window;
    let mut shutdown_requested = matches!(first_command, WriteCommand::Shutdown);
    let mut batch = vec![first_command];
    while !shutdown_requested && batch.len() < policy.max_commands {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(command) => {
                shutdown_requested = matches!(command, WriteCommand::Shutdown);
                batch.push(command);
            }
            Err(RecvTimeoutError::Disconnected) => {
                shutdown_requested = true;
                break;
            }
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    (batch, shutdown_requested)
}

// Only plain replacements can supersede earlier writes. Everything else is
// an ordering barrier, including job transitions that clean up range sessions.
fn batch_keep_mask(batch: &[WriteCommand]) -> Vec<bool> {
    #[derive(Hash, PartialEq, Eq)]
    enum Key<'a> {
        Progress(&'a TaskId),
        Job(&'a JobId),
        Chunk(&'a JobId, u64, u64),
    }

    let mut seen = std::collections::HashSet::new();
    let mut keep = vec![true; batch.len()];
    for (command, retain) in batch.iter().zip(&mut keep).rev() {
        let key = match command {
            WriteCommand::UpdateTaskProgress { task_id, .. } => Key::Progress(task_id),
            WriteCommand::UpdateJobState { job_id, state, .. }
                if !matches!(state, JobState::Completed | JobState::Canceled) =>
            {
                Key::Job(job_id)
            }
            WriteCommand::UpsertChunkState { chunk } => {
                Key::Chunk(&chunk.job_id, chunk.entry_index, chunk.offset)
            }
            _ => {
                seen = Default::default();
                continue;
            }
        };
        *retain = seen.insert(key);
    }
    keep
}

#[tracing::instrument(skip(repository, rx))]
fn writer_loop(
    repository: JobStoreRepository,
    rx: Receiver<WriteCommand>,
    policy: WriterBatchPolicy,
) {
    while let Ok(first_command) = rx.recv() {
        let (batch, shutdown_requested) = collect_batch(first_command, &rx, policy);

        let keep = batch_keep_mask(&batch);
        for (command, keep) in batch.into_iter().zip(keep) {
            if !keep {
                continue;
            }
            if let Err(error) = apply_command(&repository, command) {
                warn!("jobstore writer task command failed: {error}");
            }
        }

        if shutdown_requested {
            break;
        }
    }
}

fn apply_command(
    repository: &JobStoreRepository,
    command: WriteCommand,
) -> Result<(), JobStoreError> {
    match command {
        WriteCommand::Read(read) => {
            read(repository);
            Ok(())
        }
        WriteCommand::InsertMoveRecovery { intent, ack } => {
            send_repository_result(ack, repository.insert_move_recovery(&intent))
        }
        WriteCommand::RemoveMoveRecovery { intent, guard, ack } => {
            let result = repository.remove_move_recovery(&intent);
            drop(guard);
            send_repository_result(ack, result)
        }
        WriteCommand::SaveJob { job, ack } => {
            send_repository_result(ack, repository.save_job(&job))
        }
        WriteCommand::UpdateTaskProgress {
            task_id,
            bytes_completed,
        } => repository.update_task_progress(&task_id, bytes_completed),
        WriteCommand::UpdateTaskState {
            task_id,
            state,
            error_message,
            installed_path,
        } => repository.update_task_state_with_installed_path(
            &task_id,
            &state,
            error_message.as_deref(),
            installed_path.as_deref(),
        ),
        WriteCommand::UpdateJobState {
            job_id,
            state,
            updated_at,
        } => repository.update_job_state(&job_id, &state, &updated_at),
        WriteCommand::UpsertChunkState { chunk } => repository.upsert_chunk_state(&chunk),
        WriteCommand::SaveRangeSession { session, ack } => {
            send_repository_result(ack, repository.save_range_session(&session))
        }
        WriteCommand::BindRangeFileIdentity {
            session,
            identity,
            ack,
        } => send_repository_result(
            ack,
            repository.bind_range_file_identity(&session, &identity),
        ),
        WriteCommand::PersistRangeChunkChecksums {
            session,
            ranges,
            ack,
        } => send_repository_result(
            ack,
            repository.persist_range_chunk_checksums(&session, &ranges),
        ),
        WriteCommand::RemoveRangeSession {
            job_id,
            entry_index,
            expected,
            ack,
        } => send_repository_result(
            ack,
            match expected {
                Some(session) => repository.discard_range_session(&session),
                None => repository.remove_range_session(&job_id, entry_index),
            },
        ),
        WriteCommand::SaveMultipartUpload { upload, ack } => {
            send_repository_result(ack, repository.save_multipart_upload(&upload))
        }
        WriteCommand::RemoveMultipartUpload {
            job_id,
            entry_index,
            ack,
        } => send_repository_result(
            ack,
            repository.remove_multipart_upload(&job_id, entry_index),
        ),
        WriteCommand::Flush { ack } => {
            let _ = ack.send(Ok(()));
            Ok(())
        }
        WriteCommand::Shutdown => Ok(()),
    }
}

fn send_repository_result(
    ack: mpsc::Sender<Result<(), JobStoreError>>,
    result: Result<(), JobStoreError>,
) -> Result<(), JobStoreError> {
    let response = result.as_ref().map(|_| ()).map_err(writer_result_clone);
    let _ = ack.send(response);
    result
}

fn writer_channel_error<T>(error: T) -> JobStoreError
where
    T: std::fmt::Display,
{
    JobStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        error.to_string(),
    ))
}

fn writer_result_clone(error: &JobStoreError) -> JobStoreError {
    match error {
        JobStoreError::Database(inner) => {
            JobStoreError::Io(std::io::Error::other(inner.to_string()))
        }
        JobStoreError::Io(inner) => {
            JobStoreError::Io(std::io::Error::new(inner.kind(), inner.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{
        PersistedChunkState, PersistedChunkStateRow, PersistedJob, PersistedTask,
    };
    use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskKind};

    fn sample_job() -> PersistedJob {
        PersistedJob {
            id: JobId(1),
            state: JobState::Queued,
            created_at: "2025-01-01T00:00:00Z".into(),
            updated_at: "2025-01-01T00:00:00Z".into(),
            description: "sample".into(),
            retained_move: false,
            tasks: vec![PersistedTask {
                id: TaskId(7),
                job_id: JobId(1),
                kind: TaskKind::Copy,
                state: TaskState::Pending,
                src_backend: Some("local".into()),
                src_stable_id: Some("src".into()),
                src_display_path: Some("/tmp/src".into()),
                dst_backend: Some("local".into()),
                dst_stable_id: Some("dst".into()),
                dst_display_path: Some("/tmp/dst".into()),
                installed_path: None,
                bytes_total: 1024,
                bytes_completed: 0,
                error_message: None,
            }],
        }
    }

    fn progress(bytes_completed: u64) -> WriteCommand {
        WriteCommand::UpdateTaskProgress {
            task_id: TaskId(7),
            bytes_completed,
        }
    }

    #[test]
    fn only_replace_updates_between_barriers() {
        let job = |state| WriteCommand::UpdateJobState {
            job_id: JobId(1),
            state,
            updated_at: String::new(),
        };
        let (ack, _rx) = mpsc::channel();
        for barrier in [
            WriteCommand::Flush { ack: ack.clone() },
            WriteCommand::SaveJob {
                job: sample_job(),
                ack,
            },
            WriteCommand::Read(Box::new(|_| {})),
            job(JobState::Completed),
            job(JobState::Canceled),
        ] {
            let batch = [
                progress(1),
                job(JobState::Queued),
                progress(2),
                job(JobState::Running),
                barrier,
                progress(3),
                job(JobState::Paused),
                progress(4),
            ];
            assert_eq!(
                batch_keep_mask(&batch),
                [false, false, true, true, true, false, true, true]
            );
        }
    }

    #[test]
    fn invalid_batch_policies_are_rejected() {
        for policy in [
            WriterBatchPolicy {
                window: Duration::ZERO,
                ..WriterBatchPolicy::default()
            },
            WriterBatchPolicy {
                max_commands: 0,
                ..WriterBatchPolicy::default()
            },
            WriterBatchPolicy {
                window: Duration::MAX,
                ..WriterBatchPolicy::default()
            },
        ] {
            assert!(matches!(
                JobStore::open_in_memory_with_policy(policy),
                Err(JobStoreError::Io(error))
                    if error.kind() == std::io::ErrorKind::InvalidInput
            ));
        }
    }

    #[test]
    fn batch_collection_caps_continuously_available_commands() {
        let (tx, rx) = mpsc::sync_channel(16);
        for value in 0..16 {
            tx.send(progress(value)).unwrap();
        }
        let policy = WriterBatchPolicy {
            window: Duration::from_millis(10),
            max_commands: 4,
        };
        let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
        assert!(!shutdown);
        assert!(!batch.is_empty());
        assert!(batch.len() <= policy.max_commands);
        let remaining = rx.try_iter().count();
        assert_eq!(batch.len() + remaining, 16);
        assert!(remaining >= 12);
    }

    #[test]
    fn batch_collection_stops_at_shutdown_or_disconnect() {
        let policy = WriterBatchPolicy {
            window: Duration::from_secs(5),
            ..WriterBatchPolicy::default()
        };
        for shutdown_first in [false, true] {
            let (tx, rx) = mpsc::sync_channel(3);
            if !shutdown_first {
                tx.send(progress(1)).unwrap();
            }
            tx.send(WriteCommand::Shutdown).unwrap();
            tx.send(progress(2)).unwrap();
            let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
            assert!(shutdown);
            assert_eq!(batch.len(), if shutdown_first { 1 } else { 2 });
            assert!(matches!(batch.last(), Some(WriteCommand::Shutdown)));
            assert_eq!(rx.try_iter().count(), 1);
        }

        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(progress(1)).unwrap();
        tx.send(progress(2)).unwrap();
        drop(tx);
        let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
        assert!(shutdown);
        assert_eq!(batch.len(), 2);
    }

    #[test]
    fn flush_is_acknowledged_before_sustained_producer_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let store = JobStore::open_with_policy(
            &directory.path().join("jobs.sqlite3"),
            WriterBatchPolicy {
                window: Duration::from_millis(25),
                // At one update per ms this cannot trigger within the ack bound:
                // the elapsed-time bound, not the size bound, must flush the batch.
                max_commands: 1024,
            },
        )
        .unwrap();
        store.save_job(&sample_job()).unwrap();
        let tx = store.writer.tx.clone();
        let (ack_tx, ack_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let producer = thread::spawn(move || {
            let start = Instant::now();
            tx.send(progress(1)).unwrap();
            tx.send(WriteCommand::Flush { ack: ack_tx }).unwrap();
            let mut value = 1;
            while start.elapsed() < Duration::from_millis(1500) {
                value += 1;
                tx.send(progress(value)).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
            done_tx.send(()).unwrap();
            value
        });

        let ack = ack_rx.recv_timeout(Duration::from_millis(500));
        let still_sending = matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        // Join even on failure so no producer outlives the test or its database.
        let final_progress = producer.join().unwrap();
        ack.expect("flush ack within 500 ms of a 1500 ms producer run")
            .expect("successful flush");
        assert!(still_sending, "flush must not wait for producer idle");
        store.flush().unwrap();
        let loaded = store.load_job(&JobId(1)).unwrap().unwrap();
        assert_eq!(loaded.tasks[0].bytes_completed, final_progress);
    }

    #[test]
    fn volatile_store_refuses_move_recovery() {
        let store = JobStore::open_in_memory().unwrap();
        let intent = crate::repository::tests::recovery(&std::env::temp_dir(), "a");
        assert!(store.insert_move_recovery(&intent).is_err());
        assert!(store.move_recoveries(None, 1).is_err());
        assert!(store.move_recovery_referenced(1, 3).is_err());
        assert!(store.remove_move_recovery(&intent, ()).is_err());
    }

    #[test]
    fn queued_removal_holds_guard_past_caller_disconnect_until_commit() {
        struct Probe {
            reader: JobStoreRepository,
            id: String,
            dropped: mpsc::Sender<bool>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                let removed = self.reader.move_recovery(&self.id).unwrap().is_none();
                self.dropped.send(removed).unwrap();
            }
        }

        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("jobs.sqlite3");
        let repo = JobStoreRepository::open(&db).unwrap();
        let intent = crate::repository::tests::recovery(root.path(), "b");
        repo.insert_move_recovery(&intent).unwrap();
        let (dropped, observed) = mpsc::channel();
        let guard = Box::new(Probe {
            reader: JobStoreRepository::open(&db).unwrap(),
            id: intent.recovery_id.clone(),
            dropped,
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let (ack, caller) = mpsc::channel();
        tx.send(WriteCommand::RemoveMoveRecovery { intent, guard, ack })
            .unwrap();
        // Model an expired reply timeout before the writer takes the command.
        drop(caller);
        assert_eq!(observed.try_recv(), Err(mpsc::TryRecvError::Empty));
        apply_command(&repo, rx.recv().unwrap()).unwrap();
        assert!(observed.try_recv().unwrap(), "guard dropped before commit");
    }

    #[test]
    fn recovery_acknowledges_durable_exact_changes() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("jobs.sqlite3");
        let intent = crate::repository::tests::recovery(root.path(), "b");
        let store = JobStore::open(&db).unwrap();
        store.insert_move_recovery(&intent).unwrap();
        assert!(store.insert_move_recovery(&intent).is_err());
        drop(store);

        let store = JobStore::open(&db).unwrap();
        let mut stale = intent.clone();
        stale.source -= 1;
        assert!(store.remove_move_recovery(&stale, ()).is_err());
        assert!(store.move_recoveries(Some("a"), 1).unwrap() == [intent.clone()]);
        assert!(store.move_recoveries(Some("b"), 1).unwrap().is_empty());
        store.remove_move_recovery(&intent, ()).unwrap();
        assert!(JobStore::open(&db)
            .unwrap()
            .move_recoveries(None, 1)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn disk_reader_sees_only_committed_jobs_and_never_initializes_storage() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("jobs.sqlite3");
        let store = JobStore::open(&db).unwrap();
        let job = sample_job();
        store.save_job(&job).unwrap();
        let mut writer = rusqlite::Connection::open(&db).unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute("UPDATE persisted_jobs SET description = 'changed'", [])
            .unwrap();
        let load = || store.load_job(&job.id);
        assert_eq!(load().unwrap().unwrap().description, job.description);
        let held = JobStoreRepository::open_reader(&db).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            held.load_job(&job.id).unwrap().unwrap().description,
            job.description
        );
        assert_eq!(load().unwrap().unwrap().description, "changed");
        drop(held);

        writer.pragma_update(None, "user_version", 0).unwrap();
        assert!(load().is_err());
        assert_eq!(
            writer
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let missing = root.path().join("missing.sqlite3");
        assert!(JobStoreRepository::open_reader(&missing).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn volatile_jobs_are_isolated() {
        for store in [
            JobStore::open_in_memory().unwrap(),
            JobStore::open(Path::new(":memory:")).unwrap(),
            JobStore::open(Path::new("")).unwrap(),
        ] {
            assert!(!store.is_file_backed());
            let job = sample_job();
            store.save_job(&job).expect("save job");
            store
                .update_task_progress(&TaskId(7), 512)
                .expect("update progress");
            store.flush().expect("flush writer");

            let loaded = store
                .load_job(&JobId(1))
                .expect("load job")
                .expect("job should exist");
            assert_eq!(loaded.tasks[0].bytes_completed, 512);
        }
        let other = JobStore::open_in_memory().unwrap();
        assert!(other.load_all_incomplete_jobs().unwrap().is_empty());
    }

    #[test]
    fn writer_task_batches_chunk_state_updates() {
        let store = JobStore::open_in_memory().expect("open job store");
        let job = sample_job();
        store.save_job(&job).expect("save job");

        let mut chunk = PersistedChunkStateRow {
            job_id: JobId(1),
            entry_index: 0,
            offset: 0,
            len: 8 * 1024 * 1024,
            state: PersistedChunkState::Running,
            etag: None,
            checksum: None,
        };
        store
            .upsert_chunk_state(&chunk)
            .expect("upsert running chunk");
        chunk.state = PersistedChunkState::Completed;
        chunk.checksum = Some("sha256:done".to_string());
        store
            .upsert_chunk_state(&chunk)
            .expect("upsert completed chunk");
        store.flush().expect("flush writer");

        let chunks = store
            .load_chunk_states(&JobId(1))
            .expect("load chunk states");
        assert_eq!(chunks, vec![chunk]);
    }
}
