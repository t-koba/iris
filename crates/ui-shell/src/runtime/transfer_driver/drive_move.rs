//! Drive Move source verification, cleanup and rollback.

use super::*;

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

impl AppRuntime {
    pub(super) async fn transfer_drive_move(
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
                install_receipt: None,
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
            install_receipt: None,
        })
    }

    pub(super) async fn transfer_drive_copy_delete(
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

    pub(super) async fn cleanup_drive_move_sources(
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

    pub(super) async fn remove_drive_move_source(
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

    pub(super) async fn rollback_drive_directory(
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
}
