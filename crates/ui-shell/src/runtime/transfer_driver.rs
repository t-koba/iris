use super::drive_transfer_move::{drive_adapter, DriveTransferMove};
use super::fileops_dispatch::drive_directory_transfer_error;
use super::jobs_bridge::ItemProgress;
use super::transfer_verify::{require_exact_drive_creation, verify_object_copy};
use super::*;
use iris_backends::google_drive::GoogleDriveAdapter;
use iris_backends::localfs::stable_id::get_stable_id_from_metadata;
use iris_backends::webdav::WebDavAdapter;
use iris_core_domain::types::metadata::is_strong_http_etag;
mod drive_move;
mod paths;
mod symlink;

use symlink::*;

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
            if control.cancel_token().is_cancelled() {
                self.runtime
                    .persist_job_state(&JobId(self.job_id), JobState::Canceled);
            }
        }
        // Release our reference before unlocking, so concurrent rejections cannot both
        // leave the registration thinking another item still owns it.
        drop(control);
    }
}

pub(super) struct TransferExecutionContext<'a> {
    replay_source: Option<&'a crate::undo::MoveSource>,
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

impl ResolvedBackend {
    pub(super) fn is_webdav(&self) -> bool {
        (self.adapter.as_ref() as &dyn std::any::Any).is::<WebDavAdapter>()
    }
}

impl AppRuntime {
    /// Preflight real directories before starting a transfer.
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

    /// A local link is an entry, never a request to transfer the target.
    async fn transfer_local_symlink(
        &self,
        source: &ObjectRef,
        destination: &Path,
        is_move: bool,
        resolution: &ConflictResolution,
    ) -> Result<(), String> {
        let src = Path::new(&source.display_path);
        if is_move {
            let from = self.resolve_backend(src);
            let to = self.resolve_backend(destination);
            // Rename the entry, not the target. Let rename report a cross-device
            // boundary instead of probing the filesystem of a followed link.
            if from.backend_id != to.backend_id {
                return Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices).to_string());
            }
            let src_ref = self.source_object_ref(source, &from)?;
            let dst_ref = self.object_ref_for_path(destination, &to)?;
            self.rename_move(
                &from,
                &src_ref,
                &dst_ref,
                &source.display_path,
                destination,
                resolution,
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(());
        }
        let (link, dst) = (src.to_path_buf(), destination.to_path_buf());
        let overwrite = matches!(resolution, ConflictResolution::Overwrite);
        tokio::task::spawn_blocking(move || recreate_symlink(&link, &dst, overwrite))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    #[cfg(test)]
    fn admit_transfer(&self, job_id: &JobId) -> Result<TransferAdmission<'_>, String> {
        self.admit_transfer_for(job_id, self.job_manager.cancel_generation(job_id))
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
        let cancel = control.cancel_token();
        let progress_forwarder = tokio::spawn(async move {
            while progress_rx.changed().await.is_ok() {
                let progress = progress_rx.borrow_and_update().clone();
                progress_runtime.update_active_job_progress(
                    &progress_job_id,
                    &progress_task_id,
                    &cancel,
                    base_bytes_completed,
                    ItemProgress::Transferring(progress),
                );
            }
        });

        let context = TransferExecutionContext {
            replay_source: item.replay_source.as_ref(),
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

        self.update_active_job_progress(
            &job_id,
            &task_id,
            &control.cancel_token(),
            base_bytes_completed,
            ItemProgress::Finished {
                committed: transfer_result
                    .as_ref()
                    .map_or(0, |outcome| outcome.bytes_completed),
            },
        );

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
        if let Some(expected) = context.replay_source {
            expected.validate(src_path)?;
        }

        let src_resolved = self.resolve_backend(src_path);
        let dst_resolved = self.resolve_backend(dst);
        let src_ref = self.source_object_ref(src, &src_resolved)?;
        let dst_ref = self.object_ref_for_path(dst, &dst_resolved)?;
        let same_backend = self.same_backend(src_path, &src_resolved, dst, &dst_resolved);
        let high_risk_path = is_high_risk_path(&src_resolved, &dst_resolved, src_path, dst);
        let started_at = std::time::Instant::now();
        let reconcile_move = || {
            self.reconcile_copy_delete_move(
                src_path,
                &src_resolved,
                &src_ref,
                dst,
                &dst_resolved,
                &dst_ref,
            );
        };
        // One-time retained Move: consume the pre-captured proposal with this job's
        // TransferControl/progress and Fail semantics. Ordinary copy-delete (with
        // reconcile) never retains; generic Move capabilities stay false. A
        // retained job without a live proposal fails closed before any write or
        // relay on all platforms; Retry routes to fresh consent.
        if is_move && context.retained_move {
            #[cfg(windows)]
            if let Some(proposal) = self.take_retained_move_proposal(context.job_id) {
                let result = match proposal {
                    RetainedProposal::Share(proposal) => {
                        let cancel = control.cancel_token();
                        proposal
                            .confirm(
                                |name| async {
                                    let alias = src_path.with_file_name(name);
                                    self.mapped_copy(
                                        context.job_id,
                                        &cancel,
                                        (&src_resolved, &alias),
                                        &dst_resolved,
                                        dst,
                                    )
                                    .await?
                                    .download
                                },
                                control,
                                progress_tx,
                            )
                            .await
                    }
                    RetainedProposal::Local(mut proposal) => {
                        if let Some(upload) = self
                            .retained_upload(
                                context.job_id,
                                control.cancel_token(),
                                src_path,
                                dst,
                                proposal.review().1,
                            )
                            .await
                        {
                            proposal.set_stage_transport(upload);
                        }
                        proposal.confirm(control, progress_tx).await
                    }
                };
                // Confirmation can fail after installation or an uncertain
                // retention rename. Neither cached endpoint is authoritative.
                reconcile_move();
                let result =
                    result.map_err(|error| relay_transfer_error(error, context.guidance))?;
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

        let concrete_fs = |backend: &ResolvedBackend| {
            (backend.adapter.as_ref() as &dyn std::any::Any).is::<LocalFsAdapter>()
        };
        // A valid one-sided SMB mapping substitutes SFTP for the mount data path;
        // otherwise all mounted local filesystems keep the verified filesystem relay.
        let mapped_smb_relay = !same_backend
            && concrete_fs(&src_resolved)
            && concrete_fs(&dst_resolved)
            && !self.is_virtual_display_path(&src.display_path)
            && !self.is_virtual_display_path(&dst.to_string_lossy())
            && self.has_mapped_smb_route(src_resolved.kind, src_path, dst_resolved.kind, dst);
        let filesystem_relay = !mapped_smb_relay
            && !same_backend
            && concrete_fs(&src_resolved)
            && concrete_fs(&dst_resolved)
            && matches!(
                src_resolved.kind,
                VolumeKind::Nfs | VolumeKind::Smb | VolumeKind::Local
            )
            && matches!(
                dst_resolved.kind,
                VolumeKind::Nfs | VolumeKind::Smb | VolumeKind::Local
            )
            && !self.is_virtual_display_path(&src.display_path)
            && !self.is_virtual_display_path(&dst.to_string_lossy());
        let transfer_relay = filesystem_relay || mapped_smb_relay;
        let verified_move =
            cfg!(any(target_os = "linux", target_os = "macos")) && is_move && transfer_relay;
        let mut server_side_move = false;
        if is_move && !verified_move {
            match context.require_move_method(&src_resolved, &dst_resolved, same_backend)? {
                MoveMethod::RenameMove => {
                    let renamed = self
                        .rename_move(
                            &src_resolved,
                            &src_ref,
                            &dst_ref,
                            &src.display_path,
                            dst,
                            &resolution,
                        )
                        .await
                        .map_err(|error| relay_transfer_error(error, context.guidance))?;
                    let mut result = self
                        .finish_server_side_transfer(
                            (dst, &dst_ref),
                            context,
                            &src_resolved,
                            &dst_resolved,
                            started_at,
                        )
                        .await?;
                    result.destination = renamed;
                    return Ok(result);
                }
                MoveMethod::ServerSideCopyThenDelete => server_side_move = true,
                MoveMethod::ClientRelayThenDelete => {}
            }
        } else if !is_move && drive_creations.is_none() {
            match select_copy_method(
                &src_resolved.adapter.capabilities(),
                &dst_resolved.adapter.capabilities(),
                same_backend,
            ) {
                CopyMethod::CloneCopy | CopyMethod::ServerSideCopy => {
                    let copied = src_resolved
                        .adapter
                        .copy_with_undo_guard(
                            &src_ref,
                            &dst_ref,
                            CopyOptions {
                                on_conflict: resolution,
                            },
                            Some(Arc::new(control.clone())),
                        )
                        .await
                        .map_err(|error| relay_transfer_error(error, context.guidance))?;
                    let exact_destination_path = copied
                        .destination
                        .as_ref()
                        .filter(|_| dst_resolved.kind != VolumeKind::Local)
                        .map(|destination| {
                            PathBuf::from(self.absolute_display_path(
                                &destination.key.backend_id,
                                &destination.display_path,
                            ))
                        });
                    let (installed_path, installed_ref) = match (
                        exact_destination_path.as_deref(),
                        copied.destination.as_ref(),
                    ) {
                        (Some(path), Some(destination)) => (path, destination),
                        _ => (dst, &dst_ref),
                    };
                    let mut result = self
                        .finish_server_side_transfer(
                            (installed_path, installed_ref),
                            context,
                            &src_resolved,
                            &dst_resolved,
                            started_at,
                        )
                        .await?;
                    result.destination = copied.destination.or(result.destination);
                    result.copy_undo_guard = copied.undo_guard;
                    return Ok(result);
                }
                CopyMethod::ClientRelayCopy => {}
            }
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let verification = if verified_move {
            use iris_backends::localfs::verified_move::VerifiedMove;
            let cancel = control.cancel_token();
            let root = src_resolved.root_path.clone();
            let selected = src_ref.clone();
            let guard =
                tokio::task::spawn_blocking(move || VerifiedMove::open(&root, &selected, cancel))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            if let Some(expected) = context.replay_source {
                if !matches!(crate::undo::InstallReceipt::from_metadata(src_path,guard.metadata()),
                    Some(crate::undo::InstallReceipt::Local {source,..}) if &source == expected)
                {
                    return Err(format!(
                        "{} changed since the operation",
                        src_path.display()
                    ));
                }
            }
            Some(Arc::new(guard))
        } else {
            None
        };
        // Only verified filesystem moves can bind an SSH stream to the held source.
        let mapped = if transfer_relay && (!is_move || verified_move) {
            let cancel = control.cancel_token();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("transfer canceled".into()),
                handle = self.mapped_copy(context.job_id, &cancel, (&src_resolved, src_path),
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    verification.as_ref(), &dst_resolved, dst) => handle,
            }
        } else {
            None
        };
        let result = if is_move && !verified_move {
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
        } else if mapped.is_some() || verified_move {
            let (download, upload, modified) = match mapped {
                Some(route) => (route.download, route.upload, Some(route.modified)),
                None => (None, None, None),
            };
            #[cfg(all(test, target_os = "linux"))]
            let is_download = download.is_some();
            let handle = match download {
                Some(handle) => handle,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                None if verification.is_some() => {
                    let guard = verification.as_ref().expect("verified move").clone();
                    tokio::task::spawn_blocking(move || guard.read())
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| e.to_string())?
                }
                None => src_resolved
                    .adapter
                    .read(&src_ref, None)
                    .await
                    .map_err(|e| relay_transfer_error(e, context.guidance))?,
            };
            #[cfg(all(test, target_os = "linux"))]
            let handle = if upload.is_none() {
                use super::remote_shortcuts::tests::{observe_eof, Route};
                observe_eof(
                    if is_download {
                        Route::Download
                    } else {
                        Route::Mount
                    },
                    handle,
                )
            } else {
                handle
            };
            let root = dst_resolved.root_path.clone();
            let id = dst_resolved.backend_id.clone();
            let kind = dst_resolved.kind;
            let mut writer = if matches!(kind, VolumeKind::Nfs | VolumeKind::Smb) {
                LocalFsAdapter::network_mount(root, id)
            } else {
                tokio::task::spawn_blocking(move || LocalFsAdapter::new(root, id))
                    .await
                    .map_err(|e| e.to_string())?
            };
            if let Some(upload) = upload {
                writer = writer.with_stage_transport(upload);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(guard) = &verification {
                writer = writer.with_move_verification(guard.clone());
            }
            iris_transfer::executor::client_relay_copy_from_handle(
                handle,
                modified.filter(|_| !verified_move),
                &writer,
                &dst_ref,
                progress_tx,
                if verified_move {
                    ConflictResolution::Fail
                } else {
                    relay_conflict
                },
                Some(control),
            )
            .await
        } else {
            let copy = client_relay_copy(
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
            );
            #[cfg(all(test, target_os = "linux"))]
            let copy = super::remote_shortcuts::tests::observe_mount_copy(copy, progress_tx);
            copy.await
        };
        let result = result
            .map_err(|error| relay_transfer_error(error, context.guidance))
            .inspect_err(|_| {
                // An error is not proof that the upload left nothing behind. Drop the
                // cached destination and its parent listing before another attempt.
                self.invalidate_transfer_path(dst, &dst_resolved, &dst_ref);
            })?;

        if is_move && !verified_move {
            reconcile_move();
        } else if verified_move || result.destination.is_some() || drive_creations.is_some() {
            // A verified relay has installed the file, but may still pause
            // or stop before touching the source.
            self.invalidate_transfer_path(dst, &dst_resolved, &dst_ref);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let result = if let Some(guard) = verification {
            let mut result = result;
            let destination = result
                .destination
                .as_mut()
                .ok_or("missing installed file")?;
            let guard = Arc::try_unwrap(guard).map_err(|_| "move verification still active")?;
            let path = dst.to_owned();
            wait_if_paused_or_canceled(control).await?;
            let removal = tokio::task::spawn_blocking(move || guard.finish(&path)).await;
            self.invalidate_transfer_path(src_path, &src_resolved, &src_ref);
            destination.key.stable_id = removal
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("File copied; could not confirm source removal: {e}"))?;
            result
        } else {
            result
        };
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
    ) -> Result<Option<ObjectRef>, BackendError> {
        // Local rename preserves the source ID. A path-based ObjectRef may not have it.
        let renamed = if src_resolved.kind == VolumeKind::Local {
            let path = Path::new(src_display_path);
            tokio::fs::symlink_metadata(path)
                .await
                .ok()
                .and_then(|meta| {
                    let mut object = dst_ref.clone();
                    object.key.stable_id =
                        iris_backends::localfs::stable_id::get_stable_id_from_metadata(path, &meta)
                            .ok()?;
                    Some(object)
                })
        } else {
            None
        };
        src_resolved
            .adapter
            .move_object(
                src_ref,
                dst_ref,
                MoveOptions {
                    on_conflict: resolution.clone(),
                },
            )
            .await?;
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
        Ok(renamed)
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
        // Conflict preflight can cache the destination as missing. After a successful
        // install that would report zero bytes and invalidate a nonempty Copy receipt.
        let display_path = dst.to_string_lossy();
        self.clear_negative_path(&dst_resolved.backend_id, &display_path);
        let total_bytes = if dst_resolved.is_webdav() {
            // MOVE invalidates the parent listing.
            // The WebDAV operation already used this exact path-addressed destination.
            dst_resolved
                .adapter
                .stat(dst_ref)
                .await
                .map_err(|error| context.guidance.format_backend(error))?
                .size
        } else {
            self.stat_path(&display_path, context.guidance)
                .await?
                .and_then(|meta| meta.size)
        }
        .unwrap_or(0);
        record_transfer_sample(src_resolved, dst_resolved, total_bytes, started_at);
        Ok(iris_transfer::executor::finish_file(
            context.progress_tx,
            total_bytes,
            None,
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

#[cfg(test)]
pub(crate) mod tests;
