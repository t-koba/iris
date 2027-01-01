//! Path and directory transfer execution.

use super::*;
use crate::undo::InstallReceipt;

impl AppRuntime {
    pub(super) fn transfer_path<'a>(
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

            let (final_dst, occupied) = match self
                .choose_destination(dst_path, &resolution, context.guidance)
                .await?
            {
                DestinationChoice::Skip => {
                    self.update_task_state(job_id, task_index, TaskState::Skipped, None);
                    return Ok(TransferItemOutcome::skipped());
                }
                DestinationChoice::Overwrite => (dst_path.to_path_buf(), true),
                DestinationChoice::Vacant(path) => (path, false),
            };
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
            let destination_kind = self.resolve_backend(&final_dst).kind;
            let local_destination = destination_kind == VolumeKind::Local
                || (cfg!(any(target_os = "linux", target_os = "macos"))
                    && is_move
                    && destination_kind == VolumeKind::Nfs);
            let local_overwrite_requested = !is_move
                && local_destination
                && matches!(&resolution, ConflictResolution::Overwrite);
            let local_copy_overwrite = local_overwrite_requested && occupied;
            if local_overwrite_requested && !local_copy_overwrite {
                // Overwrite may have been chosen for another item in the batch. For a new
                // destination, fail rather than replacing a file created after this check.
                resolution = ConflictResolution::Fail;
            }
            if let Some(expected) = context.replay_source {
                expected.validate(Path::new(&source.display_path))?;
            }
            let mut source_is_directory = remote_is_directory;
            // Check every local entry before any upload path, including Drive overwrite.
            if !self.is_virtual_display_path(&source.display_path) {
                let metadata = tokio::fs::symlink_metadata(&source.display_path)
                    .await
                    .map_err(|e| e.to_string())?;
                if metadata.is_symlink() {
                    if self.is_virtual_display_path(&final_dst.to_string_lossy())
                        || context.retained_move
                    {
                        return Err(context.guidance.link_unsupported.clone());
                    }
                    evidence.may_have_written();
                    #[cfg(test)]
                    tests::pause_admission(
                        job_id,
                        tests::AdmissionStage::AfterDestinationResolution,
                    )
                    .await;
                    wait_if_paused_or_canceled(control).await?;
                    self.transfer_local_symlink(source, &final_dst, is_move, &resolution)
                        .await
                        .map_err(|error| {
                            format!("{}: {error}", context.guidance.link_unsupported)
                        })?;
                    let install_receipt = if local_destination && !local_copy_overwrite {
                        InstallReceipt::local(&final_dst, true)
                    } else {
                        None
                    };
                    evidence.applied(installed_path.clone());
                    return Ok(TransferItemOutcome {
                        bytes_completed: 0,
                        applied: true,
                        installed_path,
                        undoable: (is_move && !local_destination) || install_receipt.is_some(),
                        exact_move: None,
                        install_receipt,
                    });
                }
                if redirecting_directory(Path::new(&source.display_path), &metadata) {
                    return Err(context.guidance.link_unsupported.clone());
                }
                source_is_directory = Some(metadata.is_dir());
            }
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
                                install_receipt: None,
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
                                install_receipt: None,
                            });
                        }
                    }
                }
            }
            // Past this point a directory, child or file may write to the
            // destination. A cancellation from here on is never proof of a no-write replay.
            evidence.may_have_written();
            #[cfg(test)]
            tests::pause_admission(job_id, tests::AdmissionStage::AfterDestinationResolution).await;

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
                .inspect(|result| {
                    evidence.applied(
                        result
                            .destination
                            .as_ref()
                            .filter(|_| !local_destination)
                            .map_or_else(
                                || installed_path.clone(),
                                |destination| {
                                    Some(self.absolute_display_path(
                                        &destination.key.backend_id,
                                        &destination.display_path,
                                    ))
                                },
                            ),
                    );
                });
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
                // Capture final timestamps after preservation but before reporting completion.
                let install_receipt = if local_destination && !local_copy_overwrite {
                    result.destination.as_ref().and_then(|installed| {
                        if is_move {
                            return InstallReceipt::moved(&final_dst, &installed.key.stable_id);
                        }
                        let receipt = InstallReceipt::local(&final_dst, false)?;
                        match &receipt {
                            InstallReceipt::Local { source, .. }
                                if source.id == installed.key.stable_id
                                    && source.size == result.bytes_transferred =>
                            {
                                Some(receipt)
                            }
                            _ => None,
                        }
                    })
                } else {
                    result.copy_undo_guard.map(InstallReceipt::Remote)
                };
                let undoable = !result.removed_pinned_source
                    && !local_copy_overwrite
                    && ((is_move && !local_destination) || install_receipt.is_some());
                TransferItemOutcome {
                    bytes_completed: result.bytes_transferred,
                    applied: true,
                    installed_path,
                    undoable,
                    exact_move: None,
                    install_receipt,
                }
            })
        })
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
            if let Some(expected) = context.replay_source {
                expected.validate(src_path)?;
            }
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
                let renamed = self
                    .rename_move(
                        &src_resolved,
                        &src_ref,
                        &dst_ref,
                        &source.display_path,
                        destination,
                        &resolution,
                    )
                    .await
                    .map_err(|error| relay_transfer_error(error, context.guidance))?;
                let install_receipt = renamed
                    .and_then(|object| InstallReceipt::moved(destination, &object.key.stable_id));
                return Ok(TransferItemOutcome {
                    bytes_completed: 0,
                    applied: true,
                    installed_path: None,
                    undoable: dst_resolved.kind != VolumeKind::Local || install_receipt.is_some(),
                    exact_move: None,
                    install_receipt,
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
            let children = self
                .list_directory_children(source, &src_resolved, Some(control))
                .await?;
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
            let new_journal = Mutex::default();
            let created_drive_objects = context.created_drive_objects.unwrap_or(&new_journal);
            // Children report from zero. Fold them into this folder's progress
            // without treating a child's size as the size of the whole tree.
            let (child_tx, mut child_rx) =
                watch::channel(ProgressInfo::single_file(0, None, false));
            let report = |bytes| {
                let _ = context
                    .progress_tx
                    .send(ProgressInfo::single_file(bytes, None, false));
            };
            let child_context = TransferExecutionContext {
                replay_source: None,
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
                drive_move_sources: move_sources,
                drive_copy_source,
                progress_tx: &child_tx,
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
            if let Some(object) = new_directory.as_ref().filter(|_| is_drive_destination) {
                created_drive_objects
                    .lock()
                    .expect("created Drive objects")
                    .push(CreatedDriveObject {
                        object: object.clone(),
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
                            child_rx.mark_unchanged();
                            let mut transfer = self.transfer_path(
                                &child_context,
                                TransferPathRequest {
                                    source: &child.object_ref,
                                    remote_is_directory,
                                    destination: &child_dst_string,
                                    is_move: false,
                                    resolution: resolution.clone(),
                                },
                            );
                            loop {
                                tokio::select! {
                                    result = &mut transfer => break result,
                                    Ok(()) = child_rx.changed() => {
                                        let bytes = child_rx.borrow_and_update().bytes_completed;
                                        report(total_bytes.saturating_add(bytes));
                                    }
                                }
                            }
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
                total_bytes = total_bytes.saturating_add(outcome.bytes_completed);
                report(total_bytes);
                all_children_applied &= outcome.applied;
            }

            // Creating the directory and its children stamped it with the current time.
            if let Some(mtime) = source_mtime {
                self.preserve_directory_mtime(destination, &dst_resolved, mtime)
                    .await;
            }

            if let Some(journal) = move_sources.filter(|_| all_children_applied) {
                let mut journal = journal.lock().expect("Drive Move sources");
                journal.directories.push(source.clone());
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
                            control,
                        )
                        .await?;
                    }
                    Ok(())
                })
                .await?;
                if all_children_applied {
                    // No revision token binds a recursively copied folder to its descendants.
                    let capabilities = src_resolved.adapter.capabilities();
                    if capabilities.can_conditional_trash {
                        return Err("Move cannot safely remove the source directory; source and copied destination were kept".into());
                    }
                    self.delete_object(
                        source,
                        !capabilities.can_permanently_delete,
                        context.guidance,
                    )
                    .await?;
                }
            }

            let undoable = is_move && created && all_children_applied && source_removed;
            let local_move = undoable && dst_resolved.kind == VolumeKind::Local;
            let install_receipt = new_directory
                .filter(|_| local_move)
                .and_then(|object| InstallReceipt::moved(destination, &object.key.stable_id));
            Ok(TransferItemOutcome {
                bytes_completed: total_bytes,
                // A partially skipped directory cannot be treated as a completed transfer.
                applied: all_children_applied,
                installed_path: None,
                // Copy Undo would delete the entire tree, including children added after
                // the copy. Root metadata cannot establish ownership of its descendants.
                // A completed Move can still be undone by moving the tree back to source.
                undoable: undoable && (!local_move || install_receipt.is_some()),
                exact_move: None,
                install_receipt,
            })
        })
    }
}
