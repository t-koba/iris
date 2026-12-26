use super::*;
use iris_jobstore::repository::{JobSummary, PersistedMultipartUpload};
use std::collections::BTreeSet;

pub(super) enum ItemProgress {
    Transferring(ProgressInfo),
    Finished { committed: u64 },
}

pub(super) async fn abort_upload(
    store: &JobStore,
    adapter: &dyn BackendAdapter,
    upload: &PersistedMultipartUpload,
) {
    if iris_transfer::abort_finished_upload(store, adapter, upload)
        .await
        .is_err()
    {
        tracing::warn!("multipart cleanup deferred until reconnect");
    }
}

pub type RestoredPendingOperation = (Vec<PendingFileItem>, usize, bool, BTreeSet<usize>, bool);

use crate::state::MoveRecord;

// One record fits the sidebar; look ahead once without counting the journal.
fn move_record_after(
    store: &JobStore,
    after: Option<&str>,
    drain: bool,
) -> Result<Option<Arc<MoveRecord>>, ()> {
    if drain {
        store.flush().map_err(|_| ())?;
    }
    let mut rows = store.move_recoveries(after, 2).map_err(|_| ())?.into_iter();
    let Some(row) = rows.next() else {
        return Ok(None);
    };
    let (original, recovery) = row.paths().map_err(|_| ())?;
    // Quoted native paths escape controls, bidi directives, literal escapes and
    // invalid Unicode without replacing distinct names with the same U+FFFD.
    Ok(Some(Arc::new(MoveRecord {
        original: format!("{original:?}"),
        recovery: format!("{recovery:?}"),
        has_next: rows.next().is_some(),
        selected: row,
    })))
}

impl AppRuntime {
    pub(crate) fn move_record_after(
        &self,
        after: Option<&str>,
        drain: bool,
    ) -> Result<Option<Arc<MoveRecord>>, ()> {
        move_record_after(&self.job_store, after, drain)
    }

    pub(crate) fn check_move(
        &self,
        selected: &iris_jobstore::repository::MoveRecovery,
    ) -> Option<iris_transfer::move_recovery::VerifiedLocation> {
        iris_transfer::move_recovery::check_selected(&self.job_store, selected)
    }

    pub(crate) fn execute_move_recovery(
        &self,
        op: crate::messages::MoveOperation,
        selected: &iris_jobstore::repository::MoveRecovery,
    ) -> bool {
        #[cfg(windows)]
        {
            use crate::messages::MoveOperation::*;
            use iris_transfer::move_recovery::{
                clear_selected, discard_selected, restore_selected,
            };
            match op {
                Restore => restore_selected(&self.job_store, selected),
                ClearRecord => clear_selected(&self.job_store, selected),
                DiscardRetained => discard_selected(&self.job_store, selected),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (op, selected);
            false
        }
    }

    fn job_store_error(&self) -> Option<String> {
        self.job_store_failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn note_job_store_error(&self, error: String) {
        let mut failure = self
            .job_store_failure
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if failure.is_none() {
            *failure = Some(error);
        }
    }

    pub(crate) async fn restore_jobs(self: &Arc<Self>) -> Result<Vec<JobSummary>, String> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || runtime.load_paused_jobs())
            .await
            .map_err(|error| {
                let message = error.to_string();
                self.note_job_store_error(message.clone());
                message
            })?
    }

    fn load_paused_jobs(&self) -> Result<Vec<JobSummary>, String> {
        if let Some(error) = self.job_store_error() {
            return Err(error);
        }
        let jobs = self.job_store.incomplete_jobs().map_err(|error| {
            let message = error.to_string();
            self.note_job_store_error(message.clone());
            message
        })?;
        for job in &jobs {
            self.job_manager.track_job(
                job.id.clone(),
                JobState::Paused,
                job.files_total,
                None,
                vec![],
            );
        }
        Ok(jobs)
    }

    pub(crate) fn next_job_id<'a>(&self, jobs: impl Iterator<Item = &'a JobId>) -> Option<JobId> {
        if self.job_store_error().is_some() {
            return None;
        }
        self.job_store.next_job_id(jobs)
    }

    pub fn persist_pending_job(
        &self,
        job_id: &JobId,
        description: &str,
        items: &[PendingFileItem],
        is_move: bool,
        retained_move: bool,
    ) -> Result<(), String> {
        if let Some(error) = self.job_store_error() {
            return Err(error);
        }
        if items.len() as u64 > iris_jobstore::writer_task::TASKS_PER_JOB {
            return Err("transfer exceeds the journal task id range".into());
        }
        // Do not persist a lossy source and restore it later as an unmarked Unicode alias.
        for item in items {
            item.source
                .ensure_operable()
                .map_err(|error| error.to_string())?;
        }
        let created_at = chrono::Utc::now().to_rfc3339();
        let tasks = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let destination_backend =
                    self.backend_id_for_path(Path::new(&item.destination_path));
                Ok(PersistedTask {
                    replay_source: item
                        .replay_source
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|e| e.to_string())?,
                    id: persisted_task_id(job_id, index),
                    job_id: job_id.clone(),
                    kind: if is_move {
                        TaskKind::Move
                    } else {
                        TaskKind::Copy
                    },
                    state: TaskState::Pending,
                    src_backend: Some(item.source.key.backend_id.0.clone()),
                    src_stable_id: Some(item.source.key.stable_id.0.clone()),
                    src_display_path: Some(item.source.display_path.clone()),
                    dst_backend: Some(destination_backend.0),
                    dst_display_path: Some(item.destination_path.clone()),
                    installed_path: None,
                    error_message: None,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;

        let persisted_job = PersistedJob {
            id: job_id.clone(),
            state: JobState::Queued,
            created_at: created_at.clone(),
            updated_at: created_at,
            description: description.to_string(),
            retained_move,
            tasks,
        };

        if let Err(error) = self.job_store.save_job(&persisted_job) {
            let error = error.to_string();
            self.note_job_store_error(error.clone());
            return Err(error);
        }
        self.job_manager.track_job(
            job_id.clone(),
            JobState::Queued,
            items.len() as u64,
            None,
            self.backend_types_for_items(items),
        );
        self.job_manager.update_state(job_id, JobState::Queued);
        Ok(())
    }

    /// Restores the requested items, the next index and the indices the user skipped.
    pub fn restore_pending_operation(
        &self,
        job_id: &JobId,
    ) -> Result<Option<RestoredPendingOperation>, String> {
        let job = self
            .job_store
            .load_job(job_id)
            .map_err(|error| error.to_string())?;
        let Some(job) = job else {
            return Ok(None);
        };

        if matches!(job.state, JobState::Completed | JobState::Canceled) || job.tasks.is_empty() {
            return Ok(None);
        }
        let mut items = Vec::with_capacity(job.tasks.len());
        let mut current_index = job.tasks.len();
        let mut is_move = false;
        let mut skipped = BTreeSet::new();

        for (index, task) in job.tasks.iter().enumerate() {
            if index == 0 {
                is_move = task.kind == TaskKind::Move;
            }

            let source_path = task.src_display_path.clone().unwrap_or_default();
            let destination_path = task.dst_display_path.clone().unwrap_or_default();
            // Only a recorded path proves which sibling was installed. A legacy
            // completed task has no such proof; skip it so Undo cannot target the
            // requested path and trash a pre-existing conflict file.
            if task.state == TaskState::Completed && task.installed_path.is_none() {
                skipped.insert(index);
            }
            let source_backend = BackendId(
                task.src_backend
                    .clone()
                    .unwrap_or_else(|| "local".to_string()),
            );

            items.push(PendingFileItem {
                replay_source: task
                    .replay_source
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                source: ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: source_backend,
                        stable_id: StableId(
                            task.src_stable_id
                                .clone()
                                .unwrap_or_else(|| source_path.clone()),
                        ),
                    },
                    parent_stable_id: None,
                    display_path: source_path,
                },
                destination_path,
                installed_path: if task.state == TaskState::Completed {
                    task.installed_path.clone()
                } else {
                    None
                },
                // The recorded path prevents a second dispatch, but it cannot
                // establish that the current destination is still our install.
                undoable: task.state != TaskState::Completed,
            });

            if task.state == TaskState::Skipped {
                skipped.insert(index);
            }
            if !matches!(task.state, TaskState::Completed | TaskState::Skipped) {
                if !self.persisted_task_is_reachable(task) {
                    return Ok(None);
                }
                current_index = current_index.min(index);
            }
        }

        self.job_manager
            .set_backend_types(job_id, self.backend_types_for_items(&items));
        Ok(Some((
            items,
            current_index,
            is_move,
            skipped,
            job.retained_move,
        )))
    }

    /// Transfer callbacks cannot overwrite cancellation, even if they passed an earlier
    /// token check. Only an explicit resume starts a fresh lifecycle after Cancel.
    pub(super) fn set_transfer_job_state(
        &self,
        job_id: &JobId,
        control: &TransferControl,
        state: JobState,
    ) -> Result<(), String> {
        let _active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if control.cancel_token().is_cancelled()
            || self.job_manager.get_state(job_id) == Some(JobState::Canceled)
        {
            return Err("transfer canceled".into());
        }
        self.persist_job_state(job_id, state.clone());
        self.job_manager.update_state(job_id, state);
        Ok(())
    }

    /// Durable ordering for a retained replacement: persist the replacement
    /// first, and only then cancel the superseded retained job. Canceling
    /// first would lose both jobs on a crash or persist failure in between. A
    /// crash between persist-success and cancel is safe by design: both jobs
    /// remain in the store, both retained-flagged fail closed in the driver,
    /// and fresh consent's destination-absent gate prevents double moves.
    /// Returns whether the replacement was stored; a failed persist leaves the
    /// superseded job untouched so it stays retryable.
    pub fn persist_retained_replacement(
        &self,
        new_job_id: &JobId,
        description: &str,
        items: &[PendingFileItem],
        supersedes: &Option<JobId>,
    ) -> bool {
        if let Err(error) = self.persist_pending_job(new_job_id, description, items, true, true) {
            tracing::warn!(
                "failed to persist transfer job; it cannot resume after restart: {error}"
            );
            return false;
        }
        if let Some(old) = supersedes.as_ref() {
            if *old != *new_job_id {
                self.cancel_job(old);
            }
        }
        true
    }

    pub fn pause_job(&self, job_id: &JobId) {
        let active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.job_manager.get_state(job_id) == Some(JobState::Canceled) {
            return;
        }
        if let Some(control) = active.get(&job_id.0) {
            control.pause();
        }
        self.persist_job_state(job_id, JobState::Paused);
        self.job_manager.pause_job(job_id);
    }

    pub fn resume_job(&self, job_id: &JobId) {
        let mut active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(control) = active.get(&job_id.0) {
            if control.cancel_token().is_cancelled() {
                active.remove(&job_id.0);
            } else {
                control.resume();
            }
        }
        self.persist_job_state(job_id, JobState::Running);
        self.job_manager.resume_job(job_id);
    }

    pub fn cancel_job(&self, job_id: &JobId) {
        let active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(control) = active.get(&job_id.0) {
            control.cancel();
        }
        // Serialize the authoritative lifecycle signal with admission, not just control removal.
        // In-flight items retain their canceled control; later admissions see Canceled.
        self.job_manager.cancel_job(job_id);
        self.drive_overwrites.discard_unchanged(job_id, None);
        self.clear_transfer_job(job_id);
        if active.contains_key(&job_id.0) {
            let _ = self
                .job_store
                .cancel_in_flight(job_id, chrono::Utc::now().to_rfc3339());
        } else {
            self.persist_job_state(job_id, JobState::Canceled);
        }
    }

    pub(crate) async fn retire_job_uploads(&self, job: JobId) {
        // The last admission drops the control, closing its pause channel.
        // Don't abort while parts or the creation response are still in flight.
        let pending = self
            .active_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job.0)
            .map(|control| control.pause_receiver());
        if let Some(mut rx) = pending {
            while rx.changed().await.is_ok() {}
        }
        let Ok(uploads) = self.job_store.finished_uploads(UploadCleanup::Job(job)) else {
            return;
        };
        for upload in uploads {
            let adapter = self
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&BackendId(upload.destination_backend.clone()));
            if let Some(adapter) = adapter {
                abort_upload(&self.job_store, adapter.as_ref(), &upload).await;
            }
        }
    }

    pub fn complete_job(&self, job_id: &JobId) {
        let mut active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.job_manager.get_state(job_id) == Some(JobState::Canceled) {
            return;
        }
        active.remove(&job_id.0);
        self.clear_transfer_job(job_id);
        self.persist_job_state(job_id, JobState::Completed);
        self.job_manager.update_state(job_id, JobState::Completed);
    }

    pub fn fail_job(&self, job_id: &JobId) {
        let _active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.job_manager.get_state(job_id) == Some(JobState::Canceled) {
            return;
        }
        self.clear_transfer_job(job_id);
        self.persist_job_state(job_id, JobState::Failed);
        self.job_manager.update_state(job_id, JobState::Failed);
    }

    pub fn skip_task(&self, job_id: &JobId, task_index: usize) {
        self.drive_overwrites
            .discard_unchanged(job_id, Some(task_index));
        self.update_task_state(job_id, task_index, TaskState::Skipped, None);
    }

    #[cfg(test)]
    pub(crate) fn persisted_task_state(
        &self,
        job_id: &JobId,
        task_index: usize,
    ) -> Option<TaskState> {
        self.persisted_task(job_id, task_index)
            .map(|task| task.state)
    }

    #[cfg(test)]
    pub(crate) fn persisted_task_installed_path(
        &self,
        job_id: &JobId,
        task_index: usize,
    ) -> Option<String> {
        self.persisted_task(job_id, task_index)
            .and_then(|task| task.installed_path)
    }

    #[cfg(test)]
    fn persisted_task(&self, job_id: &JobId, task_index: usize) -> Option<PersistedTask> {
        // Task state updates go through the batching writer; flush before reading them back.
        let _ = self.job_store.flush();
        let job = self.job_store.load_job(job_id).ok().flatten()?;
        job.tasks.into_iter().nth(task_index)
    }

    pub(super) fn update_active_job_progress(
        &self,
        job_id: &JobId,
        task_id: &TaskId,
        cancel: &CancellationToken,
        base_bytes_completed: u64,
        progress: ItemProgress,
    ) {
        let mut guard = self
            .transfer_jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Cancel signals the old control before clearing this map. A buffered
        // update or finalizer must not recreate the tracker or touch a retry.
        if cancel.is_cancelled() {
            return;
        }
        let tracker = guard.entry(job_id.0).or_default();
        tracker.committed_bytes = tracker.committed_bytes.max(base_bytes_completed);
        let item_total = match progress {
            ItemProgress::Transferring(sample) => {
                tracker
                    .task_bytes
                    .insert(task_id.clone(), sample.bytes_completed);
                sample.bytes_total
            }
            ItemProgress::Finished { committed } => {
                tracker.task_bytes.remove(task_id);
                tracker.committed_bytes = tracker.committed_bytes.saturating_add(committed);
                None
            }
        };
        self.job_manager.update_progress(
            job_id,
            tracker
                .task_bytes
                .values()
                .copied()
                .fold(tracker.committed_bytes, u64::saturating_add),
            item_total,
        );
    }

    pub(super) fn clear_transfer_job(&self, job_id: &JobId) {
        self.transfer_jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&job_id.0);
    }

    pub(super) fn persist_job_state(&self, job_id: &JobId, state: JobState) {
        let updated_at = chrono::Utc::now().to_rfc3339();
        let _ = self.job_store.update_job_state(job_id, &state, &updated_at);
    }

    pub(super) fn update_task_state(
        &self,
        job_id: &JobId,
        task_index: usize,
        state: TaskState,
        error_message: Option<&str>,
    ) {
        self.update_task_state_with_installed_path(job_id, task_index, state, error_message, None);
    }

    pub(super) fn update_task_state_with_installed_path(
        &self,
        job_id: &JobId,
        task_index: usize,
        state: TaskState,
        error_message: Option<&str>,
        installed_path: Option<&str>,
    ) {
        let task_id = persisted_task_id(job_id, task_index);
        let _ = self.job_store.update_task_state_with_installed_path(
            &task_id,
            &state,
            error_message,
            installed_path,
        );
    }

    pub(super) fn backend_types_for_items(&self, items: &[PendingFileItem]) -> Vec<String> {
        let mut backend_types = Vec::new();
        for item in items {
            for backend_id in [
                item.source.key.backend_id.clone(),
                self.backend_id_for_path(Path::new(&item.destination_path)),
            ] {
                let backend_type = backend_type_from_id(&backend_id);
                if !backend_types.contains(&backend_type) {
                    backend_types.push(backend_type);
                }
            }
        }
        backend_types
    }

    fn endpoint_matches(&self, path: &str, expected: &str) -> bool {
        let resolved = self.resolve_backend(Path::new(path));
        if let Some((id, _)) = self.parse_virtual_display_path(path) {
            // A disconnected virtual root otherwise falls back to local storage.
            return id.0 == expected && resolved.backend_id == id;
        }
        resolved.backend_id.0 == expected
    }

    fn persisted_task_is_reachable(&self, task: &PersistedTask) -> bool {
        let (Some(src), Some(dst), Some(from), Some(to)) = (
            task.src_display_path.as_deref(),
            task.dst_display_path.as_deref(),
            task.src_backend.as_deref(),
            task.dst_backend.as_deref(),
        ) else {
            return false;
        };
        self.endpoint_matches(src, from)
            && self.endpoint_matches(dst, to)
            && (self.is_virtual_display_path(src) || std::fs::symlink_metadata(src).is_ok())
            && (self.is_virtual_display_path(dst)
                || Path::new(dst).parent().is_some_and(Path::is_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_job_journal_is_reported_without_replacing_existing_data() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("jobs.sqlite3");
        let original = b"existing journal bytes that SQLite cannot read";
        std::fs::write(&database, original).unwrap();

        let runtime = AppRuntime::initialize_in(temp.path());
        assert!(runtime.load_paused_jobs().is_err());
        assert!(runtime
            .persist_pending_job(&JobId(7), "Copy files", &[], false, false)
            .is_err());
        assert_eq!(std::fs::read(database).unwrap(), original);

        let healthy_dir = tempfile::tempdir().unwrap();
        let healthy = AppRuntime::initialize_in(healthy_dir.path());
        assert!(healthy.load_paused_jobs().unwrap().is_empty());
    }

    #[test]
    fn move_inspection_pages_recorded_names_without_files() {
        use iris_jobstore::repository::MoveRecovery;
        let temp = tempfile::tempdir().unwrap();
        let store = JobStore::open(&temp.path().join("jobs.db")).unwrap();
        assert!(move_record_after(&store, None, false).unwrap().is_none());
        for id in ["second", "first"] {
            store
                .insert_move_recovery(&MoveRecovery {
                    recovery_id: id.into(),
                    original_path: MoveRecovery::locator(
                        &temp.path().join("private\n\u{202e}\u{2066}\u{2028}"),
                    ),
                    retained_path: MoveRecovery::locator(&temp.path().join("held").join(id)),
                    volume: 1,
                    original_parent: 2,
                    recovery_parent: 3,
                    source: 4,
                })
                .unwrap();
        }
        let first = move_record_after(&store, None, false).unwrap().unwrap();
        assert!(first
            .original
            .contains(r"private\n\u{202e}\u{2066}\u{2028}"));
        assert!(first.recovery.contains("first"));
        assert!(store.move_recovery("first").unwrap().as_ref() == Some(&first.selected));
        assert_eq!(
            iris_transfer::move_recovery::check_selected(&store, &first.selected),
            None
        );
        #[cfg(windows)]
        assert!(!iris_transfer::move_recovery::clear_selected(
            &store,
            &first.selected
        ));
        let refreshed = move_record_after(&store, None, true).unwrap().unwrap();
        assert!(refreshed.selected == first.selected);
        assert_eq!(format!("{first:?}"), "MoveRecord(<private>)");
        assert!(first.has_next);
        let last = move_record_after(&store, Some(&first.selected.recovery_id), false)
            .unwrap()
            .unwrap();
        assert!(last.recovery.contains("second"));
        assert!(!last.has_next);
        assert!(move_record_after(&JobStore::open_in_memory().unwrap(), None, true).is_err());
    }

    #[test]
    fn windows_recover_only_abandoned_jobs_and_allocate_disjoint_transfers() {
        let temp = tempfile::tempdir().unwrap();
        let first = AppRuntime::initialize_in(temp.path());
        let second = AppRuntime::initialize_in(temp.path());
        let a = first.next_job_id(std::iter::empty()).unwrap();
        let b = second.next_job_id(std::iter::empty()).unwrap();
        assert_ne!(a, b);
        first
            .persist_pending_job(
                &a,
                "first",
                &[transfer_item(&temp, "first", false)],
                false,
                false,
            )
            .unwrap();
        assert!(second.load_paused_jobs().unwrap().is_empty());
        second
            .persist_pending_job(
                &b,
                "second",
                &[transfer_item(&temp, "second", false)],
                false,
                false,
            )
            .unwrap();
        drop(second);
        let third = AppRuntime::initialize_in(temp.path());
        let recovered = third.load_paused_jobs().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, b);
        assert_ne!(
            third
                .next_job_id(recovered.iter().map(|job| &job.id))
                .unwrap(),
            b
        );
        drop(first);
        drop(third);
        let restarted = AppRuntime::initialize_in(temp.path());
        let mut jobs = restarted.load_paused_jobs().unwrap();
        jobs.sort_by_key(|job| job.id.0);
        assert_eq!(jobs.len(), 2);
        assert_eq!((&jobs[0].id, jobs[0].description.as_str()), (&a, "first"));
        assert_eq!((&jobs[1].id, jobs[1].description.as_str()), (&b, "second"));
    }

    #[test]
    fn resume_rechecks_a_cloud_destination_after_startup() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let job = JobId(1);
        let id = BackendId("s3:archive".into());
        let register = || {
            runtime.register_remote_backend(
                id.clone(),
                "archive".into(),
                StableId(String::new()),
                VolumeKind::OtherNetwork,
                Arc::new(LocalFsAdapter::new(temp.path().to_owned(), id.clone())),
            )
        };
        register();
        let mut item = transfer_item(&temp, "cloud", false);
        let item_path = runtime.absolute_display_path(&id, "copy.txt");
        item.destination_path = item_path.clone();
        runtime
            .persist_pending_job(&job, "cloud copy", &[item], false, false)
            .unwrap();
        let path = Path::new(&item_path);
        runtime.unregister_mount(&virtual_root_path(&id));
        assert!(runtime.object_ref_for_drop_path(path).is_err());
        assert_eq!(runtime.load_paused_jobs().unwrap()[0].id, job);
        assert_eq!(runtime.job_manager.get_state(&job), Some(JobState::Paused));
        assert!(runtime.restore_pending_operation(&job).unwrap().is_none());
        register();
        assert!(runtime.restore_pending_operation(&job).unwrap().is_some());
    }

    #[test]
    fn interrupted_copy_resumes_without_requiring_or_undoing_an_unproven_completion() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let job_id = JobId(1);
        let items = [
            transfer_item(&temp, "first", false),
            transfer_item(&temp, "remaining", false),
        ];
        runtime
            .persist_pending_job(&job_id, "interrupted copy", &items, false, false)
            .unwrap();
        std::fs::remove_file(&items[0].source.display_path).unwrap();
        assert_eq!(runtime.load_paused_jobs().unwrap()[0].files_total, 2);
        assert!(runtime
            .restore_pending_operation(&job_id)
            .unwrap()
            .is_none());
        // After completion the missing source is no longer needed for Resume.
        runtime
            .job_store
            .update_task_state(&persisted_task_id(&job_id, 0), &TaskState::Completed, None)
            .unwrap();
        assert_eq!(
            runtime.persisted_task_state(&job_id, 0),
            Some(TaskState::Completed)
        );

        assert_eq!(runtime.load_paused_jobs().unwrap()[0].id, job_id);
        let (items, current_index, is_move, skipped, retained_move) = runtime
            .restore_pending_operation(&job_id)
            .unwrap()
            .expect("restored job");
        assert_eq!(current_index, 1);
        assert!(!is_move);
        assert!(!retained_move);
        assert_eq!(items[0].installed_path, None);
        assert!(
            skipped.contains(&0),
            "unknown completion must not be undone"
        );
    }

    fn transfer_item(temp: &tempfile::TempDir, name: &str, lossy: bool) -> PendingFileItem {
        let source = temp.path().join(format!("{name}-source.txt"));
        let destination = temp.path().join(format!("{name}-destination.txt"));
        std::fs::write(&source, b"retained payload").unwrap();
        let mut object =
            crate::test_support::local_entry(source.to_str().unwrap(), false).object_ref;
        object.local_path_is_lossy = lossy;
        PendingFileItem::new(object, destination.to_str().unwrap().to_owned())
    }

    #[test]
    fn persist_retained_replacement_stores_before_canceling_superseded() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let old_id = JobId(9_801_100);
        let new_id = JobId(9_801_101);
        let item = transfer_item(&temp, "ok", false);
        runtime
            .persist_pending_job(
                &old_id,
                "retained move",
                std::slice::from_ref(&item),
                true,
                true,
            )
            .unwrap();
        assert!(runtime
            .restore_pending_operation(&old_id)
            .unwrap()
            .is_some());

        assert!(runtime.persist_retained_replacement(
            &new_id,
            "retained move",
            std::slice::from_ref(&item),
            &Some(old_id.clone()),
        ));

        let (_, _, _, _, retained) = runtime
            .restore_pending_operation(&new_id)
            .unwrap()
            .expect("replacement is stored");
        assert!(retained, "the replacement keeps the retained flag");
        runtime.job_store.flush().unwrap();
        assert!(runtime
            .restore_pending_operation(&old_id)
            .unwrap()
            .is_none());
        let restored = runtime.load_paused_jobs().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, new_id);
    }

    #[test]
    fn persist_retained_replacement_failure_keeps_superseded_job() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let old_id = JobId(9_801_200);
        let new_id = JobId(9_801_201);
        let item = transfer_item(&temp, "ok", false);
        runtime
            .persist_pending_job(
                &old_id,
                "retained move",
                std::slice::from_ref(&item),
                true,
                true,
            )
            .unwrap();

        // A lossy source cannot be persisted and restored losslessly, so the
        // real persist path fails deterministically without touching the store.
        let unpersistable = transfer_item(&temp, "lossy", true);
        assert!(!runtime.persist_retained_replacement(
            &new_id,
            "retained move",
            std::slice::from_ref(&unpersistable),
            &Some(old_id.clone()),
        ));

        assert!(
            runtime
                .restore_pending_operation(&new_id)
                .unwrap()
                .is_none(),
            "a failed persist stores nothing"
        );
        runtime.job_store.flush().unwrap();
        let untouched = runtime
            .job_store
            .load_job(&old_id)
            .unwrap()
            .expect("superseded job");
        assert_eq!(untouched.state, JobState::Queued);
        assert!(
            runtime
                .restore_pending_operation(&old_id)
                .unwrap()
                .is_some(),
            "the superseded job stays retryable after a failed persist"
        );
    }
}
