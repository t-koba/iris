use crate::repository::{
    JobStoreError, JobStoreRepository, MoveRecovery, PersistedChunkStateRow, PersistedJob,
    PersistedMultipartUpload, PersistedRangeSession, UploadCleanup,
};
use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskState};
use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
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
    CancelInFlight(JobId, String),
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
        expected: String,
        job_id: JobId,
        entry_index: u64,
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    Flush {
        ack: mpsc::Sender<Result<(), JobStoreError>>,
    },
    Shutdown,
}

// Job ids pack a window slot and a 32-bit sequence. Leave room for the
// per-job task numbers in SQLite's signed INTEGER primary key.
pub const TASKS_PER_JOB: u64 = 1_000_000;
const SLOT_SIZE: u64 = 1 << 32;
const SLOT_COUNT: u64 = i64::MAX as u64 / TASKS_PER_JOB / SLOT_SIZE;

#[derive(Default)]
struct JobSlots {
    locks: BTreeMap<u64, File>,
    allocated_through: u64,
}

impl JobSlots {
    fn claim(repo: &JobStoreRepository) -> Result<Self, JobStoreError> {
        let Some(path) = repo.disk_path() else {
            return Ok(Self::default());
        };
        // Discover candidates only. Read jobs from a fresh snapshot after
        // acquiring ownership, never from before the previous writer exited.
        let mut candidates = repo
            .job_ids()?
            .into_iter()
            .map(|(id, _)| id.0 / SLOT_SIZE)
            .collect::<std::collections::BTreeSet<_>>();
        let mut slots = BTreeMap::new();
        for slot in 0..SLOT_COUNT {
            if !slots.is_empty() && candidates.is_empty() {
                break;
            }
            if !candidates.remove(&slot) && !slots.is_empty() {
                continue;
            }
            // Reuse stable lock names. Unlinking them would let another
            // process lock a different inode while a window still owns one.
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".{slot}.lock"));
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(name)?;
            match file.try_lock() {
                Ok(()) => {
                    slots.insert(slot, file);
                }
                Err(TryLockError::WouldBlock) => (),
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        if slots.is_empty() || !candidates.is_empty() {
            return Err(std::io::Error::other("no usable journal slot").into());
        }
        // Cleanup-only rows are not in the UI's job list. Reserve their IDs
        // from a fresh read after the slot lock excludes other writers.
        let slot = *slots.first_key_value().unwrap().0;
        let mut allocated_through = slot * SLOT_SIZE;
        for (id, finished) in repo.job_ids()? {
            let owner = id.0 / SLOT_SIZE;
            if owner == slot {
                allocated_through = allocated_through.max(id.0);
            }
            if finished && slots.contains_key(&owner) && repo.retire_finished(&id).is_err() {
                warn!(job_id = id.0, "retained finished transfer for cleanup");
            }
        }
        Ok(Self {
            locks: slots,
            allocated_through,
        })
    }

    fn owns(&self, id: &JobId) -> bool {
        self.locks.is_empty() || self.locks.contains_key(&(id.0 / SLOT_SIZE))
    }

    fn check(&self, id: &JobId) -> Result<(), JobStoreError> {
        if !self.owns(id) {
            return Err(std::io::Error::other("job owned by another window").into());
        }
        Ok(())
    }
}

pub struct JobStore {
    reader_db_path: Option<std::path::PathBuf>,
    writer: JobStoreWriterTask,
    // Field order: drain and join the writer before releasing ownership.
    slots: JobSlots,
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
            slots: JobSlots::claim(&repository)?,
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
            slots: JobSlots::default(),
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

    /// Allocate within the first owned slot. The caller supplies all restored
    /// and newly issued jobs, including those not yet committed by the writer.
    pub fn next_job_id<'a>(&self, jobs: impl Iterator<Item = &'a JobId>) -> Option<JobId> {
        let slot = self.slots.allocated_through / SLOT_SIZE;
        let last = jobs
            .map(|id| id.0)
            .filter(|id| id / SLOT_SIZE == slot)
            .fold(self.slots.allocated_through, u64::max);
        (last + 1 < (slot + 1) * SLOT_SIZE).then_some(JobId(last + 1))
    }

    pub fn save_job(&self, job: &PersistedJob) -> Result<(), JobStoreError> {
        self.slots.check(&job.id)?;
        self.writer.save_job(job.clone())
    }

    pub fn load_job(&self, job_id: &JobId) -> Result<Option<PersistedJob>, JobStoreError> {
        self.slots.check(job_id)?;
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_job(&job_id))
    }

    pub fn load_all_incomplete_jobs(&self) -> Result<Vec<PersistedJob>, JobStoreError> {
        match &self.reader_db_path {
            Some(path) => JobStoreRepository::open_reader(path)?
                .load_incomplete_jobs(|id| self.slots.owns(id)),
            None => self.with_reader(JobStoreRepository::load_all_incomplete_jobs),
        }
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

    /// Stop recovery immediately but keep the parent available to journal
    /// a multipart creation already accepted by the server.
    pub fn cancel_in_flight(&self, job: &JobId, updated_at: String) -> Result<(), JobStoreError> {
        self.slots.check(job)?;
        self.writer
            .send(WriteCommand::CancelInFlight(job.clone(), updated_at))
    }

    pub fn update_job_state(
        &self,
        job_id: &JobId,
        state: &JobState,
        updated_at: &str,
    ) -> Result<(), JobStoreError> {
        self.slots.check(job_id)?;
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

    /// Only the process that owns the job slot may retire remote parts.
    pub fn finished_uploads(
        &self,
        scope: UploadCleanup,
    ) -> Result<Vec<PersistedMultipartUpload>, JobStoreError> {
        // Order the query behind the terminal write without opening a new connection.
        let mut uploads = self.writer.send_with_ack(|ack| {
            WriteCommand::Read(Box::new(move |reader| {
                let _ = ack.send(reader.finished_uploads(scope));
            }))
        })?;
        uploads.retain(|upload| self.slots.owns(&upload.job_id));
        Ok(uploads)
    }

    pub fn save_multipart_upload(
        &self,
        upload: &PersistedMultipartUpload,
    ) -> Result<(), JobStoreError> {
        self.slots.check(&upload.job_id)?;
        self.writer.save_multipart_upload(upload.clone())
    }

    pub fn load_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
    ) -> Result<Option<PersistedMultipartUpload>, JobStoreError> {
        self.slots.check(job_id)?;
        let job_id = job_id.clone();
        self.with_reader(move |reader| reader.load_multipart_upload(&job_id, entry_index))
    }

    pub fn remove_multipart_upload(
        &self,
        job_id: &JobId,
        entry_index: u64,
        expected: &str,
    ) -> Result<(), JobStoreError> {
        self.slots.check(job_id)?;
        self.writer
            .remove_multipart_upload(job_id.clone(), entry_index, expected.to_owned())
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
    join_handle: Option<JoinHandle<()>>,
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
            join_handle: Some(join_handle),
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
        expected: String,
    ) -> Result<(), JobStoreError> {
        self.send_with_ack(|ack| WriteCommand::RemoveMultipartUpload {
            expected,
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
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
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
        WriteCommand::CancelInFlight(job, time) => {
            repository.record_job_state(&job, &JobState::Canceled, &time)
        }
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
            expected,
            job_id,
            entry_index,
            ack,
        } => send_repository_result(
            ack,
            repository.remove_multipart_upload(&job_id, entry_index, &expected),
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
mod tests;
