use super::drive_transfer_move::{drive_adapter, DriveTransferMove};
use super::fileops_dispatch::drive_directory_transfer_error;
use super::transfer_verify::{require_exact_drive_creation, verify_object_copy};
use super::*;
use iris_backends::google_drive::GoogleDriveAdapter;
use iris_backends::localfs::stable_id::get_stable_id_from_metadata;
use iris_backends::webdav::WebDavAdapter;
use iris_core_domain::types::metadata::is_strong_http_etag;

/// Keeps a job's control reachable by Cancel for the entire admission and transfer.
/// The last item releases the registration, including on preflight failure or task abort.
pub(crate) struct TransferAdmission<'a> {
    runtime: &'a AppRuntime,
    job_id: u64,
    control: Option<Arc<TransferControl>>,
}

impl TransferAdmission<'_> {
    pub(crate) fn control(&self) -> &TransferControl {
        self.control.as_deref().expect("admission owns a control")
    }
}

impl Drop for TransferAdmission<'_> {
    fn drop(&mut self) {
        let mut active = self
            .runtime
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let control = self.control.take().expect("admission owns a control");
        // Two references means only the map and this item remain; clones use this lock.
        // An explicit resume may have replaced a canceled lifecycle; an old item must
        // not remove the new control.
        if active.get(&self.job_id).is_some_and(|registered| {
            Arc::ptr_eq(registered, &control) && Arc::strong_count(registered) == 2
        }) {
            active.remove(&self.job_id);
        }
        // Release our reference before unlocking, so concurrent rejections cannot both
        // leave the registration thinking another item still owns it.
        drop(control);
    }
}

pub(super) struct TransferExecutionContext<'a> {
    job_id: &'a JobId,
    task_index: usize,
    record_chunk_state: bool,
    is_move: bool,
    /// Whether the move keeps a retained source (Windows retained Move).
    /// Plumbed only in step 1; the driver guard and Retry routing read it in
    /// step 2.
    pub(super) retained_move: bool,
    drive_target: Option<&'a ObjectRef>,
    drive_move_retry: Option<&'a DriveTransferMove>,
    pub(super) overwrites: &'a Mutex<Vec<crate::undo::UndoItem>>,
    created_drive_objects: Option<&'a Mutex<Vec<CreatedDriveObject>>>,
    drive_move_sources: Option<&'a Mutex<DriveMoveSources>>,
    drive_copy_source: Option<&'a ObjectRef>,
    pub(super) progress_tx: &'a watch::Sender<ProgressInfo>,
    pub(super) control: &'a TransferControl,
    pub(super) evidence: &'a DestinationWriteEvidence,
    pub(super) guidance: &'a BackendErrorGuidance,
}

impl TransferExecutionContext<'_> {
    fn record_drive_move_file(
        &self,
        source: &ObjectRef,
        destination: Option<&ObjectRef>,
        overwrite_receipt: Option<usize>,
        source_etag: Option<String>,
    ) {
        if let Some(journal) = self.drive_move_sources {
            journal
                .lock()
                .expect("Drive Move sources")
                .files
                .push(DriveMoveFile {
                    source: source.clone(),
                    destination: destination.cloned(),
                    overwrite: overwrite_receipt,
                    source_etag,
                });
        }
    }

    fn require_move_method(
        &self,
        source: &ResolvedBackend,
        destination: &ResolvedBackend,
        same_backend: bool,
    ) -> Result<MoveMethod, String> {
        select_move_method(
            &source.adapter.capabilities(),
            &destination.adapter.capabilities(),
            same_backend,
        )
        .ok_or_else(|| {
            if same_backend {
                self.guidance
                    .format_backend(BackendError::Unsupported { operation: "move" })
            } else {
                self.guidance.cross_backend_move_unsupported.clone()
            }
        })
    }
}

/// Tracks the strongest destination-write knowledge reached by one item. The state only
/// advances, so a cancellation can never downgrade a write that may already have happened.
#[derive(Clone, Default)]
pub(super) struct DestinationWriteEvidence(Arc<Mutex<TransferWriteOutcome>>);

impl DestinationWriteEvidence {
    pub(super) fn may_have_written(&self) {
        let mut evidence = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if *evidence == TransferWriteOutcome::NoWrite {
            *evidence = TransferWriteOutcome::MayHaveWritten;
        }
    }

    pub(super) fn applied(&self, installed_path: Option<String>) {
        let mut evidence = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(
            &*evidence,
            TransferWriteOutcome::Applied {
                installed_path: Some(_)
            }
        ) {
            *evidence = TransferWriteOutcome::Applied { installed_path };
        }
    }

    pub(super) fn failure(&self, error: String) -> TransferFailure {
        if error == "transfer canceled" {
            TransferFailure::Canceled(
                self.0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
            )
        } else {
            TransferFailure::Error(error)
        }
    }

    #[cfg(test)]
    pub(super) fn current(&self) -> TransferWriteOutcome {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

struct CreatedDriveObject {
    object: ObjectRef,
    etag: Option<String>,
    is_directory: bool,
}

#[derive(Clone)]
struct DriveMoveFile {
    source: ObjectRef,
    /// Exact destination returned by the successful copy, without path lookup.
    destination: Option<ObjectRef>,
    overwrite: Option<usize>,
    source_etag: Option<String>,
}

#[derive(Default)]
struct DriveMoveSources {
    files: Vec<DriveMoveFile>,
    // Recorded after their descendants, so cleanup can remove them bottom-up.
    directories: Vec<ObjectRef>,
}

/// Verify emptiness freshly by exact ref. Cached listings cannot authorize folder deletion.
async fn directory_is_empty(
    adapter: &dyn BackendAdapter,
    directory: &ObjectRef,
) -> Result<bool, BackendError> {
    let mut cursor = None;
    loop {
        let page = adapter.list_names(directory, cursor).await?;
        if !page.entries.is_empty() {
            return Ok(false);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(true);
        }
    }
}

fn with_rollback_error(error: String, failures: Vec<String>) -> String {
    if failures.is_empty() {
        error
    } else {
        format!(
            "{error}; Drive rollback incomplete: {}",
            failures.join("; ")
        )
    }
}

struct TransferPathRequest<'a> {
    source: &'a ObjectRef,
    remote_is_directory: Option<bool>,
    destination: &'a str,
    is_move: bool,
    resolution: ConflictResolution,
}

struct TransferDirectoryRequest<'a> {
    source: &'a ObjectRef,
    destination: &'a Path,
    is_move: bool,
    resolution: ConflictResolution,
}

/// Resolve aliases without requiring the destination to exist. Only append normal missing
/// components; dangling links, inaccessible ancestors and ambiguous `..` paths fail closed.
async fn canonicalize_destination(path: &Path) -> Result<PathBuf, String> {
    let mut ancestor = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match tokio::fs::canonicalize(&ancestor).await {
            Ok(mut resolved) => {
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound
                    || !tokio::fs::symlink_metadata(&ancestor)
                        .await
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    return Err(format!("Cannot verify directory transfer safety: {error}"));
                }
                let Some(std::path::Component::Normal(name)) = ancestor.components().next_back()
                else {
                    return Err(format!(
                        "Cannot verify directory transfer safety: {}",
                        path.display()
                    ));
                };
                missing.push(name.to_os_string());
                ancestor.pop();
                if ancestor.as_os_str().is_empty() {
                    ancestor.push(".");
                }
            }
        }
    }
}

enum SymlinkTransfer {
    /// Not a local symlink, or the destination cannot hold one: copy what it points to.
    NotHandled,
    /// The link itself was recreated at the destination.
    Recreated,
    /// Following it would copy an ancestor of itself, recursing without end.
    LinksToAncestor,
}

impl ResolvedBackend {
    pub(super) fn is_webdav(&self) -> bool {
        (self.adapter.as_ref() as &dyn std::any::Any).is::<WebDavAdapter>()
    }
}

impl AppRuntime {
    /// Preflight real directories before starting a transfer (including external batch tools).
    /// Return the remote source kind for reuse; local symlinks are handled at execution.
    pub(super) async fn ensure_safe_transfer_destination(
        &self,
        source: &ObjectRef,
        destination: &Path,
    ) -> Result<Option<bool>, String> {
        source
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let remote = self.is_virtual_display_path(&source.display_path);
        let is_directory = if !remote {
            tokio::fs::symlink_metadata(&source.display_path)
                .await
                .map_err(|error| error.to_string())?
                .is_dir()
        } else {
            self.is_directory_object(source).await?
        };
        if is_directory {
            self.ensure_directory_destination_outside_source(source, destination)
                .await?;
        }
        Ok(remote.then_some(is_directory))
    }

    async fn ensure_directory_destination_outside_source(
        &self,
        source: &ObjectRef,
        destination: &Path,
    ) -> Result<(), String> {
        let src_path = Path::new(&source.display_path);
        let contained = if !self.is_virtual_display_path(&source.display_path)
            && !self.is_virtual_display_path(destination.to_string_lossy().as_ref())
        {
            let canonical_source = tokio::fs::canonicalize(src_path)
                .await
                .map_err(|error| format!("Cannot verify directory transfer safety: {error}"))?;
            let canonical_destination = canonicalize_destination(destination).await?;
            // Check the entry's parent as well: an existing symlink must not hide that the
            // entry to be replaced lives inside the source, even if its target is elsewhere.
            let parent_is_contained = if matches!(
                destination.components().next_back(),
                Some(std::path::Component::Normal(_))
            ) {
                let parent = destination
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                canonicalize_destination(parent)
                    .await?
                    .starts_with(&canonical_source)
            } else {
                false
            };
            canonical_destination.starts_with(&canonical_source) || parent_is_contained
        } else {
            let destination_backend = self.backend_id_for_path(destination);
            let same_backend = source.key.backend_id == destination_backend
                || self.backend_id_for_path(src_path) == destination_backend;
            same_backend
                && (destination.starts_with(src_path)
                    || destination
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)))
        };
        if contained {
            return Err(
                "Cannot copy or move a directory into itself or one of its descendants".into(),
            );
        }
        Ok(())
    }

    /// Copies keep symlinks as symlinks where the destination can hold them, as `cp -a` and
    /// Finder do. Following them would duplicate the target, and a link to an ancestor (Wine's
    /// `dosdevices/z: -> /`) would copy the whole disk. Renames are left to the move path, which
    /// moves the link itself.
    async fn transfer_local_symlink(
        &self,
        source: &ObjectRef,
        destination: &Path,
        is_move: bool,
        resolution: &ConflictResolution,
    ) -> Result<SymlinkTransfer, String> {
        if self.is_virtual_display_path(&source.display_path) {
            return Ok(SymlinkTransfer::NotHandled);
        }
        let src_path = PathBuf::from(&source.display_path);
        let is_symlink = tokio::fs::symlink_metadata(&src_path)
            .await
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if !is_symlink {
            return Ok(SymlinkTransfer::NotHandled);
        }
        let src_resolved = self.resolve_backend(&src_path);
        let dst_resolved = self.resolve_backend(destination);
        if is_move && self.same_backend(&src_path, &src_resolved, destination, &dst_resolved) {
            return Ok(SymlinkTransfer::NotHandled);
        }

        if !self.is_virtual_display_path(destination.to_string_lossy().as_ref()) {
            let (link, dst) = (src_path.clone(), destination.to_path_buf());
            let overwrite = matches!(resolution, ConflictResolution::Overwrite);
            let recreated =
                tokio::task::spawn_blocking(move || recreate_symlink(&link, &dst, overwrite))
                    .await
                    .map_err(|error| error.to_string())?;
            match recreated {
                Ok(()) => {
                    if is_move {
                        remove_symlink(&src_path)
                            .await
                            .map_err(|error| error.to_string())?;
                    }
                    return Ok(SymlinkTransfer::Recreated);
                }
                // A conflict (including an entry appearing after preflight) is not a
                // lack of symlink support: never fall back to copying through that entry.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(error.to_string());
                }
                Err(error) => tracing::debug!(
                    "destination cannot hold a symlink ({error}); copying its target instead"
                ),
            }
        }

        let target = tokio::fs::canonicalize(&src_path).await;
        let parent = match src_path.parent() {
            Some(parent) => tokio::fs::canonicalize(parent).await,
            None => return Ok(SymlinkTransfer::NotHandled),
        };
        if let (Ok(target), Ok(parent)) = (target, parent) {
            if parent.starts_with(&target) {
                return Ok(SymlinkTransfer::LinksToAncestor);
            }
        }
        Ok(SymlinkTransfer::NotHandled)
    }

    #[cfg(test)]
    fn admit_transfer(&self, job_id: &JobId) -> Result<TransferAdmission<'_>, String> {
        self.admit_transfer_for(job_id, self.job_manager.cancel_generation(job_id))
    }

    #[cfg(test)]
    pub(crate) fn has_active_transfer(&self, job_id: &JobId) -> bool {
        self.active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(&job_id.0)
    }

    pub(crate) fn admit_transfer_for(
        &self,
        job_id: &JobId,
        dispatch_generation: u64,
    ) -> Result<TransferAdmission<'_>, String> {
        let mut active = self
            .active_transfers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Cancel changes the state and generation under this same lock. Resume can
        // change the state back, but dispatches from before Cancel still cannot register.
        let state = self.job_manager.get_state(job_id);
        if state == Some(JobState::Canceled) {
            return Err("transfer canceled".into());
        }
        if self.job_manager.cancel_generation(job_id) != dispatch_generation {
            return Err(STALE_TRANSFER_DISPATCH.into());
        }
        let control = active
            .entry(job_id.0)
            .or_insert_with(|| {
                let control = Arc::new(TransferControl::new());
                // Registrations live only while items are in flight; preserve Pause between
                // items as well as across concurrent admissions.
                if state == Some(JobState::Paused) {
                    control.pause();
                }
                control
            })
            .clone();
        Ok(TransferAdmission {
            runtime: self,
            job_id: job_id.0,
            control: Some(control),
        })
    }

    #[cfg(test)]
    pub(crate) fn apply_pending_item(
        self: Arc<Self>,
        job_id: JobId,
        task_index: usize,
        item: PendingFileItem,
        is_move: bool,
        resolution: ConflictResolution,
        base_bytes_completed: u64,
    ) -> impl std::future::Future<Output = Result<TransferItemOutcome, TransferFailure>> + Send + 'static
    {
        let execution = self.apply_pending_item_recording(
            job_id,
            task_index,
            (item, None, None),
            is_move,
            false,
            resolution,
            base_bytes_completed,
        );
        async move { execution.await.0 }
    }

    /// Capture the cancellation generation and error guidance on the UI thread.
    #[expect(
        clippy::too_many_arguments,
        reason = "Carries the retained-move flag alongside the captured generation and guidance"
    )]
    pub(crate) fn apply_pending_item_recording(
        self: Arc<Self>,
        job_id: JobId,
        task_index: usize,
        item: (
            PendingFileItem,
            Option<ObjectRef>,
            Option<DriveTransferMove>,
        ),
        is_move: bool,
        retained_move: bool,
        resolution: ConflictResolution,
        base_bytes_completed: u64,
    ) -> impl std::future::Future<
        Output = (
            Result<TransferItemOutcome, TransferFailure>,
            Vec<crate::undo::UndoItem>,
        ),
    > + Send
           + 'static {
        let dispatch_generation = self.job_manager.cancel_generation(&job_id);
        let guidance = self.backend_error_guidance();
        async move {
            let overwrites = Mutex::new(Vec::new());
            let result = self
                .clone()
                .apply_pending_item_inner(
                    job_id.clone(),
                    task_index,
                    item,
                    is_move,
                    retained_move,
                    resolution,
                    base_bytes_completed,
                    dispatch_generation,
                    &guidance,
                    &overwrites,
                )
                .await;
            // An admitted dispatch keeps its canceled control even after the job resumes.
            let result = match result {
                Err(TransferFailure::Canceled(_))
                    if self.job_manager.cancel_generation(&job_id) != dispatch_generation
                        && self.job_manager.get_state(&job_id) != Some(JobState::Canceled) =>
                {
                    Err(TransferFailure::Error(STALE_TRANSFER_DISPATCH.to_string()))
                }
                result => result,
            };
            (result, overwrites.into_inner().expect("overwrite receipts"))
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Carries the captured generation and guidance alongside the transfer arguments"
    )]
    async fn apply_pending_item_inner(
        self: Arc<Self>,
        job_id: JobId,
        task_index: usize,
        item: (
            PendingFileItem,
            Option<ObjectRef>,
            Option<DriveTransferMove>,
        ),
        is_move: bool,
        retained_move: bool,
        resolution: ConflictResolution,
        base_bytes_completed: u64,
        dispatch_generation: u64,
        guidance: &BackendErrorGuidance,
        overwrites: &Mutex<Vec<crate::undo::UndoItem>>,
    ) -> Result<TransferItemOutcome, TransferFailure> {
        let (item, drive_target, drive_move_retry) = item;
        #[cfg(test)]
        tests::pause_admission(&job_id, tests::AdmissionStage::BeforeRegistration).await;

        let evidence = DestinationWriteEvidence::default();
        let admission = self
            .admit_transfer_for(&job_id, dispatch_generation)
            .map_err(|error| evidence.failure(error))?;
        let control = admission.control();
        #[cfg(test)]
        tests::pause_admission(&job_id, tests::AdmissionStage::Preflight).await;

        // Drive's native move validates folder ancestry by exact IDs and never stats
        // a shortcut target. Other transfers still use their normal preflight.
        let preflight = if is_move && is_google_drive_backend_id(&item.source.key.backend_id) {
            item.source
                .ensure_operable()
                .map(|()| None)
                .map_err(|error| error.to_string())
        } else {
            self.ensure_safe_transfer_destination(&item.source, Path::new(&item.destination_path))
                .await
        };
        // Cancellation wins even if preflight also failed. Never look up (or recreate) a
        // control after the await: Cancel may have removed it, but this item still owns it.
        if control.cancel_token().is_cancelled()
            || self.job_manager.get_state(&job_id) == Some(JobState::Canceled)
        {
            return Err(evidence.failure("transfer canceled".to_string()));
        }
        let remote_is_directory = preflight.map_err(|error| evidence.failure(error))?;
        let task_id = persisted_task_id(&job_id, task_index);

        let (progress_tx, mut progress_rx) =
            watch::channel(ProgressInfo::single_file(0, None, false));

        let progress_runtime = Arc::clone(&self);
        let progress_job_id = job_id.clone();
        let progress_task_id = task_id.clone();
        let progress_forwarder = tokio::spawn(async move {
            while progress_rx.changed().await.is_ok() {
                let progress = progress_rx.borrow().clone();
                let aggregate_bytes = progress_runtime.update_active_job_progress(
                    &progress_job_id,
                    &progress_task_id,
                    base_bytes_completed,
                    progress.bytes_completed,
                );
                progress_runtime
                    .job_manager
                    .update_progress(&progress_job_id, aggregate_bytes);
                progress_runtime.update_task_progress(
                    &progress_job_id,
                    &progress_task_id,
                    progress.bytes_completed,
                );
            }
        });

        let context = TransferExecutionContext {
            job_id: &job_id,
            task_index,
            record_chunk_state: true,
            is_move,
            retained_move,
            drive_target: drive_target.as_ref(),
            drive_move_retry: drive_move_retry.as_ref(),
            overwrites,
            created_drive_objects: None,
            drive_move_sources: None,
            drive_copy_source: None,
            progress_tx: &progress_tx,
            control,
            evidence: &evidence,
            guidance,
        };
        let transfer_result = self
            .transfer_path(
                &context,
                TransferPathRequest {
                    source: &item.source,
                    remote_is_directory,
                    destination: &item.destination_path,
                    is_move,
                    resolution,
                },
            )
            .await;

        drop(progress_tx);
        let _ = progress_forwarder.await;

        let aggregate_bytes = match &transfer_result {
            Ok(outcome) => self.finalize_active_job_progress(
                &job_id,
                &task_id,
                base_bytes_completed,
                Some(outcome.bytes_completed),
            ),
            Err(_) => {
                self.finalize_active_job_progress(&job_id, &task_id, base_bytes_completed, None)
            }
        };
        self.job_manager.update_progress(&job_id, aggregate_bytes);

        match transfer_result {
            Ok(outcome) => {
                if outcome.applied {
                    self.update_task_state_with_installed_path(
                        &job_id,
                        task_index,
                        TaskState::Completed,
                        None,
                        // Native Drive Undo needs the in-session receipt, not a persisted path.
                        if outcome.undoable && outcome.exact_move.is_none() {
                            outcome.installed_path.as_deref()
                        } else {
                            None
                        },
                    );
                } else {
                    self.skip_task(&job_id, task_index);
                }
                Ok(outcome)
            }
            Err(error) => {
                self.update_task_state(&job_id, task_index, TaskState::Failed, Some(&error));
                Err(evidence.failure(error))
            }
        }
    }

    fn transfer_path<'a>(
        self: &'a Arc<Self>,
        context: &'a TransferExecutionContext<'a>,
        request: TransferPathRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TransferItemOutcome, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let job_id = context.job_id;
            let task_index = context.task_index;
            let control = context.control;
            let evidence = context.evidence;
            let TransferPathRequest {
                source,
                remote_is_directory,
                destination,
                is_move,
                resolution,
            } = request;
            source
                .ensure_operable()
                .map_err(|error| error.to_string())?;
            let dst_path = Path::new(destination);
            wait_if_paused_or_canceled(control).await?;
            if self.job_manager.get_state(job_id) != Some(JobState::Running) {
                self.wait_for_backend_slots(
                    job_id,
                    control,
                    &[
                        backend_type_from_id(&source.key.backend_id),
                        backend_type_from_id(&self.backend_id_for_path(dst_path)),
                    ],
                )
                .await?;

                self.set_transfer_job_state(job_id, control, JobState::Running)?;
                self.update_task_state(job_id, task_index, TaskState::Running, None);
            }

            if is_move && is_google_drive_backend_id(&source.key.backend_id) {
                if let Some(receipt) = context.drive_move_retry {
                    return self.resume_drive_transfer_move(context, receipt).await;
                }
                return self
                    .transfer_drive_move(context, source, dst_path, resolution)
                    .await;
            }

            if matches!(resolution, ConflictResolution::Skip)
                && self
                    .destination_entry_exists(dst_path, context.guidance)
                    .await?
            {
                self.update_task_state(job_id, task_index, TaskState::Skipped, None);
                return Ok(TransferItemOutcome {
                    bytes_completed: 0,
                    applied: false,
                    installed_path: None,
                    undoable: false,
                    exact_move: None,
                });
            }

            let final_dst = self
                .resolve_destination_path_async(dst_path, &resolution, context.guidance)
                .await?;
            // Record the exact installed path, including when it equals the requested
            // destination: a completion without this proof cannot support Undo later.
            let installed_path = Some(final_dst.to_string_lossy().into_owned());
            // Skip already checked for an existing entry, and Rename chose an exact path.
            // WebDAV can guard that path atomically, but cannot skip or rename in the adapter.
            let mut resolution = match resolution {
                ConflictResolution::Skip | ConflictResolution::Rename
                    if self.resolve_backend(&final_dst).is_webdav() =>
                {
                    ConflictResolution::Fail
                }
                resolution => resolution,
            };
            let mut source_is_directory = remote_is_directory;
            if matches!(resolution, ConflictResolution::Overwrite) {
                let dst = self.resolve_backend(&final_dst);
                if is_google_drive_backend_id(&dst.backend_id) && source_is_directory.is_none() {
                    source_is_directory = Some(self.is_directory_object(source).await?);
                }
                if is_google_drive_backend_id(&dst.backend_id) && source_is_directory == Some(false)
                {
                    let target = self.object_ref_for_path(&final_dst, &dst)?;
                    self.check_drive_overwrite_target(&target, context.drive_target)?;
                    if target.key.stable_id.0.starts_with("pending:") {
                        // A proved absent name may be created, but cannot authorize an overwrite.
                        resolution = ConflictResolution::Fail;
                    } else {
                        if context.is_move {
                            let (bytes_completed, undo) = self
                                .move_drive_file(
                                    source,
                                    &final_dst,
                                    &dst,
                                    &target,
                                    (job_id.clone(), task_index),
                                    context.progress_tx,
                                    control,
                                    context.evidence,
                                )
                                .await?;
                            evidence.applied(installed_path.clone());
                            context
                                .overwrites
                                .lock()
                                .expect("overwrite receipts")
                                .push(undo);
                            return Ok(TransferItemOutcome {
                                bytes_completed,
                                applied: true,
                                installed_path,
                                undoable: false,
                                exact_move: None,
                            });
                        } else {
                            let (bytes_completed, undo) = self
                                .overwrite_drive_file(
                                    source,
                                    &final_dst,
                                    &dst,
                                    &target,
                                    (job_id.clone(), task_index),
                                    context.progress_tx,
                                    control,
                                    context.evidence,
                                )
                                .await?;
                            evidence.applied(installed_path.clone());
                            let mut receipts =
                                context.overwrites.lock().expect("overwrite receipts");
                            let index = receipts.len();
                            let source_etag = undo
                                .drive_overwrite
                                .as_ref()
                                .and_then(|overwrite| overwrite.source_etag())
                                .map(str::to_owned);
                            receipts.push(undo);
                            context.record_drive_move_file(source, None, Some(index), source_etag);
                            return Ok(TransferItemOutcome {
                                bytes_completed,
                                applied: true,
                                installed_path,
                                undoable: false,
                                exact_move: None,
                            });
                        }
                    }
                }
            }
            // Past this point an installed symlink, directory, child or file may write to the
            // destination. A cancellation from here on is never proof of a no-write replay.
            evidence.may_have_written();
            #[cfg(test)]
            tests::pause_admission(job_id, tests::AdmissionStage::AfterDestinationResolution).await;

            match self
                .transfer_local_symlink(source, &final_dst, is_move, &resolution)
                .await?
            {
                SymlinkTransfer::Recreated => {
                    context.record_drive_move_file(source, None, None, None);
                    evidence.applied(installed_path.clone());
                    return Ok(TransferItemOutcome {
                        bytes_completed: 0,
                        applied: true,
                        installed_path,
                        undoable: true,
                        exact_move: None,
                    });
                }
                SymlinkTransfer::LinksToAncestor => {
                    // Nothing was copied; undoing it would target an unrelated destination.
                    return Ok(TransferItemOutcome {
                        bytes_completed: 0,
                        applied: false,
                        installed_path: None,
                        undoable: false,
                        exact_move: None,
                    });
                }
                SymlinkTransfer::NotHandled => {}
            }

            let is_directory = match source_is_directory {
                Some(is_directory) => is_directory,
                None => self.is_directory_object(source).await?,
            };
            if is_directory {
                return self
                    .transfer_directory(
                        context,
                        TransferDirectoryRequest {
                            source,
                            destination: &final_dst,
                            is_move,
                            resolution,
                        },
                    )
                    .await
                    .map(|mut outcome| {
                        if outcome.applied {
                            evidence.applied(installed_path.clone());
                            outcome.installed_path = installed_path;
                        }
                        outcome
                    });
            }

            let installed = self
                .transfer_file(context, source, &final_dst, is_move, resolution)
                .await
                .inspect(|_| evidence.applied(installed_path.clone()));
            // Test-only: inject a cancellation observed after the real destination write.
            #[cfg(test)]
            let installed = tests::cancel_after_destination_write(job_id, installed);
            installed.map(|result| {
                context.record_drive_move_file(
                    source,
                    result.destination.as_ref(),
                    None,
                    result.source_etag,
                );
                TransferItemOutcome {
                    bytes_completed: result.bytes_transferred,
                    applied: true,
                    installed_path,
                    undoable: !result.removed_pinned_source,
                    exact_move: None,
                }
            })
        })
    }

    async fn transfer_drive_move(
        &self,
        context: &TransferExecutionContext<'_>,
        source: &ObjectRef,
        destination: &Path,
        resolution: ConflictResolution,
    ) -> Result<TransferItemOutcome, String> {
        let resolved = self.resolve_backend(Path::new(&source.display_path));
        let dst_backend = self.resolve_backend(destination);
        let same_backend = resolved.backend_id == dst_backend.backend_id;
        if !same_backend
            && matches!(resolution, ConflictResolution::Skip)
            && self
                .destination_entry_exists(destination, context.guidance)
                .await?
        {
            return Ok(TransferItemOutcome {
                bytes_completed: 0,
                applied: false,
                installed_path: None,
                undoable: false,
                exact_move: None,
            });
        }
        if !same_backend {
            // A source version check is not a substitute for the source adapter's removal contract.
            if context
                .require_move_method(&resolved, &dst_backend, false)
                .is_err()
            {
                return Err(context.guidance.drive_source_move_unsupported.clone());
            }
            return self
                .transfer_drive_copy_delete(
                    context,
                    source,
                    destination,
                    (&resolved, &dst_backend),
                    resolution,
                )
                .await;
        }
        if context.require_move_method(&resolved, &dst_backend, true)? != MoveMethod::RenameMove {
            return Err(context.guidance.unsupported.clone());
        }
        let src = self.source_object_ref(source, &resolved)?;
        let parent_path = destination
            .parent()
            .ok_or("Google Drive move has no destination parent")?;
        let parent = self
            .resolve_remote_directory_path(&parent_path.to_string_lossy(), context.guidance, false)
            .await?;
        let relative = self.relative_display_path(destination, &resolved)?;
        if relative.is_empty() {
            return Err("cannot move an item onto the Google Drive root".into());
        }
        let basename = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
        let component = basename(&relative);
        let name = if component == basename(&src.display_path) {
            None
        } else {
            Some(
                resolved
                    .adapter
                    .decode_path_component(&component)
                    .map_err(|error| context.guidance.format_backend(error))?,
            )
        };
        let dst = ObjectRef {
            parent_stable_id: Some(parent.key.stable_id),
            display_path: relative,
            ..src.clone()
        };
        wait_if_paused_or_canceled(context.control).await?;
        context.evidence.may_have_written();
        let exact_move = self
            .apply_exact_drive_move(
                &resolved,
                &src,
                &dst,
                ExactMoveOptions {
                    name: name.as_deref(),
                    on_conflict: resolution,
                    expected_name: None,
                },
                context.guidance,
            )
            .await?;
        let installed_path = exact_move
            .as_ref()
            .map(|receipt| receipt.after.object.display_path.clone());
        if installed_path.is_some() {
            context.evidence.applied(installed_path.clone());
        }
        Ok(TransferItemOutcome {
            bytes_completed: 0,
            applied: exact_move.is_some(),
            undoable: exact_move.is_some(),
            installed_path,
            exact_move,
        })
    }

    async fn transfer_drive_copy_delete(
        &self,
        context: &TransferExecutionContext<'_>,
        source: &ObjectRef,
        destination: &Path,
        (resolved, dst_backend): (&ResolvedBackend, &ResolvedBackend),
        resolution: ConflictResolution,
    ) -> Result<TransferItemOutcome, String> {
        let src = self.source_object_ref(source, resolved)?;
        if is_google_drive_backend_id(&dst_backend.backend_id) {
            let drives = (
                drive_adapter(resolved.adapter.as_ref())?,
                drive_adapter(dst_backend.adapter.as_ref())?,
            );
            return self
                .transfer_file_between_drives(context, &src, destination, drives, resolution)
                .await;
        }
        self.transfer_drive_file_to_local(context, source, resolved, destination, resolution)
            .await
    }

    fn transfer_directory<'a>(
        self: &'a Arc<Self>,
        context: &'a TransferExecutionContext<'a>,
        request: TransferDirectoryRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TransferItemOutcome, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let control = context.control;
            let TransferDirectoryRequest {
                source,
                destination,
                is_move,
                resolution,
            } = request;
            self.ensure_directory_destination_outside_source(source, destination)
                .await?;
            wait_if_paused_or_canceled(control).await?;
            let src_path = Path::new(&source.display_path);
            let src_resolved = self.resolve_backend(src_path);
            let dst_resolved = self.resolve_backend(destination);
            let same_backend =
                self.same_backend(src_path, &src_resolved, destination, &dst_resolved);
            let high_risk_path =
                is_high_risk_path(&src_resolved, &dst_resolved, src_path, destination);

            if is_move && is_google_drive_backend_id(&src_resolved.backend_id) && !same_backend {
                return Err(context.guidance.drive_source_move_unsupported.clone());
            }

            if is_move
                && matches!(
                    context.require_move_method(&src_resolved, &dst_resolved, same_backend)?,
                    MoveMethod::RenameMove
                )
            {
                let src_ref = self.source_object_ref(source, &src_resolved)?;
                let dst_ref = self.object_ref_for_path(destination, &dst_resolved)?;
                self.rename_move(
                    &src_resolved,
                    &src_ref,
                    &dst_ref,
                    &source.display_path,
                    destination,
                    &resolution,
                )
                .await?;
                return Ok(TransferItemOutcome {
                    bytes_completed: 0,
                    applied: true,
                    installed_path: None,
                    undoable: true,
                    exact_move: None,
                });
            }

            // A pinned file revision cannot authorize moving an entire directory tree.
            if is_move && src_resolved.adapter.capabilities().can_pin_move_source {
                return Err(
                    "Move requires an exact source file revision; folder move is unsupported"
                        .into(),
                );
            }

            let is_drive_source = is_google_drive_backend_id(&src_resolved.backend_id);
            let is_sftp_source = src_resolved.backend_id.0.starts_with("sftp:");
            if is_move && is_drive_source {
                return Err(context.guidance.drive_source_move_unsupported.clone());
            }
            let is_drive_destination = is_google_drive_backend_id(&dst_resolved.backend_id);
            let drive_copy_source = if is_drive_source && is_drive_destination {
                let root_source = context.drive_copy_source.unwrap_or(source);
                let src_ref = self.source_object_ref(root_source, &src_resolved)?;
                let source_id = src_resolved
                    .adapter
                    .get_stable_id(&src_ref)
                    .await
                    .map_err(|error| context.guidance.format_backend(error))?;
                let parent = destination
                    .parent()
                    .ok_or("Google Drive copy has no destination parent")?;
                let parent = self.object_ref_for_path(parent, &dst_resolved)?;
                let target = self.object_ref_for_path(destination, &dst_resolved)?;
                // The final name has already been resolved against the destination listing.
                let merge_into =
                    (!target.key.stable_id.0.starts_with("pending:")).then_some(&target);
                drive_adapter(dst_resolved.adapter.as_ref())?
                    .ensure_directory_copy_outside_source(&source_id.0, &parent, merge_into)
                    .await
                    .map_err(|error| drive_directory_transfer_error(context.guidance, error))?;
                Some(root_source)
            } else {
                None
            };
            let children = self.list_directory_children(source, &src_resolved).await?;
            if is_drive_source
                && children
                    .iter()
                    .any(|child| child.is_dir && child.is_symlink)
            {
                return Err(GoogleDriveAdapter::FOLDER_SHORTCUT_COPY_ERROR.into());
            }
            wait_if_paused_or_canceled(control).await?;
            // Only the root Move owns the shared source journal. Nested directory calls
            // reuse the parent journal and must not consume an empty local one.
            let is_root_drive_move =
                context.drive_move_sources.is_none() && is_move && is_drive_destination;
            let new_sources: Mutex<DriveMoveSources> = Mutex::default();
            let move_sources = if is_root_drive_move {
                Some(&new_sources)
            } else {
                context.drive_move_sources
            };
            // A Drive copy may follow a directory symlink. Only the link belongs to
            // this move, not the target entries visited by the recursive copy.
            let source_is_link = move_sources.is_some()
                && !self.is_virtual_display_path(&source.display_path)
                && tokio::fs::symlink_metadata(src_path)
                    .await
                    .map_err(|error| error.to_string())?
                    .is_symlink();
            let new_journal = Mutex::default();
            let created_drive_objects = context.created_drive_objects.unwrap_or(&new_journal);
            let child_context = TransferExecutionContext {
                job_id: context.job_id,
                task_index: context.task_index,
                record_chunk_state: false,
                // Overwrite children must also be copies until every child is applied.
                is_move: context.is_move && !is_drive_destination,
                retained_move: context.retained_move,
                drive_target: None,
                drive_move_retry: None,
                overwrites: context.overwrites,
                created_drive_objects: is_drive_destination.then_some(created_drive_objects),
                drive_move_sources: move_sources.filter(|_| !source_is_link),
                drive_copy_source,
                progress_tx: context.progress_tx,
                control,
                evidence: context.evidence,
                guidance: context.guidance,
            };
            let created_checkpoint = created_drive_objects
                .lock()
                .expect("created Drive objects")
                .len();
            let overwrite_checkpoint = context.overwrites.lock().expect("overwrite receipts").len();
            let new_directory = self
                .create_transfer_directory(
                    &dst_resolved,
                    destination,
                    &resolution,
                    context.guidance,
                )
                .await?;
            let created = new_directory.is_some();
            if let Some(object) = new_directory.filter(|_| is_drive_destination) {
                created_drive_objects
                    .lock()
                    .expect("created Drive objects")
                    .push(CreatedDriveObject {
                        object,
                        etag: None,
                        is_directory: true,
                    });
            }
            // Only a directory this copy created takes the source's time; merging into an
            // existing directory leaves that directory's metadata to the file system.
            let source_mtime = match (created, self.source_object_ref(source, &src_resolved)) {
                (true, Ok(src_ref)) => src_resolved
                    .adapter
                    .stat(&src_ref)
                    .await
                    .ok()
                    .and_then(|metadata| metadata.mtime),
                _ => None,
            };

            let mut total_bytes = 0u64;
            let mut all_children_applied = true;
            for child in children {
                // SFTP stat follows links; use only a known, non-link type from this listing.
                let remote_is_directory = (is_drive_source
                    || (is_sftp_source && child.is_type_known && !child.is_symlink))
                    .then_some(child.is_dir);
                let outcome =
                    match self.transfer_destination_for_source(destination, &child.object_ref) {
                        Ok(child_dst) => {
                            let child_dst_string = child_dst.to_string_lossy();
                            #[cfg(test)]
                            tests::pause_admission(
                                context.job_id,
                                tests::AdmissionStage::BeforeDirectoryChild,
                            )
                            .await;
                            self.transfer_path(
                                &child_context,
                                TransferPathRequest {
                                    source: &child.object_ref,
                                    remote_is_directory,
                                    destination: &child_dst_string,
                                    is_move: false,
                                    resolution: resolution.clone(),
                                },
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(error) if is_drive_destination => {
                        let rollback = self
                            .rollback_drive_directory(
                                context,
                                &dst_resolved,
                                created_drive_objects,
                                created_checkpoint,
                                overwrite_checkpoint,
                            )
                            .await;
                        return Err(with_rollback_error(error, rollback));
                    }
                    Err(error) => return Err(error),
                };
                total_bytes += outcome.bytes_completed;
                all_children_applied &= outcome.applied;
            }

            // Creating the directory and its children stamped it with the current time.
            if let Some(mtime) = source_mtime {
                self.preserve_directory_mtime(destination, &dst_resolved, mtime)
                    .await;
            }

            if let Some(journal) = move_sources.filter(|_| all_children_applied) {
                let mut journal = journal.lock().expect("Drive Move sources");
                if source_is_link {
                    journal.files.push(DriveMoveFile {
                        source: source.clone(),
                        destination: None,
                        overwrite: None,
                        source_etag: None,
                    });
                } else {
                    journal.directories.push(source.clone());
                }
            }

            let mut source_removed = true;
            if is_root_drive_move {
                wait_if_paused_or_canceled(control).await?;
                if all_children_applied {
                    source_removed = self
                        .cleanup_drive_move_sources(
                            context,
                            new_sources.into_inner().expect("Drive Move sources"),
                        )
                        .await?;
                    if !source_removed {
                        return Err(format!(
                            "Drive Move incomplete: source directory not empty: {}",
                            source.display_path
                        ));
                    }
                }
            } else if is_move {
                let dst_ref = self.object_ref_for_path(destination, &dst_resolved)?;
                verify_before_move_delete(control, async {
                    if src_resolved.kind == VolumeKind::Local
                        && dst_resolved.kind == VolumeKind::Local
                        && !self.is_virtual_display_path(&source.display_path)
                        && !self.is_virtual_display_path(destination.to_string_lossy().as_ref())
                    {
                        verify_directory_mirror(src_path, destination, high_risk_path).await?;
                    } else {
                        self.verify_directory_copy(
                            source,
                            &src_resolved,
                            &dst_ref,
                            &dst_resolved,
                            high_risk_path,
                        )
                        .await?;
                    }
                    Ok(())
                })
                .await?;
                if all_children_applied {
                    // No revision token binds a recursively copied folder to its descendants.
                    if src_resolved.adapter.capabilities().can_conditional_trash {
                        return Err("Move cannot safely remove the source directory; source and copied destination were kept".into());
                    }
                    self.delete_object(source, false, context.guidance).await?;
                }
            }

            Ok(TransferItemOutcome {
                bytes_completed: total_bytes,
                // A partially skipped directory cannot be undone as a whole: Undo would
                // delete the destination the user chose to keep.
                applied: all_children_applied,
                installed_path: None,
                // A merged folder is not owned as a whole: Undo would delete the user's
                // pre-existing children along with the transferred ones.
                undoable: created && all_children_applied && source_removed,
                exact_move: None,
            })
        })
    }

    async fn cleanup_drive_move_sources(
        &self,
        context: &TransferExecutionContext<'_>,
        journal: DriveMoveSources,
    ) -> Result<bool, String> {
        #[cfg(test)]
        tests::pause_admission(
            context.job_id,
            tests::AdmissionStage::BeforeDriveMoveCleanup,
        )
        .await;
        // Check the exact journal before source cleanup; source files are not trashed until
        // atomic empty-only probes have confirmed the directory set a second time.
        let empty = std::collections::HashSet::new();
        self.verify_drive_move_journal_complete(context, &journal, &empty)
            .await?;

        // Establish atomic empty-only removal support before trashing copied files. The
        // probe is safe for non-empty directories and exposes children added after listing
        // to the second exact-set check.
        let mut removed_directories = std::collections::HashSet::new();
        for directory in &journal.directories {
            if removed_directories.contains(&directory.key.stable_id) {
                continue;
            }
            wait_if_paused_or_canceled(context.control).await?;
            let resolved = self.resolve_backend(Path::new(&directory.display_path));
            let object = self.source_object_ref(directory, &resolved)?;
            match resolved.adapter.remove_empty_directory(&object).await {
                Ok(true) => {
                    let has_journaled_children = journal.files.iter().any(|file| {
                        file.source.parent_stable_id.as_ref() == Some(&directory.key.stable_id)
                    }) || journal.directories.iter().any(|child| {
                        child.key.stable_id != directory.key.stable_id
                            && !removed_directories.contains(&child.key.stable_id)
                            && child.parent_stable_id.as_ref() == Some(&directory.key.stable_id)
                    });
                    self.invalidate_transfer_path(
                        Path::new(&directory.display_path),
                        &resolved,
                        &object,
                    );
                    if has_journaled_children {
                        return Err(format!(
                            "Drive Move source changed before deletion: directory became empty: {}",
                            directory.display_path
                        ));
                    }
                    removed_directories.insert(directory.key.stable_id.clone());
                }
                Ok(false) => {
                    self.clear_negative_path(&resolved.backend_id, &directory.display_path);
                }
                Err(error) => {
                    self.clear_negative_path(&resolved.backend_id, &directory.display_path);
                    return Err(format!(
                        "Drive Move incomplete: could not safely remove source directory {}: {}",
                        directory.display_path,
                        context.guidance.format_backend(error)
                    ));
                }
            }
        }
        self.verify_drive_move_journal_complete(context, &journal, &removed_directories)
            .await?;

        for file in &journal.files {
            self.remove_drive_move_source(
                context,
                &file.source,
                file.destination.as_ref(),
                false,
                file.overwrite,
                file.source_etag.as_deref(),
            )
            .await?;
        }
        let mut removed_all = true;
        for source in &journal.directories {
            if removed_directories.contains(&source.key.stable_id) {
                continue;
            }
            removed_all &= self
                .remove_drive_move_source(context, source, None, true, None, None)
                .await?;
        }
        Ok(removed_all)
    }

    /// Freshly compare every remaining source directory's exact child-ID set with the
    /// receipt journal. An extra (late unvisited) child fails before source files are
    /// trashed, so unvisited objects stay untouched.
    async fn verify_drive_move_journal_complete(
        &self,
        context: &TransferExecutionContext<'_>,
        journal: &DriveMoveSources,
        removed_directories: &std::collections::HashSet<StableId>,
    ) -> Result<(), String> {
        use std::collections::{HashMap, HashSet};
        let mut known: HashMap<StableId, HashSet<(StableId, String)>> = HashMap::new();
        for file in &journal.files {
            if !file.source_etag.as_deref().is_some_and(is_strong_http_etag)
                && self
                    .resolve_backend(Path::new(&file.source.display_path))
                    .adapter
                    .capabilities()
                    .can_conditional_trash
            {
                return Err(format!(
                    "Drive Move source has no strong ETag from before copying: {}",
                    file.source.display_path
                ));
            }
            if let Some(parent) = &file.source.parent_stable_id {
                known.entry(parent.clone()).or_default().insert((
                    file.source.key.stable_id.clone(),
                    file.source.display_path.clone(),
                ));
            }
        }
        for directory in &journal.directories {
            if removed_directories.contains(&directory.key.stable_id) {
                continue;
            }
            if let Some(parent) = &directory.parent_stable_id {
                known.entry(parent.clone()).or_default().insert((
                    directory.key.stable_id.clone(),
                    directory.display_path.clone(),
                ));
            }
        }
        for directory in &journal.directories {
            wait_if_paused_or_canceled(context.control).await?;
            let path = Path::new(&directory.display_path);
            let resolved = self.resolve_backend(path);
            self.clear_negative_path(&resolved.backend_id, &directory.display_path);
            let fresh = self
                .list_directory_children(directory, &resolved)
                .await
                .map_err(|error| error.to_string())?;
            let fresh_ids: HashSet<(StableId, String)> = fresh
                .into_iter()
                .map(|entry| {
                    (
                        entry.object_ref.key.stable_id,
                        entry.object_ref.display_path,
                    )
                })
                .collect();
            let expected = known
                .get(&directory.key.stable_id)
                .cloned()
                .unwrap_or_default();
            if fresh_ids != expected {
                return Err(format!(
                    "Drive Move source changed before deletion: unexpected entries in {}",
                    directory.display_path
                ));
            }
        }
        Ok(())
    }

    async fn remove_drive_move_source(
        &self,
        context: &TransferExecutionContext<'_>,
        source: &ObjectRef,
        destination: Option<&ObjectRef>,
        is_directory: bool,
        receipt: Option<usize>,
        source_etag: Option<&str>,
    ) -> Result<bool, String> {
        wait_if_paused_or_canceled(context.control).await?;
        let path = Path::new(&source.display_path);
        let resolved = self.resolve_backend(path);
        let object = self.source_object_ref(source, &resolved)?;
        if let Some(index) = receipt {
            let overwrite = context.overwrites.lock().expect("overwrite receipts")[index]
                .drive_overwrite
                .clone()
                .expect("Drive overwrite snapshots");
            let target = overwrite.destination();
            let destination_adapter = self
                .registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&target.key.backend_id)
                .ok_or_else(|| {
                    format!(
                        "Drive Move destination backend unavailable: {}",
                        target.display_path
                    )
                })?;
            overwrite
                .verify_directory_move_source(
                    resolved.adapter.as_ref(),
                    destination_adapter.as_ref(),
                    &object,
                    context.control,
                )
                .await?;
        }
        if !self.is_virtual_display_path(&source.display_path) {
            let metadata = tokio::fs::symlink_metadata(path)
                .await
                .map_err(|error| error.to_string())?;
            let id = if metadata.is_symlink() {
                get_local_stable_id(path)
            } else {
                get_stable_id_from_metadata(path, &metadata)
            };
            if metadata.is_dir() != is_directory || !id.is_ok_and(|id| id == object.key.stable_id) {
                return Err("Drive Move source identity changed before deletion".into());
            }
            if !is_directory && receipt.is_none() {
                if let Some(exact) = destination {
                    let dst_adapter = self
                        .registry
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .get(&exact.key.backend_id)
                        .ok_or_else(|| {
                            format!(
                                "Drive Move destination backend unavailable: {}",
                                exact.display_path
                            )
                        })?;
                    verify_before_move_delete(
                        context.control,
                        verify_object_copy(
                            resolved.adapter.as_ref(),
                            &object,
                            dst_adapter.as_ref(),
                            exact,
                            true,
                        ),
                    )
                    .await?;
                } else if !metadata.is_symlink() {
                    return Err(
                        "Drive Move destination identity unavailable before deletion".into(),
                    );
                }
            }
            if context.control.cancel_token().is_cancelled() {
                return Err("transfer canceled".into());
            }
            let removed = if is_directory {
                tokio::fs::remove_dir(path).await
            } else if metadata.is_symlink() {
                remove_symlink(path).await
            } else {
                tokio::fs::remove_file(path).await
            };
            if is_directory
                && removed
                    .as_ref()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::DirectoryNotEmpty)
            {
                self.clear_negative_path(&resolved.backend_id, &source.display_path);
                return Ok(false);
            }
            removed.map_err(|error| error.to_string())?;
        } else {
            let adapter = resolved.adapter.as_ref();
            // Path-addressed backends may now see another entry type at this ref.
            if !is_directory
                && receipt.is_none()
                && adapter
                    .stat(&object)
                    .await
                    .map_err(|error| context.guidance.format_backend(error))?
                    .is_dir
            {
                return Err("Drive Move source type changed before deletion".into());
            }
            if !is_directory && receipt.is_none() {
                let exact = destination.ok_or_else(|| {
                    "Drive Move destination identity unavailable before deletion".to_string()
                })?;
                let dst_adapter = self
                    .registry
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&exact.key.backend_id)
                    .ok_or_else(|| {
                        format!(
                            "Drive Move destination backend unavailable: {}",
                            exact.display_path
                        )
                    })?;
                verify_before_move_delete(
                    context.control,
                    verify_object_copy(adapter, &object, dst_adapter.as_ref(), exact, true),
                )
                .await?;
            }
            // Recheck cancellation after verification, without introducing another pause.
            if context.control.cancel_token().is_cancelled() {
                return Err("transfer canceled".into());
            }
            if is_directory {
                let removed = match adapter.remove_empty_directory(&object).await {
                    Ok(removed) => removed,
                    Err(error) => {
                        self.clear_negative_path(&resolved.backend_id, &source.display_path);
                        return Err(format!(
                            "Drive Move incomplete: could not safely remove source directory {}: {}",
                            source.display_path,
                            context.guidance.format_backend(error)
                        ));
                    }
                };
                if !removed {
                    self.clear_negative_path(&resolved.backend_id, &source.display_path);
                    return Ok(false);
                }
            } else if receipt.is_some() {
                super::drive_overwrite::delete_exact_source(adapter, &object, source_etag).await?;
            } else {
                delete_source_after_verify(adapter, &object, source_etag)
                    .await
                    .map_err(|error| {
                        if adapter.capabilities().can_conditional_trash
                            && matches!(error, BackendError::Conflict { .. })
                        {
                            format!(
                                "Drive Move source revision changed before cleanup: {}",
                                source.display_path
                            )
                        } else {
                            context.guidance.format_backend(error)
                        }
                    })?;
            }
        }
        self.invalidate_transfer_path(path, &resolved, &object);
        if let Some(index) = receipt {
            context.overwrites.lock().expect("overwrite receipts")[index]
                .drive_overwrite
                .as_mut()
                .expect("Drive overwrite snapshots")
                .mark_directory_move_source_removed();
        }
        Ok(true)
    }

    async fn rollback_drive_directory(
        &self,
        context: &TransferExecutionContext<'_>,
        destination: &ResolvedBackend,
        created_drive_objects: &Mutex<Vec<CreatedDriveObject>>,
        created_checkpoint: usize,
        overwrite_checkpoint: usize,
    ) -> Vec<String> {
        let receipts = context
            .overwrites
            .lock()
            .expect("overwrite receipts")
            .get(overwrite_checkpoint..)
            .unwrap_or_default()
            .to_vec();
        let mut failed_receipts = Vec::new();
        let mut failures = Vec::new();
        for receipt in receipts.iter().rev() {
            if let Err(error) = self.replay_drive_overwrite(receipt, true).await {
                failures.push(format!("overwrite rollback failed: {error}"));
                failed_receipts.push(receipt.clone());
            }
        }
        {
            let mut all = context.overwrites.lock().expect("overwrite receipts");
            all.truncate(overwrite_checkpoint);
            all.extend(failed_receipts.into_iter().rev());
        }

        let created = {
            let mut all = created_drive_objects.lock().expect("created Drive objects");
            let checkpoint = created_checkpoint.min(all.len());
            all.split_off(checkpoint)
        };
        let mut failed_objects = Vec::new();
        for is_directory in [false, true] {
            for entry in created
                .iter()
                .rev()
                .filter(|entry| entry.is_directory == is_directory)
            {
                if is_directory {
                    let empty =
                        directory_is_empty(destination.adapter.as_ref(), &entry.object).await;
                    if matches!(empty, Ok(true)) {
                        #[cfg(test)]
                        tests::pause_admission(
                            context.job_id,
                            tests::AdmissionStage::BeforeDriveFolderRollbackTrash,
                        )
                        .await;
                    }
                    let failure = match empty {
                        // Drive Trash recursively affects descendants, and its current adapter
                        // has no conditional empty-only operation. An empty listing is not a
                        // safe authorization to trash the folder after a concurrent create.
                        Ok(true) => format!(
                            "cannot safely trash created Drive directory without an atomic empty-only operation: {}",
                            entry.object.display_path
                        ),
                        Ok(false) => format!(
                            "created Drive directory was not empty during rollback: {}",
                            entry.object.display_path
                        ),
                        Err(error) => {
                            format!("could not establish Drive directory emptiness: {error}")
                        }
                    };
                    failures.push(failure);
                    failed_objects.push(CreatedDriveObject {
                        object: entry.object.clone(),
                        etag: entry.etag.clone(),
                        is_directory: true,
                    });
                    continue;
                }
                let capabilities = destination.adapter.capabilities();
                let result = if capabilities.can_conditional_trash {
                    match entry
                        .etag
                        .as_deref()
                        .filter(|etag| is_strong_http_etag(etag))
                    {
                        Some(etag) => {
                            destination
                                .adapter
                                .trash_if_match(&entry.object, etag)
                                .await
                        }
                        None => Err(iris_core_domain::types::error::BackendError::Unsupported {
                            operation:
                                "conditional trash of created Drive object without a strong ETag",
                        }),
                    }
                } else {
                    Err(iris_core_domain::types::error::BackendError::Unsupported {
                        operation: "conditional trash of created Drive object",
                    })
                };
                if let Err(error) = result {
                    failures.push(format!(
                        "could not safely trash created Drive object: {error}"
                    ));
                    failed_objects.push(CreatedDriveObject {
                        object: entry.object.clone(),
                        etag: entry.etag.clone(),
                        is_directory: false,
                    });
                }
            }
        }
        if !failed_objects.is_empty() {
            let mut all = created_drive_objects.lock().expect("created Drive objects");
            let checkpoint = created_checkpoint.min(all.len());
            all.truncate(checkpoint);
            all.extend(failed_objects);
        }
        failures
    }

    async fn transfer_file(
        &self,
        context: &TransferExecutionContext<'_>,
        src: &ObjectRef,
        dst: &Path,
        is_move: bool,
        resolution: ConflictResolution,
    ) -> Result<TransferResult, String> {
        let progress_tx = context.progress_tx;
        let control = context.control;
        wait_if_paused_or_canceled(control).await?;
        let src_path = Path::new(&src.display_path);

        let src_resolved = self.resolve_backend(src_path);
        let dst_resolved = self.resolve_backend(dst);
        let src_ref = self.source_object_ref(src, &src_resolved)?;
        let dst_ref = self.object_ref_for_path(dst, &dst_resolved)?;
        let same_backend = self.same_backend(src_path, &src_resolved, dst, &dst_resolved);
        let high_risk_path = is_high_risk_path(&src_resolved, &dst_resolved, src_path, dst);
        let started_at = std::time::Instant::now();
        // One-time retained Move: consume the pre-captured proposal with this job's
        // TransferControl/progress and Fail semantics. Ordinary copy-delete (with
        // reconcile) never retains; generic Move capabilities stay false. A
        // retained job without a live proposal fails closed before any write or
        // relay on all platforms; Retry routes to fresh consent.
        if is_move && context.retained_move {
            #[cfg(windows)]
            if let Some(proposal) = self.take_retained_move_proposal(context.job_id) {
                let result = proposal
                    .confirm(control, progress_tx)
                    .await
                    .map_err(|error| relay_transfer_error(error, context.guidance))?;
                self.invalidate_transfer_path(dst, &dst_resolved, &dst_ref);
                if let Some(destination) = &result.destination {
                    self.remember_remote_destination_if_known(&dst_resolved, destination);
                }
                record_transfer_sample(
                    &src_resolved,
                    &dst_resolved,
                    result.bytes_transferred,
                    started_at,
                );
                return Ok(result);
            }
            return Err(crate::i18n::tr("retained-move-expired"));
        }
        let resumable = context
            .record_chunk_state
            .then(|| ResumableTransferContext {
                job_store: Arc::clone(&self.job_store),
                job_id: context.job_id.clone(),
                entry_index: context.task_index as u64,
            });

        // Preflight handles Skip and picks the exact destination for Rename. Keep those
        // writes no-replace so a late conflict cannot redirect them to an untracked path.
        let relay_conflict = match resolution {
            ConflictResolution::Overwrite => ConflictResolution::Overwrite,
            _ => ConflictResolution::Fail,
        };

        // Only a no-replace write can establish new file ownership. Use relay for these
        // copies: it returns the write's exact ID rather than a server-side copy ticket.
        let drive_creations = context.created_drive_objects.filter(|_| {
            is_google_drive_backend_id(&dst_resolved.backend_id)
                && !is_move
                && matches!(relay_conflict, ConflictResolution::Fail)
        });

        let mut server_side_move = false;
        if is_move {
            match context.require_move_method(&src_resolved, &dst_resolved, same_backend)? {
                MoveMethod::RenameMove => {
                    self.rename_move(
                        &src_resolved,
                        &src_ref,
                        &dst_ref,
                        &src.display_path,
                        dst,
                        &resolution,
                    )
                    .await?;
                    return self
                        .finish_server_side_transfer(
                            (dst, &dst_ref),
                            context,
                            &src_resolved,
                            &dst_resolved,
                            started_at,
                        )
                        .await;
                }
                MoveMethod::ServerSideCopyThenDelete => server_side_move = true,
                MoveMethod::ClientRelayThenDelete => {}
            }
        } else if drive_creations.is_none() {
            match select_copy_method(
                &src_resolved.adapter.capabilities(),
                &dst_resolved.adapter.capabilities(),
                same_backend,
            ) {
                CopyMethod::CloneCopy | CopyMethod::ServerSideCopy => {
                    src_resolved
                        .adapter
                        .copy_with_control(
                            &src_ref,
                            &dst_ref,
                            CopyOptions {
                                on_conflict: resolution,
                            },
                            Some(control),
                        )
                        .await
                        .map_err(|error| relay_transfer_error(error, context.guidance))?;
                    return self
                        .finish_server_side_transfer(
                            (dst, &dst_ref),
                            context,
                            &src_resolved,
                            &dst_resolved,
                            started_at,
                        )
                        .await;
                }
                CopyMethod::ClientRelayCopy => {}
            }
        }

        let result = if is_move {
            move_via_copy_with_verify_and_control(
                src_resolved.adapter.as_ref(),
                &src_ref,
                dst_resolved.adapter.as_ref(),
                &dst_ref,
                progress_tx,
                MoveCopyOptions {
                    server_side: server_side_move,
                    #[cfg(windows)]
                    retention: None,
                    on_conflict: relay_conflict,
                    control: Some(control),
                    resumable: resumable.as_ref(),
                    user_requested_strong_verify: false,
                    high_risk_path,
                    retry_policy: None,
                },
            )
            .await
            .map_err(|error| relay_transfer_error(error, context.guidance))
        } else {
            client_relay_copy(
                src_resolved.adapter.as_ref(),
                &src_ref,
                dst_resolved.adapter.as_ref(),
                &dst_ref,
                progress_tx,
                CopyRelayOptions {
                    on_conflict: relay_conflict,
                    control: Some(control),
                    resumable: resumable.as_ref(),
                    retry_policy: None,
                },
            )
            .await
            .map_err(|error| error.to_string())
        };
        let result = result.inspect_err(|_| {
            // An error is not proof that the upload left nothing behind. Drop the
            // cached destination and its parent listing before another attempt.
            self.invalidate_transfer_path(dst, &dst_resolved, &dst_ref);
        })?;

        if is_move {
            self.reconcile_copy_delete_move(
                src_path,
                &src_resolved,
                &src_ref,
                dst,
                &dst_resolved,
                &dst_ref,
            );
        } else if result.destination.is_some() || drive_creations.is_some() {
            self.invalidate_transfer_path(dst, &dst_resolved, &dst_ref);
        }
        if let Some(created) = drive_creations {
            let object =
                require_exact_drive_creation(&dst_resolved, dst, result.destination.as_ref())?;
            created
                .lock()
                .expect("created Drive objects")
                .push(CreatedDriveObject {
                    object: object.clone(),
                    etag: result.destination_etag.clone(),
                    is_directory: false,
                });
        }
        if let Some(destination) = &result.destination {
            self.remember_remote_destination_if_known(&dst_resolved, destination);
        }
        record_transfer_sample(
            &src_resolved,
            &dst_resolved,
            result.bytes_transferred,
            started_at,
        );
        Ok(result)
    }

    /// Moves within one backend by renaming; remote exact IDs are rebound only when
    /// the adapter preserves them and both parent chains reach the backend root.
    async fn rename_move(
        &self,
        src_resolved: &ResolvedBackend,
        src_ref: &ObjectRef,
        dst_ref: &ObjectRef,
        src_display_path: &str,
        dst: &Path,
        resolution: &ConflictResolution,
    ) -> Result<(), String> {
        src_resolved
            .adapter
            .move_object(
                src_ref,
                dst_ref,
                MoveOptions {
                    on_conflict: resolution.clone(),
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        if self.is_virtual_display_path(src_display_path) {
            // src_ref/dst_ref carry backend-relative paths; the source is an exact key.
            if src_resolved.adapter.move_preserves_stable_ids() {
                self.reconcile_remote_mutation(src_resolved, src_ref, Some(dst_ref), true);
            } else {
                self.retire_remote_source_and_remember_destination(src_resolved, src_ref, dst_ref);
            }
        } else {
            self.rebind_local_display_path_prefix(
                &src_resolved.backend_id,
                src_display_path,
                &dst.to_string_lossy(),
            );
        }
        Ok(())
    }

    /// Reports a transfer done by the storage service: the size comes from the destination.
    async fn finish_server_side_transfer(
        &self,
        (dst, dst_ref): (&Path, &ObjectRef),
        context: &TransferExecutionContext<'_>,
        src_resolved: &ResolvedBackend,
        dst_resolved: &ResolvedBackend,
        started_at: std::time::Instant,
    ) -> Result<TransferResult, String> {
        let total_bytes = if dst_resolved.is_webdav() {
            // Preflight may have cached absence, and MOVE invalidates the parent listing.
            // The WebDAV operation already used this exact path-addressed destination.
            dst_resolved
                .adapter
                .stat(dst_ref)
                .await
                .map_err(|error| context.guidance.format_backend(error))?
                .size
        } else {
            self.stat_path(dst.to_string_lossy().as_ref(), context.guidance)
                .await?
                .and_then(|meta| meta.size)
        }
        .unwrap_or(0);
        record_transfer_sample(src_resolved, dst_resolved, total_bytes, started_at);
        Ok(iris_transfer::executor::finish_file(
            context.progress_tx,
            total_bytes,
        ))
    }

    async fn preserve_directory_mtime(
        &self,
        destination: &Path,
        dst_resolved: &ResolvedBackend,
        mtime: SystemTime,
    ) {
        let Ok(dst_ref) = self.object_ref_for_path(destination, dst_resolved) else {
            return;
        };
        match dst_resolved.adapter.set_mtime(&dst_ref, mtime).await {
            Ok(()) | Err(BackendError::Unsupported { .. }) => {}
            Err(error) => tracing::warn!(
                path_hash = %iris_core_domain::observability::path_hash(&dst_ref.display_path),
                "failed to preserve the source directory modification time: {error}"
            ),
        }
    }

    pub(super) async fn wait_for_backend_slots(
        &self,
        job_id: &JobId,
        control: &TransferControl,
        backend_types: &[String],
    ) -> Result<(), String> {
        let unique_backend_types = backend_types
            .iter()
            .filter(|backend_type| !backend_type.is_empty())
            .fold(Vec::<String>::new(), |mut kinds, backend_type| {
                if !kinds.contains(backend_type) {
                    kinds.push((*backend_type).clone());
                }
                kinds
            });

        while unique_backend_types
            .iter()
            .any(|backend_type| !self.job_manager.can_start_job(backend_type))
        {
            wait_if_paused_or_canceled(control).await?;
            self.set_transfer_job_state(job_id, control, JobState::WaitingRemote)?;
            sleep(Duration::from_millis(50)).await;
        }

        Ok(())
    }
}

/// Remote ends or a different parent folder call for verification before the source goes.
fn is_high_risk_path(
    src_resolved: &ResolvedBackend,
    dst_resolved: &ResolvedBackend,
    src: &Path,
    dst: &Path,
) -> bool {
    src_resolved.kind != VolumeKind::Local
        || dst_resolved.kind != VolumeKind::Local
        || src.parent() != dst.parent()
}

fn record_transfer_sample(
    src: &ResolvedBackend,
    dst: &ResolvedBackend,
    bytes_transferred: u64,
    started_at: std::time::Instant,
) {
    let elapsed = started_at.elapsed();
    let mut observed = Vec::<&str>::new();
    for backend_id in [&src.backend_id.0, &dst.backend_id.0] {
        let backend_type = backend_id.split(':').next().unwrap_or(backend_id);
        if observed.contains(&backend_type) {
            continue;
        }
        observed.push(backend_type);
        let _ = iris_transfer::method_selector::observe_backend_sample(
            backend_type,
            elapsed,
            bytes_transferred,
        );
    }
}

/// Creates at `dst` a symlink with the same target as `link`. An existing file or link at `dst`
/// is replaced only with explicit overwrite authorization; a directory is never removed.
fn recreate_symlink(link: &Path, dst: &Path, overwrite: bool) -> std::io::Result<()> {
    let target = std::fs::read_link(link)?;
    recreate_symlink_with(
        dst,
        overwrite,
        |destination| {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, destination)
            }
            #[cfg(windows)]
            {
                // Windows needs to know the kind; creating links needs Developer Mode or elevation.
                if std::fs::metadata(link).is_ok_and(|metadata| metadata.is_dir()) {
                    std::os::windows::fs::symlink_dir(&target, destination)
                } else {
                    std::os::windows::fs::symlink_file(&target, destination)
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = (&target, destination);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "symlinks are unsupported on this platform",
                ))
            }
        },
        |staged, destination| std::fs::rename(staged, destination),
    )
}

/// `create` must atomically create a new link or leave its path untouched on error, just
/// like the platform symlink APIs. In particular, AlreadyExists never grants ownership.
fn recreate_symlink_with(
    dst: &Path,
    overwrite: bool,
    create: impl Fn(&Path) -> std::io::Result<()>,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if overwrite {
        match std::fs::symlink_metadata(dst) {
            Ok(existing) if existing.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "a directory already exists at the destination",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let parent = dst
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Without explicit Overwrite, creation itself atomically rejects any occupied entry.
    if !overwrite {
        return create(dst);
    }

    static NEXT_LINK: AtomicU64 = AtomicU64::new(0);
    let staged = loop {
        let candidate = parent.join(format!(
            ".iris-link-{}-{}",
            std::process::id(),
            NEXT_LINK.fetch_add(1, Ordering::Relaxed)
        ));
        match create(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    // Same-filesystem replace-rename: Unix rename / Windows MoveFileExW with
    // REPLACE_EXISTING (via std). If Windows refuses replacement (e.g. a sharing lock
    // or directory link), fail closed, never unlink or move the original aside. This
    // avoids a fallible backup/restore window altogether. A directory racing with
    // our earlier check also cannot be replaced by a non-directory link on Unix.
    match replace(&staged, dst) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Only this successfully created entry belongs to us; never remove a collision.
            remove_symlink_sync(&staged)?;
            // A conflicting entry must not turn a failed commit into target-copy fallback.
            if std::fs::symlink_metadata(dst).is_ok() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    error,
                ))
            } else {
                Err(error)
            }
        }
    }
}

fn remove_symlink_sync(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if cfg!(windows) => std::fs::remove_dir(path).map_err(|_| error),
        result => result,
    }
}

/// Removes the link, never what it points to (Windows directory links need `remove_dir`).
async fn remove_symlink(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if cfg!(windows) => tokio::fs::remove_dir(path).await.map_err(|_| error),
        result => result,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use iris_core_domain::types::{
        capability::CapabilitySet,
        list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
        operation::{OperationKind, OperationTicket, TicketId},
        read_handle::ReadHandle,
        session::BackendSession,
    };

    // Seed receipts using the former copy/Trash path without bypassing admission in
    // production. Retry tests feed the resulting receipts through normal dispatch.
    pub(crate) async fn seed_legacy_drive_move(
        runtime: &AppRuntime,
        item: PendingFileItem,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        let source = runtime.resolve_backend(Path::new(&item.source.display_path));
        let destination = Path::new(&item.destination_path);
        let target = runtime.resolve_backend(destination);
        let evidence = DestinationWriteEvidence::default();
        let overwrites = Mutex::default();
        let (progress_tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let context = TransferExecutionContext {
            job_id: &JobId(0),
            task_index: 0,
            record_chunk_state: false,
            is_move: true,
            retained_move: false,
            drive_target: None,
            drive_move_retry: None,
            overwrites: &overwrites,
            created_drive_objects: None,
            drive_move_sources: None,
            drive_copy_source: None,
            progress_tx: &progress_tx,
            control: &TransferControl::default(),
            evidence: &evidence,
            guidance: &runtime.backend_error_guidance(),
        };
        let result = runtime
            .transfer_drive_copy_delete(
                &context,
                &item.source,
                destination,
                (&source, &target),
                ConflictResolution::Fail,
            )
            .await
            .map_err(|error| evidence.failure(error));
        (
            result,
            overwrites.into_inner().expect("Drive move receipts"),
        )
    }

    static CANCEL_ON_WRITE: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();

    /// Marks a job whose next completed destination write must be reported as canceled. The
    /// write itself is performed by the real transfer; only the observed cancellation is
    /// injected, so completion and journal handling are exercised unchanged.
    pub(crate) fn cancel_after_destination_write(
        job_id: &JobId,
        result: Result<TransferResult, String>,
    ) -> Result<TransferResult, String> {
        let cancel = CANCEL_ON_WRITE
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .remove(&job_id.0);
        if cancel && result.is_ok() {
            Err("transfer canceled".to_string())
        } else {
            result
        }
    }

    pub(crate) fn install_cancel_after_destination_write(job_id: &JobId) {
        CANCEL_ON_WRITE
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(job_id.0);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum AdmissionStage {
        BeforeRegistration,
        Preflight,
        AfterDestinationResolution,
        BeforeDirectoryChild,
        BeforeDriveMoveCleanup,
        BeforeDriveFolderRollbackTrash,
    }

    pub(crate) struct AdmissionHook {
        stage: AdmissionStage,
        pub(crate) entered: tokio::sync::Notify,
        pub(crate) release: tokio::sync::Notify,
    }

    static ADMISSION_HOOKS: OnceLock<Mutex<HashMap<u64, Arc<AdmissionHook>>>> = OnceLock::new();

    impl AdmissionHook {
        fn install(job_id: &JobId, stage: AdmissionStage) -> Arc<Self> {
            let hook = Arc::new(Self {
                stage,
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            ADMISSION_HOOKS
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(job_id.0, Arc::clone(&hook));
            hook
        }
    }

    /// Pauses a transfer after destination resolution and write-evidence recording, before
    /// anything is installed. The caller waits for `entered`, cancels, then notifies `release`.
    pub(crate) fn install_post_resolution_pause(job_id: &JobId) -> Arc<AdmissionHook> {
        AdmissionHook::install(job_id, AdmissionStage::AfterDestinationResolution)
    }

    pub(crate) fn install_directory_child_pause(job_id: &JobId) -> Arc<AdmissionHook> {
        AdmissionHook::install(job_id, AdmissionStage::BeforeDirectoryChild)
    }

    pub(crate) fn install_drive_move_cleanup_pause(job_id: &JobId) -> Arc<AdmissionHook> {
        AdmissionHook::install(job_id, AdmissionStage::BeforeDriveMoveCleanup)
    }

    pub(crate) fn install_drive_folder_rollback_pause(job_id: &JobId) -> Arc<AdmissionHook> {
        AdmissionHook::install(job_id, AdmissionStage::BeforeDriveFolderRollbackTrash)
    }

    pub(crate) fn remove_pause_hook(job_id: &JobId) {
        ADMISSION_HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .remove(&job_id.0);
    }

    pub(super) async fn pause_admission(job_id: &JobId, stage: AdmissionStage) {
        let hook = {
            let mut hooks = ADMISSION_HOOKS
                .get_or_init(Default::default)
                .lock()
                .unwrap();
            if hooks.get(&job_id.0).is_some_and(|hook| hook.stage == stage) {
                hooks.remove(&job_id.0)
            } else {
                None
            }
        };
        if let Some(hook) = hook {
            hook.entered.notify_one();
            hook.release.notified().await;
        }
    }

    fn has_active_transfer(job_id: &JobId) -> bool {
        app_runtime()
            .active_transfers
            .lock()
            .unwrap()
            .contains_key(&job_id.0)
    }

    async fn assert_canceled_admission(stage: AdmissionStage, first_job_id: u64) {
        let runtime = app_runtime();
        for is_move in [false, true] {
            for existing_destination in [false, true] {
                let job_id =
                    JobId(first_job_id + u64::from(is_move) * 2 + u64::from(existing_destination));
                runtime
                    .job_manager
                    .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
                let temp = tempfile::tempdir().unwrap();
                let source = temp.path().join("source");
                let destination = temp.path().join("destination");
                std::fs::write(&source, b"source content").unwrap();
                if existing_destination {
                    std::fs::write(&destination, b"destination unchanged").unwrap();
                }
                // The later-item case already has an admitted item sharing the control.
                let admitted = (stage == AdmissionStage::Preflight)
                    .then(|| runtime.admit_transfer(&job_id).unwrap());
                let hook = AdmissionHook::install(&job_id, stage);
                let pending = tokio::spawn(Arc::clone(runtime).apply_pending_item(
                    job_id.clone(),
                    0,
                    PendingFileItem {
                        source: local_ref(&source),
                        destination_path: destination.to_str().unwrap().to_owned(),
                        installed_path: None,
                        undoable: true,
                    },
                    is_move,
                    ConflictResolution::Overwrite,
                    0,
                ));
                tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
                    .await
                    .unwrap();
                assert_eq!(has_active_transfer(&job_id), admitted.is_some());
                runtime.cancel_job(&job_id);
                if let Some(admitted) = &admitted {
                    assert!(admitted.control().cancel_token().is_cancelled());
                }
                hook.release.notify_one();
                let error = tokio::time::timeout(StdDuration::from_secs(10), pending)
                    .await
                    .unwrap()
                    .unwrap()
                    .expect_err("canceled admission must not transfer");
                assert_eq!(
                    error,
                    TransferFailure::Canceled(TransferWriteOutcome::NoWrite)
                );
                assert_eq!(
                    runtime.job_manager.get_state(&job_id),
                    Some(JobState::Canceled)
                );
                assert!(!has_active_transfer(&job_id));
                assert_eq!(
                    runtime.admit_transfer(&job_id).err().unwrap(),
                    "transfer canceled"
                );
                // An absent destination stays absent, and an overwrite target stays byte-exact:
                // neither a destination write nor a move's source deletion occurred.
                assert_eq!(std::fs::read(&source).unwrap(), b"source content");
                if existing_destination {
                    assert_eq!(
                        std::fs::read(&destination).unwrap(),
                        b"destination unchanged"
                    );
                } else {
                    assert!(!destination.exists());
                }
                assert_eq!(
                    std::fs::read_dir(temp.path()).unwrap().count(),
                    1 + usize::from(existing_destination)
                );
            }
        }
    }

    #[tokio::test]
    async fn cancel_before_first_transfer_registration_prevents_writes_and_source_deletion() {
        // Exercise the old preflight window where no control existed yet. Real preflight
        // now follows registration, so the hook holds admission immediately before it.
        assert_canceled_admission(AdmissionStage::BeforeRegistration, 9_100_000).await;
    }

    #[tokio::test]
    async fn cancel_during_transfer_preflight_prevents_control_resurrection_and_writes() {
        assert_canceled_admission(AdmissionStage::Preflight, 9_100_010).await;
    }

    #[tokio::test]
    async fn cancel_then_resume_rejects_a_stale_dispatched_item() {
        let runtime = app_runtime();
        let job_id = JobId(9_100_030);
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::write(&source, b"source content").unwrap();

        let hook = AdmissionHook::install(&job_id, AdmissionStage::BeforeRegistration);

        let dispatch = || {
            Arc::clone(runtime).apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem {
                    source: local_ref(&source),
                    destination_path: destination.to_str().unwrap().to_owned(),
                    installed_path: None,
                    undoable: true,
                },
                false,
                ConflictResolution::Overwrite,
                0,
            )
        };
        // Hold one dispatch immediately before admission and leave another unpolled.
        let stale = tokio::spawn(dispatch());
        let unpolled = dispatch();
        tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
            .await
            .unwrap();

        // Cancel then explicitly resume: a fresh lifecycle starts while the old dispatch
        // is still stalled before admission.
        runtime.cancel_job(&job_id);
        runtime.resume_job(&job_id);
        hook.release.notify_one();

        let result = tokio::time::timeout(StdDuration::from_secs(10), stale)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result
                .expect_err("stale dispatch must not transfer")
                .message(),
            STALE_TRANSFER_DISPATCH
        );
        assert_eq!(
            unpolled
                .await
                .expect_err("queued dispatch must not transfer")
                .message(),
            STALE_TRANSFER_DISPATCH
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"source content");
        assert!(!destination.exists());

        dispatch()
            .await
            .expect("post-resume dispatch must transfer");
        assert_eq!(std::fs::read(&destination).unwrap(), b"source content");
        runtime.cancel_job(&job_id);
    }

    #[tokio::test]
    async fn resume_after_preflight_admission_makes_stale_cancellation_benign() {
        let runtime = app_runtime();
        let job_id = JobId(9_100_040);
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::write(&source, b"source content").unwrap();

        let hook = AdmissionHook::install(&job_id, AdmissionStage::Preflight);
        let pending = tokio::spawn(Arc::clone(runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source: local_ref(&source),
                destination_path: destination.to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            },
            true,
            ConflictResolution::Overwrite,
            0,
        ));
        tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
            .await
            .unwrap();
        assert!(has_active_transfer(&job_id));
        runtime.cancel_job(&job_id);
        runtime.resume_job(&job_id);
        hook.release.notify_one();

        let error = tokio::time::timeout(StdDuration::from_secs(10), pending)
            .await
            .unwrap()
            .unwrap()
            .expect_err("stale admission must not transfer");
        assert_eq!(error.message(), STALE_TRANSFER_DISPATCH);
        assert_eq!(std::fs::read(&source).unwrap(), b"source content");
        assert!(!destination.exists());
        runtime.cancel_job(&job_id);
    }

    #[tokio::test]
    async fn transfer_admission_scopes_controls_and_preserves_pause_and_fresh_resume() {
        let runtime = app_runtime();
        let job_id = JobId(9_100_020);
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let first = runtime.admit_transfer(&job_id).unwrap();
        runtime.pause_job(&job_id);
        assert!(*first.control().pause_receiver().borrow());
        drop(first);
        assert!(!has_active_transfer(&job_id));
        let paused = runtime.admit_transfer(&job_id).unwrap();
        assert!(*paused.control().pause_receiver().borrow());
        let concurrent = runtime.admit_transfer(&job_id).unwrap();
        drop(paused);
        assert!(has_active_transfer(&job_id));
        runtime.resume_job(&job_id);
        assert!(!*concurrent.control().pause_receiver().borrow());
        runtime.cancel_job(&job_id);
        assert!(concurrent.control().cancel_token().is_cancelled());
        runtime.pause_job(&job_id);
        runtime.fail_job(&job_id);
        runtime.complete_job(&job_id);
        assert_eq!(
            runtime.job_manager.get_state(&job_id),
            Some(JobState::Canceled)
        );
        for state in [JobState::Running, JobState::WaitingRemote] {
            assert_eq!(
                runtime
                    .set_transfer_job_state(&job_id, concurrent.control(), state)
                    .unwrap_err(),
                "transfer canceled"
            );
        }
        runtime.resume_job(&job_id);
        let fresh = runtime.admit_transfer(&job_id).unwrap();
        assert!(!fresh.control().cancel_token().is_cancelled());
        assert!(concurrent.control().cancel_token().is_cancelled());
        drop(concurrent);
        assert!(has_active_transfer(&job_id));
        drop(fresh);
        assert!(!has_active_transfer(&job_id));

        let temp = tempfile::tempdir().unwrap();
        let error = Arc::clone(runtime)
            .apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem {
                    source: local_ref(temp.path()),
                    destination_path: temp.path().join("child").to_str().unwrap().to_owned(),
                    installed_path: None,
                    undoable: true,
                },
                true,
                ConflictResolution::Overwrite,
                0,
            )
            .await
            .unwrap_err();
        assert!(error
            .message()
            .contains("into itself or one of its descendants"));
        assert!(!has_active_transfer(&job_id));
    }

    #[tokio::test]
    async fn ordinary_server_side_copy_cancellation_stops_after_delayed_part() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("s3:synthetic-copy".into());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let copy_state = Arc::new(SyntheticCopyState {
            release_part: std::sync::Mutex::new(Some(release_rx)),
            ..SyntheticCopyState::default()
        });
        let adapter = Arc::new(SyntheticSource {
            can_server_side_copy: true,
            copy_state: Some(Arc::clone(&copy_state)),
            ..SyntheticSource::default()
        });
        let location = runtime.register_remote_backend(
            backend_id.clone(),
            "Synthetic S3 copy".into(),
            StableId("root".into()),
            VolumeKind::OtherNetwork,
            adapter.clone(),
        );
        let source = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id,
                stable_id: StableId("source.bin".into()),
            },
            parent_stable_id: None,
            display_path: Path::new(&location.path)
                .join("source.bin")
                .to_string_lossy()
                .into_owned(),
        };
        let destination_path = Path::new(&location.path)
            .join("destination.bin")
            .to_string_lossy()
            .into_owned();
        let job_id = JobId(9_100_060);
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);

        let pending = tokio::spawn(Arc::clone(&runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path,
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        ));
        tokio::time::timeout(
            StdDuration::from_secs(10),
            copy_state.part_started.notified(),
        )
        .await
        .unwrap();
        assert_eq!(
            copy_state
                .part_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        runtime.cancel_job(&job_id);
        release_tx.send(()).expect("delayed part must settle");
        let failure = tokio::time::timeout(StdDuration::from_secs(10), pending)
            .await
            .unwrap()
            .unwrap()
            .expect_err("canceled server copy must not complete");
        assert!(matches!(
            failure,
            TransferFailure::Canceled(TransferWriteOutcome::MayHaveWritten)
        ));
        assert_eq!(
            copy_state
                .later_parts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            copy_state
                .completions
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            copy_state.aborts.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(adapter.deleted.lock().unwrap().is_empty());
        runtime.cancel_job(&job_id);
    }

    fn local_ref(path: &Path) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("local".to_string()),
                stable_id: StableId(path.to_string_lossy().into_owned()),
            },
            parent_stable_id: None,
            display_path: path.to_string_lossy().into_owned(),
        }
    }

    const READ_ONLY_BYTES: &[u8] = b"\x00\xff\x80\x01";

    #[derive(Default)]
    struct SyntheticCopyState {
        part_started: tokio::sync::Notify,
        release_part: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        part_requests: std::sync::atomic::AtomicUsize,
        later_parts: std::sync::atomic::AtomicUsize,
        completions: std::sync::atomic::AtomicUsize,
        aborts: std::sync::atomic::AtomicUsize,
    }

    #[derive(Default)]
    struct SyntheticSource {
        deleted: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
        stat_calls: Arc<std::sync::atomic::AtomicUsize>,
        read_calls: Arc<std::sync::atomic::AtomicUsize>,
        unknown_metadata: bool,
        sftp_unknown_directory_link: bool,
        sftp_copy_tree: bool,
        can_permanently_delete: bool,
        can_pin_move_source: bool,
        can_server_side_copy: bool,
        copy_state: Option<Arc<SyntheticCopyState>>,
        has_version: std::sync::atomic::AtomicBool,
        pinned_reads: std::sync::atomic::AtomicUsize,
    }

    impl SyntheticSource {
        fn with_permanent_delete() -> Self {
            Self {
                can_permanently_delete: true,
                ..Self::default()
            }
        }

        fn listed_entry(
            dir: &ObjectRef,
            stable_id: &str,
            display_path: &str,
            name: &str,
            is_dir: bool,
        ) -> ListedEntry {
            ListedEntry::NameOnly(EntryNameOnly {
                object_ref: ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: dir.key.backend_id.clone(),
                        stable_id: StableId(stable_id.into()),
                    },
                    parent_stable_id: Some(dir.key.stable_id.clone()),
                    display_path: display_path.into(),
                },
                name: name.into(),
                is_dir,
                is_type_known: true,
                is_symlink: false,
                is_inaccessible: false,
            })
        }
    }

    #[async_trait::async_trait]
    impl BackendAdapter for SyntheticSource {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            unreachable!("synthetic backend is registered directly")
        }

        async fn list_names(
            &self,
            dir: &ObjectRef,
            _: Option<ListCursor>,
        ) -> Result<ListPage, BackendError> {
            if self.sftp_unknown_directory_link {
                match dir.key.stable_id.0.as_str() {
                    "sftp-root" => {
                        let mut listed = Self::listed_entry(
                            dir,
                            "sftp-root/link-to-root",
                            "sftp-root/link-to-root",
                            "link-to-root",
                            true,
                        );
                        let ListedEntry::NameOnly(entry) = &mut listed else {
                            unreachable!()
                        };
                        entry.is_type_known = false;
                        return Ok(ListPage {
                            entries: vec![listed],
                            next_cursor: None,
                        });
                    }
                    "sftp-root/link-to-root" => {
                        return Err(BackendError::Internal(Box::new(std::io::Error::other(
                            "synthetic directory link was traversed",
                        ))));
                    }
                    _ => {}
                }
            }
            if self.sftp_copy_tree {
                let child_path = |name: &str| {
                    Path::new(&dir.display_path)
                        .join(name)
                        .to_string_lossy()
                        .into_owned()
                };
                let entries = match dir.key.stable_id.0.as_str() {
                    "sftp-root" => vec![
                        Self::listed_entry(
                            dir,
                            "file",
                            &child_path("source.bin"),
                            "source.bin",
                            false,
                        ),
                        Self::listed_entry(
                            dir,
                            "folder:source",
                            &child_path("source-folder"),
                            "source-folder",
                            true,
                        ),
                    ],
                    "folder:source" => vec![Self::listed_entry(
                        dir,
                        "nested-file",
                        &child_path("nested.bin"),
                        "nested.bin",
                        false,
                    )],
                    _ => Vec::new(),
                };
                return Ok(ListPage {
                    entries,
                    next_cursor: None,
                });
            }
            let deleted = self.deleted.lock().unwrap();
            let entries = match dir.key.stable_id.0.as_str() {
                "smb-root" if !deleted.contains("photos") => {
                    vec![Self::listed_entry(dir, "photos", "photos", "photos", true)]
                }
                "photos"
                    if !deleted.contains("photos") && !deleted.contains("photos/nested.bin") =>
                {
                    vec![Self::listed_entry(
                        dir,
                        "photos/nested.bin",
                        "photos/nested.bin",
                        "nested.bin",
                        false,
                    )]
                }
                _ => Vec::new(),
            };
            Ok(ListPage {
                entries,
                next_cursor: None,
            })
        }

        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            self.stat_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.get_metadata(object, MetadataLevel::L1).await
        }

        async fn read(
            &self,
            source: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            assert!(range.is_none(), "the binary fixture fits a single read");
            self.read_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.can_pin_move_source {
                assert!(source
                    .context
                    .as_ref()
                    .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
                self.pinned_reads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(ReadHandle {
                stream: Box::pin(READ_ONLY_BYTES),
                content_length: Some(READ_ONLY_BYTES.len() as u64),
                content_range: None,
            })
        }

        async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
            assert!(self.can_pin_move_source);
            if !self.has_version.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(BackendError::Unsupported {
                    operation: "missing test version",
                });
            }
            Ok(ObjectRef {
                context: Some(iris_core_domain::types::object::ObjectContext::new(
                    PinnedTestRevision,
                )),
                ..source.clone()
            })
        }

        async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
            assert!(source
                .context
                .as_ref()
                .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
            assert_eq!(
                self.pinned_reads.load(std::sync::atomic::Ordering::Relaxed),
                2,
                "verify the pinned bytes before deletion"
            );
            self.deleted
                .lock()
                .unwrap()
                .insert(source.key.stable_id.0.clone());
            Ok(())
        }

        async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
            assert!(source
                .context
                .as_ref()
                .is_some_and(|context| context.downcast_ref::<PinnedTestRevision>().is_some()));
            Ok(())
        }

        async fn write_object(
            &self,
            _: &ObjectRef,
            _: Vec<u8>,
            _: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            unreachable!("fixture is only used as a source")
        }

        async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
            unreachable!("fixture is only used as a source")
        }

        async fn copy(
            &self,
            _: &ObjectRef,
            _: &ObjectRef,
            _: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            unreachable!("server-side copy must receive the job control")
        }

        async fn copy_with_control(
            &self,
            _: &ObjectRef,
            _: &ObjectRef,
            _: CopyOptions,
            control: Option<&dyn iris_core_domain::backend_adapter::CopyControl>,
        ) -> Result<OperationTicket, BackendError> {
            let state = self
                .copy_state
                .as_ref()
                .expect("synthetic controlled copy state");
            let control = control.expect("job copy control");
            control.check_cancelled()?;
            state
                .part_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            state.part_started.notify_one();
            let release = state
                .release_part
                .lock()
                .unwrap()
                .take()
                .expect("single delayed synthetic part");
            let _ = release.await;
            if let Err(error) = control.check_cancelled() {
                state
                    .aborts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(error);
            }
            state
                .later_parts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            control.check_cancelled()?;
            state
                .completions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn move_object(
            &self,
            _: &ObjectRef,
            _: &ObjectRef,
            _: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            unreachable!("fixture does not support rename")
        }

        async fn delete(
            &self,
            object: &ObjectRef,
            _: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            let stable_id = &object.key.stable_id.0;
            if matches!(stable_id.as_str(), "photos" | "photos/nested.bin") {
                self.deleted.lock().unwrap().insert(stable_id.clone());
                return Ok(OperationTicket {
                    id: TicketId(1),
                    kind: OperationKind::Delete,
                });
            }
            Err(BackendError::Unsupported {
                operation: "delete",
            })
        }

        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            let stable_id = object.key.stable_id.0.as_str();
            let is_dir = matches!(stable_id, "smb-root" | "photos" | "sftp-root")
                || (self.sftp_unknown_directory_link && stable_id == "sftp-root/link-to-root")
                || self.unknown_metadata
                || stable_id.starts_with("folder:");
            Ok(MetadataResult {
                level,
                is_dir,
                is_type_known: !self.unknown_metadata,
                size: (!is_dir).then_some(READ_ONLY_BYTES.len() as u64),
                mtime: None,
                ctime: None,
                content_type: None,
                etag: None,
            })
        }

        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            Ok(object.key.stable_id.clone())
        }

        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet {
                can_permanently_delete: self.can_permanently_delete,
                can_pin_move_source: self.can_pin_move_source,
                can_server_side_copy: self.can_server_side_copy,
                ..CapabilitySet::default()
            }
        }
    }

    #[tokio::test]
    async fn read_only_sftp_source_copies_out_but_refuses_moves() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("sftp:synthetic".into());
        let root = virtual_root_path(&backend_id);
        let root_stable_id = StableId("sftp-root".into());
        let adapter = Arc::new(SyntheticSource {
            sftp_copy_tree: true,
            ..SyntheticSource::default()
        });
        runtime
            .registry
            .lock()
            .unwrap()
            .register(backend_id.clone(), adapter.clone());
        runtime
            .registered_backends
            .lock()
            .unwrap()
            .push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id: backend_id.clone(),
                root_path: root.clone(),
                kind: VolumeKind::OtherNetwork,
                display_name: "Read-only SFTP test source".into(),
                root_stable_id: root_stable_id.clone(),
            });

        let snapshot_entries = [
            iris_catalog::repository::CachedDirectoryEntry {
                local_path_is_lossy: false,
                stable_id: "file".into(),
                display_path: root.join("source.bin").to_string_lossy().into_owned(),
                name: "source.bin".into(),
                is_dir: false,
                is_type_known: true,
                metadata_level: iris_core_domain::types::metadata::MetadataLevel::L1,
                size: Some(READ_ONLY_BYTES.len() as u64),
                mtime: None,
                ctime: None,
                is_symlink: false,
                symlink_target: None,
                is_inaccessible: false,
            },
            iris_catalog::repository::CachedDirectoryEntry {
                local_path_is_lossy: false,
                stable_id: "folder:source".into(),
                display_path: root.join("source-folder").to_string_lossy().into_owned(),
                name: "source-folder".into(),
                is_dir: true,
                is_type_known: true,
                metadata_level: iris_core_domain::types::metadata::MetadataLevel::L1,
                size: None,
                mtime: None,
                ctime: None,
                is_symlink: false,
                symlink_target: None,
                is_inaccessible: false,
            },
        ];
        {
            let mut catalog = runtime.catalog.lock().unwrap();
            let generation = catalog
                .begin_snapshot_generation(&backend_id.0, &root_stable_id.0)
                .expect("begin exact SFTP parent snapshot");
            catalog
                .append_snapshot_entries(
                    &backend_id.0,
                    &root_stable_id.0,
                    generation,
                    &snapshot_entries,
                )
                .expect("write exact SFTP parent snapshot");
            catalog
                .complete_snapshot_generation(&backend_id.0, &root_stable_id.0, generation)
                .expect("complete exact SFTP parent snapshot");
        }

        let apply = |job, name: &str, stable_id: &str, destination: &Path, is_move| {
            Arc::clone(&runtime).apply_pending_item(
                JobId(job),
                0,
                PendingFileItem {
                    source: ObjectRef {
                        key: ObjectKey {
                            backend_id: backend_id.clone(),
                            stable_id: StableId(stable_id.into()),
                        },
                        display_path: root.join(name).to_string_lossy().into_owned(),
                        parent_stable_id: Some(root_stable_id.clone()),
                        context: None,
                        local_path_is_lossy: false,
                    },
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                is_move,
                ConflictResolution::Overwrite,
                0,
            )
        };
        let cross_backend_move_unsupported = TransferFailure::Error(
            runtime
                .backend_error_guidance()
                .cross_backend_move_unsupported
                .clone(),
        );
        let file = temp.path().join("target.bin");
        let original = b"\x80\x00original\xfe";
        std::fs::write(&file, original).unwrap();
        let error = apply(1, "source.bin", "file", &file, true)
            .await
            .expect_err("source cannot be permanently deleted");
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(error, cross_backend_move_unsupported);

        let folder = temp.path().join("target-folder");
        let error = apply(2, "source-folder", "folder:source", &folder, true)
            .await
            .expect_err("source folder cannot be permanently deleted");
        assert!(!folder.exists());
        assert_eq!(error, cross_backend_move_unsupported);

        apply(3, "source.bin", "file", &file, false)
            .await
            .expect("copy does not require source deletion");
        assert_eq!(std::fs::read(&file).unwrap(), READ_ONLY_BYTES);

        let tree = temp.path().join("tree-copy");
        apply(4, "", "sftp-root", &tree, false)
            .await
            .expect("known SFTP directory trees copy out recursively");
        assert_eq!(
            std::fs::read(tree.join("source.bin")).unwrap(),
            READ_ONLY_BYTES
        );
        assert_eq!(
            std::fs::read(tree.join("source-folder/nested.bin")).unwrap(),
            READ_ONLY_BYTES
        );
        assert_eq!(
            adapter.read_calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "copy-out reads known files while refused Moves do not"
        );
    }

    struct PinnedTestRevision;

    #[tokio::test]
    async fn versioned_move_requires_pin_before_copy_and_verifies_before_exact_removal() {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("test-versioned".into());
        let root = virtual_root_path(&backend_id);
        let adapter = Arc::new(SyntheticSource {
            can_pin_move_source: true,
            ..SyntheticSource::default()
        });
        runtime
            .registry
            .lock()
            .unwrap()
            .register(backend_id.clone(), adapter.clone());
        runtime
            .registered_backends
            .lock()
            .unwrap()
            .push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id: backend_id.clone(),
                root_path: root.clone(),
                kind: VolumeKind::OtherNetwork,
                display_name: "Versioned fixture".into(),
                root_stable_id: StableId("root".into()),
            });
        let dest = temp.path().join("destination.bin");
        std::fs::write(&dest, b"original destination").unwrap();
        let apply = |job, name: &str, destination: &Path| {
            Arc::clone(&runtime).apply_pending_item(
                JobId(job),
                0,
                PendingFileItem {
                    source: ObjectRef {
                        key: ObjectKey {
                            backend_id: backend_id.clone(),
                            stable_id: StableId(name.into()),
                        },
                        display_path: root.join(name).to_string_lossy().into_owned(),
                        parent_stable_id: Some(StableId("root".into())),
                        context: None,
                        local_path_is_lossy: false,
                    },
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                true,
                ConflictResolution::Overwrite,
                0,
            )
        };
        assert!(apply(1, "source.bin", &dest).await.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original destination");
        assert!(adapter.deleted.lock().unwrap().is_empty());
        adapter.has_version.store(true, Ordering::Relaxed);
        let folder = temp.path().join("destination-folder");
        assert!(apply(2, "photos", &folder).await.is_err());
        assert!(!folder.exists());
        assert_eq!(adapter.pinned_reads.load(Ordering::Relaxed), 0);
        let outcome = apply(3, "source.bin", &dest).await.unwrap();
        assert!(outcome.applied);
        assert!(
            !outcome.undoable,
            "path-only Undo cannot restore a version deletion"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), READ_ONLY_BYTES);
        assert_eq!(
            *adapter.deleted.lock().unwrap(),
            ["source.bin".to_owned()].into()
        );
    }

    #[tokio::test]
    async fn smb_directory_copy_remains_available_but_untagged_move_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("smb:synthetic".into());
        let source = Arc::new(SyntheticSource::with_permanent_delete());
        let deleted = Arc::clone(&source.deleted);
        let stat_calls = Arc::clone(&source.stat_calls);
        let location = runtime.register_remote_backend(
            backend_id.clone(),
            "Synthetic SMB".into(),
            StableId("smb-root".into()),
            VolumeKind::OtherNetwork,
            source,
        );
        let guidance = runtime.backend_error_guidance();
        let entries = runtime
            .read_directory_entries(&location.path, true, None, &guidance)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        let photos = entries[0].object_ref.clone();
        assert_eq!(photos.key.stable_id.0, "photos");
        assert_eq!(photos.display_path.rsplit('/').next(), Some("photos"));

        // The exact parent listing is authoritative even though the entry's ID and path
        // contain no folder marker. A restored reference without that snapshot uses stat.
        stat_calls.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(runtime.is_directory_object(&photos).await.unwrap());
        assert_eq!(
            stat_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "listed SMB type should come from the exact parent snapshot"
        );
        let restored = ObjectRef {
            parent_stable_id: None,
            ..photos.clone()
        };
        assert!(runtime.is_directory_object(&restored).await.unwrap());
        assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let copied = temp.path().join("copied");
        Arc::clone(&runtime)
            .apply_pending_item(
                JobId(9_100_001),
                0,
                PendingFileItem {
                    source: photos.clone(),
                    destination_path: copied.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await
            .expect("SMB directory copy should recurse");
        assert_eq!(
            std::fs::read(copied.join("nested.bin")).unwrap(),
            READ_ONLY_BYTES
        );

        let moved = temp.path().join("moved");
        let error = Arc::clone(&runtime)
            .apply_pending_item(
                JobId(9_100_002),
                0,
                PendingFileItem {
                    source: photos,
                    destination_path: moved.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                true,
                ConflictResolution::Overwrite,
                0,
            )
            .await
            .expect_err("untagged SMB sources cannot be deleted safely after copy");
        assert_eq!(
            error,
            TransferFailure::Error(guidance.cross_backend_move_unsupported.clone())
        );
        assert!(
            !moved.exists(),
            "refused move must not copy the destination"
        );
        assert!(deleted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_sftp_directory_link_cannot_enter_copy_recursion() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("sftp:synthetic".into());
        let source = Arc::new(SyntheticSource {
            sftp_unknown_directory_link: true,
            ..SyntheticSource::default()
        });
        let stat_calls = Arc::clone(&source.stat_calls);
        let read_calls = Arc::clone(&source.read_calls);
        let location = runtime.register_remote_backend(
            backend_id,
            "Synthetic SFTP".into(),
            StableId("sftp-root".into()),
            VolumeKind::OtherNetwork,
            source,
        );
        let guidance = runtime.backend_error_guidance();
        let entries = runtime
            .read_directory_entries(&location.path, true, None, &guidance)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_dir);
        assert!(!entries[0].is_type_known);
        stat_calls.store(0, std::sync::atomic::Ordering::SeqCst);

        let destination = temp.path().join("copy");
        let error = Arc::clone(&runtime)
            .apply_pending_item(
                JobId(9_100_003),
                0,
                PendingFileItem {
                    source: entries[0].object_ref.clone(),
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await
            .expect_err("unknown SFTP type must not be copied or recursively traversed");
        assert!(error.message().contains("object type is unknown"));
        assert!(!destination.exists());
        assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(read_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unknown_metadata_is_not_classified_as_a_regular_file_or_directory() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("test-unknown-type".into());
        let source = Arc::new(SyntheticSource {
            unknown_metadata: true,
            ..SyntheticSource::default()
        });
        let stat_calls = Arc::clone(&source.stat_calls);
        let location = runtime.register_remote_backend(
            backend_id.clone(),
            "Unknown type fixture".into(),
            StableId("root".into()),
            VolumeKind::OtherNetwork,
            source,
        );
        let object = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id,
                stable_id: StableId("unknown".into()),
            },
            parent_stable_id: None,
            display_path: Path::new(&location.path)
                .join("unknown")
                .to_string_lossy()
                .into_owned(),
        };
        let error = runtime
            .is_directory_object(&object)
            .await
            .expect_err("unknown metadata cannot authorize file or directory transfers");
        assert!(error.contains("object type is unknown"));
        assert_eq!(stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn s3_root_and_common_prefix_classify_without_stat_or_parent_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("s3:synthetic".into());
        let source = Arc::new(SyntheticSource::default());
        let stat_calls = Arc::clone(&source.stat_calls);
        let location = runtime.register_remote_backend(
            backend_id.clone(),
            "Synthetic S3".into(),
            StableId("s3-root".into()),
            VolumeKind::OtherNetwork,
            source,
        );
        let root = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("s3-root".into()),
            },
            parent_stable_id: None,
            display_path: location.path.clone(),
        };
        let photos = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("photos/".into()),
            },
            parent_stable_id: Some(StableId("s3-root".into())),
            display_path: format!("{}/photos/", location.path.trim_end_matches('/')),
        };
        let file = ObjectRef {
            key: ObjectKey {
                stable_id: StableId("photo.jpg".into()),
                ..photos.key.clone()
            },
            parent_stable_id: Some(StableId("s3-root".into())),
            display_path: format!("{}/photo.jpg", location.path.trim_end_matches('/')),
            ..photos.clone()
        };
        assert!(runtime.is_directory_object(&root).await.unwrap());
        assert!(runtime.is_directory_object(&photos).await.unwrap());
        assert!(!runtime.is_directory_object(&file).await.unwrap());
        assert_eq!(
            stat_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "S3 roots and virtual prefixes must not issue HEAD requests"
        );
    }

    async fn assert_rejected_without_writes(source: &Path, destination: &Path) {
        // Neither conflict resolution nor moving may bypass the containment invariant.
        for is_move in [false, true] {
            for resolution in [
                ConflictResolution::Overwrite,
                ConflictResolution::Rename,
                ConflictResolution::Skip,
            ] {
                let error = Arc::clone(app_runtime())
                    .apply_pending_item(
                        JobId(9_000_002),
                        0,
                        PendingFileItem {
                            source: local_ref(source),
                            destination_path: destination.to_string_lossy().into_owned(),
                            installed_path: None,
                            undoable: true,
                        },
                        is_move,
                        resolution,
                        0,
                    )
                    .await
                    .expect_err("recursive directory transfer must be rejected");
                assert!(
                    error
                        .message()
                        .contains("into itself or one of its descendants"),
                    "{error}"
                );
                assert_eq!(std::fs::read_dir(source).unwrap().count(), 0);
            }
        }
    }

    #[tokio::test]
    async fn retained_move_without_proposal_fails_closed_without_writes() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_RETAINED_JOB: AtomicU64 = AtomicU64::new(9_700_100);
        let runtime = app_runtime();
        let job_id = JobId(NEXT_RETAINED_JOB.fetch_add(1, Ordering::Relaxed));
        runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"source content").unwrap();
        let expected = crate::i18n::tr("retained-move-expired");
        let (result, _) = std::sync::Arc::clone(runtime)
            .apply_pending_item_recording(
                job_id.clone(),
                0,
                (
                    PendingFileItem {
                        source: local_ref(&source),
                        destination_path: destination.to_str().unwrap().to_owned(),
                        installed_path: None,
                        undoable: true,
                    },
                    None,
                    None,
                ),
                true,
                true,
                ConflictResolution::Fail,
                0,
            )
            .await;
        let error = result.expect_err("retained Move without a live proposal must fail closed");
        assert!(
            error.message().contains(&expected),
            "expired proposal error, got: {error}"
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"source content");
        assert!(
            !destination.exists(),
            "no destination write for an expired retained Move"
        );
        runtime.cancel_job(&job_id);
    }

    #[tokio::test]
    async fn directory_paste_into_itself_is_rejected_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        assert_rejected_without_writes(&source, &source).await;
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn directory_paste_into_descendant_is_rejected_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        // Multiple absent components exercise nearest-existing-ancestor resolution.
        assert_rejected_without_writes(&source, &source.join("missing/copy")).await;
        assert!(!source.join("missing").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn directory_paste_via_symlink_alias_is_rejected_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&source).unwrap();
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        assert_rejected_without_writes(&source, &alias).await;
        assert_rejected_without_writes(&source, &alias.join("missing/copy")).await;
        assert!(!source.join("missing").exists());
    }

    #[tokio::test]
    async fn directory_copy_to_sibling_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        // A string prefix is not necessarily a path-component prefix.
        let destination = temp.path().join("source-copy");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file.txt"), b"content").unwrap();
        Arc::clone(app_runtime())
            .apply_pending_item(
                JobId(9_000_003),
                0,
                PendingFileItem {
                    source: local_ref(&source),
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                false,
                ConflictResolution::Fail,
                0,
            )
            .await
            .expect("sibling copy succeeds");
        assert_eq!(
            std::fs::read(destination.join("file.txt")).unwrap(),
            b"content"
        );
        assert!(source.join("file.txt").exists());
    }

    #[tokio::test]
    async fn directory_source_batch_declines_before_validation_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let sibling = temp.path().join("sibling");
        std::fs::create_dir(&source).unwrap();
        let items = [sibling.clone(), source.join("copy")].map(|destination| PendingFileItem {
            source: local_ref(&source),
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: true,
        });
        // The recursive destination would fail validation, but an aggregate batch cannot
        // own directory creation: it must be declined before validation or any transfer.
        let outcome = app_runtime()
            .try_rsync_batch(&items, false, &ConflictResolution::Overwrite)
            .await
            .expect("directory batch declined");
        assert!(outcome.is_none());
        assert!(!sibling.exists());
        assert_eq!(std::fs::read_dir(&source).unwrap().count(), 0);
    }

    fn runtime_with_rsync_mapping(root: &Path) -> Arc<AppRuntime> {
        let runtime = AppRuntime::initialize();
        runtime.set_remote_transport_mappings(vec![
            crate::remote_transport::RemoteTransportMapping {
                id: "test-rsync".into(),
                local_mount_path: root.to_string_lossy().into_owned(),
                host: "nas.local".into(),
                ssh_port: 22,
                ssh_username: "admin".into(),
                remote_base_path: "/volume1/data".into(),
                transport: crate::remote_transport::RemoteTransportKind::RsyncSsh,
                auth: crate::remote_transport::SshAuthKind::Agent,
                ssh_identity_file: String::new(),
                ssh_password: String::new(),
                enabled: true,
                auto_detected: false,
                notes: String::new(),
            },
        ]);
        runtime
    }

    #[tokio::test]
    async fn file_source_batch_still_reaches_preflight_validation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("photo.jpg");
        std::fs::write(&source, b"jpeg").unwrap();
        let mut source_ref = local_ref(&source);
        source_ref.local_path_is_lossy = true;
        let destination = temp.path().join("out").join("photo.jpg");
        let items = vec![PendingFileItem {
            source: source_ref,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: true,
        }];

        let error = runtime_with_rsync_mapping(destination.parent().expect("destination parent"))
            .try_rsync_batch(&items, false, &ConflictResolution::Overwrite)
            .await
            .expect_err("regular files keep the batch fast path");
        assert!(error.contains("losslessly"), "{error}");
        assert!(!destination.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn remote_directory_destination_uses_backend_and_path_components() {
        let runtime = app_runtime();
        // Use the runtime's virtual root spelling instead of requiring a live remote adapter.
        let root = virtual_root_path(&BackendId("s3:test".into()));
        let mut source = local_ref(&root.join("folder"));
        source.key.backend_id = BackendId("s3:test".into());
        for destination in [root.join("folder"), root.join("folder/child")] {
            assert!(runtime
                .ensure_directory_destination_outside_source(&source, &destination)
                .await
                .is_err());
        }
        for destination in [
            root.join("folder-copy"),
            virtual_root_path(&BackendId("s3:other".into())).join("folder/child"),
        ] {
            runtime
                .ensure_directory_destination_outside_source(&source, &destination)
                .await
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copying_a_folder_keeps_symlinks_and_does_not_follow_a_link_to_an_ancestor() {
        let source_root = tempfile::tempdir().expect("source tempdir");
        let destination_root = tempfile::tempdir().expect("destination tempdir");
        let prefix = source_root.path().join("prefix");
        std::fs::create_dir_all(prefix.join("drive_c")).expect("create tree");
        std::fs::write(prefix.join("drive_c/app.exe"), b"binary").expect("write file");
        std::fs::create_dir(prefix.join("dosdevices")).expect("create dosdevices");
        // Wine maps a drive letter to the file system root; following it copies the whole disk.
        std::os::unix::fs::symlink("/", prefix.join("dosdevices/z:")).expect("link to root");
        std::os::unix::fs::symlink("../drive_c", prefix.join("dosdevices/c:"))
            .expect("relative link");

        let destination = destination_root.path().join("prefix");
        tokio::time::timeout(
            Duration::from_secs(20),
            Arc::clone(app_runtime()).apply_pending_item(
                JobId(9_000_001),
                0,
                PendingFileItem {
                    source: local_ref(&prefix),
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: true,
                },
                false,
                ConflictResolution::Fail,
                0,
            ),
        )
        .await
        .expect("copy must not recurse through the root link")
        .expect("copy succeeds");

        assert_eq!(
            std::fs::read(destination.join("drive_c/app.exe")).expect("copied file"),
            b"binary"
        );
        assert_eq!(
            std::fs::read_link(destination.join("dosdevices/z:")).expect("root link"),
            Path::new("/")
        );
        assert_eq!(
            std::fs::read_link(destination.join("dosdevices/c:")).expect("relative link"),
            Path::new("../drive_c")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_destination_symlink_honors_copy_conflict_policies() {
        let runtime = app_runtime();
        for (index, resolution) in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
            ConflictResolution::Overwrite,
        ]
        .into_iter()
        .enumerate()
        {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("source");
            let destination = temp.path().join("copy.txt");
            let first_candidate = temp.path().join("copy (1).txt");
            let renamed = temp.path().join("copy (2).txt");
            std::fs::write(temp.path().join("payload"), b"source content").unwrap();
            std::os::unix::fs::symlink("payload", &source).unwrap();
            std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
            std::os::unix::fs::symlink("other-missing-target", &first_candidate).unwrap();

            // Read metadata still follows links and may cache a missing target. Neither
            // that negative cache nor a dangling Rename candidate may hide occupied entries.
            assert!(runtime
                .stat_path(
                    destination.to_str().unwrap(),
                    &runtime.backend_error_guidance()
                )
                .await
                .unwrap()
                .is_none());
            assert!(runtime
                .destination_entry_exists(&destination, &runtime.backend_error_guidance())
                .await
                .unwrap());
            assert!(!runtime
                .destination_entry_exists(&renamed, &runtime.backend_error_guidance())
                .await
                .unwrap());
            let sync = resolve_destination_path(&destination, &resolution);
            let asynchronous = runtime
                .resolve_destination_path_async(
                    &destination,
                    &resolution,
                    &runtime.backend_error_guidance(),
                )
                .await;
            if matches!(resolution, ConflictResolution::Fail) {
                assert!(sync.unwrap_err().contains("destination already exists"));
                assert!(asynchronous
                    .unwrap_err()
                    .contains("destination already exists"));
            } else {
                let expected = if matches!(resolution, ConflictResolution::Rename) {
                    &renamed
                } else {
                    &destination
                };
                assert_eq!(sync.unwrap(), *expected);
                assert_eq!(asynchronous.unwrap(), *expected);
            }

            let result = Arc::clone(runtime)
                .apply_pending_item(
                    JobId(9_000_010 + index as u64),
                    0,
                    PendingFileItem {
                        source: local_ref(&source),
                        destination_path: destination.to_string_lossy().into_owned(),
                        installed_path: None,
                        undoable: true,
                    },
                    false,
                    resolution.clone(),
                    0,
                )
                .await;
            if matches!(resolution, ConflictResolution::Fail) {
                assert!(result
                    .unwrap_err()
                    .message()
                    .contains("destination already exists"));
            } else {
                result.unwrap();
            }
            let expected_target = if matches!(resolution, ConflictResolution::Overwrite) {
                Path::new("payload")
            } else {
                Path::new("old-missing-target")
            };
            assert_eq!(std::fs::read_link(&destination).unwrap(), expected_target);
            assert_eq!(
                std::fs::read_link(&first_candidate).unwrap(),
                Path::new("other-missing-target")
            );
            if matches!(resolution, ConflictResolution::Rename) {
                assert_eq!(std::fs::read_link(&renamed).unwrap(), Path::new("payload"));
            } else {
                assert!(std::fs::symlink_metadata(&renamed).is_err());
            }
            assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("payload"));
            assert_eq!(std::fs::read(&source).unwrap(), b"source content");
            assert!(!temp.path().join("old-missing-target").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_recreation_rejects_conflicts_appearing_after_preflight() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::write(temp.path().join("payload"), b"content").unwrap();
        std::os::unix::fs::symlink("payload", &source).unwrap();
        std::os::unix::fs::symlink("missing", &destination).unwrap();
        for resolution in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
        ] {
            // Invoke the mutation branch directly, as if the entry appeared after resolution.
            assert!(app_runtime()
                .transfer_local_symlink(&local_ref(&source), &destination, false, &resolution)
                .await
                .is_err());
            assert_eq!(
                std::fs::read_link(&destination).unwrap(),
                Path::new("missing")
            );
            assert!(!temp.path().join("missing").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn destination_probe_errors_are_not_absence() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let parent = temp.path().join("loop");
        let destination = parent.join("destination");
        std::os::unix::fs::symlink("missing", &source).unwrap();
        // Unlike chmod-based denial, a looping parent reliably errors even as root.
        std::os::unix::fs::symlink("loop", &parent).unwrap();
        let probe_error = std::fs::symlink_metadata(&destination).unwrap_err();
        assert_ne!(probe_error.kind(), std::io::ErrorKind::NotFound);
        assert!(app_runtime()
            .destination_entry_exists(&destination, &app_runtime().backend_error_guidance())
            .await
            .is_err());
        for resolution in [
            ConflictResolution::Fail,
            ConflictResolution::Skip,
            ConflictResolution::Rename,
            ConflictResolution::Overwrite,
        ] {
            assert!(resolve_destination_path(&destination, &resolution).is_err());
            assert!(app_runtime()
                .resolve_destination_path_async(
                    &destination,
                    &resolution,
                    &app_runtime().backend_error_guidance()
                )
                .await
                .is_err());
            assert!(Arc::clone(app_runtime())
                .apply_pending_item(
                    JobId(9_000_020),
                    0,
                    PendingFileItem {
                        source: local_ref(&source),
                        destination_path: destination.to_string_lossy().into_owned(),
                        installed_path: None,
                        undoable: true,
                    },
                    false,
                    resolution,
                    0,
                )
                .await
                .is_err());
        }
        assert_eq!(std::fs::read_link(&parent).unwrap(), Path::new("loop"));
        assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("missing"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_creation_failure_preserves_existing_file_or_dangling_link() {
        for dangling in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let destination = temp.path().join("destination");
            if dangling {
                std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
            } else {
                std::fs::write(&destination, b"original bytes").unwrap();
            }
            let error = recreate_symlink_with(
                &destination,
                true,
                |staged| {
                    assert_ne!(staged, destination);
                    assert_eq!(staged.parent(), destination.parent());
                    // A missing parent forces a real creation error even when run as root.
                    std::os::unix::fs::symlink("new-target", staged.join("missing/link"))
                },
                |_, _| panic!("creation failed: must not commit"),
            )
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            if dangling {
                assert_eq!(
                    std::fs::read_link(&destination).unwrap(),
                    Path::new("old-missing-target")
                );
            } else {
                assert_eq!(std::fs::read(&destination).unwrap(), b"original bytes");
            }
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_commit_failure_preserves_destination_and_removes_staging() {
        for dangling in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let destination = temp.path().join("destination");
            if dangling {
                std::os::unix::fs::symlink("old-missing-target", &destination).unwrap();
            } else {
                std::fs::write(&destination, b"original bytes").unwrap();
            }
            let error = recreate_symlink_with(
                &destination,
                true,
                |staged| std::os::unix::fs::symlink("new-target", staged),
                |staged, dst| {
                    assert_eq!(dst, destination);
                    assert_eq!(std::fs::read_link(staged).unwrap(), Path::new("new-target"));
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected replace failure (e.g. Windows sharing lock)",
                    ))
                },
            )
            .unwrap_err();
            // Occupancy must stop the caller from falling back through the original entry.
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            if dangling {
                assert_eq!(
                    std::fs::read_link(&destination).unwrap(),
                    Path::new("old-missing-target")
                );
            } else {
                assert_eq!(std::fs::read(&destination).unwrap(), b"original bytes");
            }
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_commit_refuses_a_racing_directory_and_removes_staging() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        let error = recreate_symlink_with(
            &destination,
            true,
            |staged| {
                std::fs::create_dir(&destination).unwrap();
                std::fs::write(destination.join("keep"), b"original bytes").unwrap();
                std::os::unix::fs::symlink("new-target", staged)
            },
            |staged, dst| std::fs::rename(staged, dst),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(destination.join("keep")).unwrap(),
            b"original bytes"
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn recreating_a_symlink_replaces_a_file_but_never_a_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink("target.txt", &link).expect("create link");

        let over_file = temp.path().join("over-file");
        std::fs::write(&over_file, b"old").expect("write file");
        recreate_symlink(&link, &over_file, true).expect("replace file");
        assert_eq!(
            std::fs::read_link(&over_file).expect("read link"),
            Path::new("target.txt")
        );

        let over_dir = temp.path().join("over-dir");
        std::fs::create_dir(&over_dir).expect("create dir");
        assert!(recreate_symlink(&link, &over_dir, true).is_err());
        assert!(over_dir.is_dir());
    }
}
