use super::*;

impl AppRuntime {
    pub(super) async fn replay_drive_move_undo(
        &self,
        item: &UndoItem,
        overwrite: &DriveOverwrite,
    ) -> Result<(), String> {
        let target = &overwrite.0.target;
        let dst = self.resolve_backend(&item.destination_path);
        if dst.backend_id != target.key.backend_id {
            return Err("The exact Drive target backend is unavailable".into());
        }
        let reservation = self.drive_overwrites.reserve(target)?;
        let saved = reservation.saved();
        if saved.as_ref().is_some_and(|saved| {
            !saved.overwrite.is_move() || !saved.undo || saved.overwrite != *overwrite
        }) {
            return Err(recovery_error(
                "A different Drive write still needs reconciliation",
            ));
        }
        // Check the destination before recreating a deleted source. A concurrent
        // destination edit must not cause even the source endpoint to be changed.
        let already_restored = saved.is_some();
        match compare(
            dst.adapter.as_ref(),
            target,
            &overwrite.0.after,
            already_restored.then_some(&overwrite.0.before),
            None,
        )
        .await?
        {
            Match::Expected => {}
            Match::Replacement if already_restored => {}
            Match::Replacement | Match::Neither => {
                return Err(
                    "Drive move destination no longer matches the captured snapshot".into(),
                );
            }
        }
        self.recreate_drive_move_source(item, overwrite).await?;
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = reservation
            .apply(
                dst.adapter.as_ref(),
                overwrite,
                true,
                None,
                None,
                ApplyContext {
                    progress: &progress,
                    control: None,
                    evidence: None,
                },
            )
            .await;
        if let Err(error) = result {
            self.invalidate_transfer_path(&item.destination_path, &dst, target);
            return Err(error);
        }
        self.reconcile_remote_mutation(&dst, target, Some(target), true);
        lock(&self.drive_overwrites.recovery).remove(&reservation.key);
        Ok(())
    }

    pub(super) async fn replay_drive_move_redo(
        &self,
        item: &UndoItem,
        overwrite: &DriveOverwrite,
    ) -> Result<(), String> {
        let target = &overwrite.0.target;
        let dst = self.resolve_backend(&item.destination_path);
        if dst.backend_id != target.key.backend_id {
            return Err("The exact Drive target backend is unavailable".into());
        }
        let reservation = self.drive_overwrites.reserve(target)?;
        let saved = reservation.saved();
        if saved.as_ref().is_some_and(|saved| {
            !saved.overwrite.is_move() || saved.undo || saved.overwrite != *overwrite
        }) {
            return Err(recovery_error(
                "A different Drive write still needs reconciliation",
            ));
        }
        let source_path = Path::new(&item.source_path);
        let src = self.resolve_backend(source_path);
        let recreated = lock(&overwrite.0.recreated_source).clone();
        let (expected_source, source_etag) = match &recreated {
            Some(source) => (&source.object, source.etag.as_deref()),
            None => (&overwrite.0.source, overwrite.source_etag()),
        };
        if src.backend_id != expected_source.key.backend_id {
            return Err("The Drive move source backend is unavailable".into());
        }
        let guidance = self.backend_error_guidance();
        if !self
            .destination_entry_exists(source_path, &guidance)
            .await?
        {
            // A failed/ambiguous prior Redo may have deleted the source before
            // losing its acknowledgement. A missing path alone does not prove
            // that an ID-addressed source was deleted rather than moved elsewhere.
            if saved.is_some() {
                match src.adapter.stat(expected_source).await {
                    Err(error) if is_not_found(&error) => {}
                    Ok(_) => {
                        return Err(recovery_error(
                            "Drive move source identity still exists outside its original path",
                        ));
                    }
                    Err(error) => return Err(recovery_error(&error.to_string())),
                }
                match compare(dst.adapter.as_ref(), target, &overwrite.0.after, None, None).await? {
                    Match::Expected => {
                        lock(&self.drive_overwrites.recovery).remove(&reservation.key);
                        self.reconcile_copy_delete_move(
                            source_path,
                            &src,
                            expected_source,
                            &item.destination_path,
                            &dst,
                            target,
                        );
                        return Ok(());
                    }
                    Match::Replacement | Match::Neither => {}
                }
            }
            return Err("Drive move source is no longer available".into());
        }
        let live_source = self.object_ref_for_path(source_path, &src)?;
        if !same_target(&live_source, expected_source) {
            return Err("Drive move source path holds an unexpected entry".into());
        }
        match compare(
            src.adapter.as_ref(),
            &live_source,
            &overwrite.0.after,
            None,
            None,
        )
        .await
        {
            Ok(Match::Expected) => {}
            Ok(Match::Replacement) | Ok(Match::Neither) => {
                return Err("Drive move source no longer matches the captured snapshot".into());
            }
            Err(error) => return Err(error),
        }
        let already_applied = saved.is_some();
        match compare(
            dst.adapter.as_ref(),
            target,
            &overwrite.0.before,
            already_applied.then_some(&overwrite.0.after),
            None,
        )
        .await?
        {
            Match::Expected => {}
            Match::Replacement if already_applied => {}
            Match::Replacement | Match::Neither => {
                return Err(
                    "Drive move destination no longer matches the preimage snapshot".into(),
                );
            }
        }
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let applied = reservation
            .apply(
                dst.adapter.as_ref(),
                overwrite,
                false,
                None,
                None,
                ApplyContext {
                    progress: &progress,
                    control: None,
                    evidence: None,
                },
            )
            .await;
        if let Err(error) = applied {
            self.invalidate_transfer_path(&item.destination_path, &dst, target);
            return Err(error);
        }
        self.reconcile_remote_mutation(&dst, target, Some(target), true);
        match compare(dst.adapter.as_ref(), target, &overwrite.0.after, None, None).await {
            Ok(Match::Expected) => {}
            _ => {
                return Err(recovery_error(
                    "Drive move destination changed before source deletion",
                ));
            }
        }
        match compare(
            src.adapter.as_ref(),
            &live_source,
            &overwrite.0.after,
            None,
            None,
        )
        .await
        {
            Ok(Match::Expected) => {}
            _ => {
                return Err(recovery_error("Drive move source changed before deletion"));
            }
        }
        delete_exact_source(src.adapter.as_ref(), &live_source, source_etag).await?;
        lock(&self.drive_overwrites.recovery).remove(&reservation.key);
        self.invalidate_transfer_path(source_path, &src, &live_source);
        Ok(())
    }

    pub(super) async fn recreate_drive_move_source(
        &self,
        item: &UndoItem,
        overwrite: &DriveOverwrite,
    ) -> Result<(), String> {
        let source_path = Path::new(&item.source_path);
        let src = self.resolve_backend(source_path);
        if src.backend_id != overwrite.0.source.key.backend_id {
            return Err("The Drive move source backend is unavailable".into());
        }
        // Resolve the source path freshly. Stat-by-ID alone could mistake an
        // externally moved source for one still at the original location.
        let recreated = lock(&overwrite.0.recreated_source).clone();
        let probe = recreated
            .as_ref()
            .map_or(&overwrite.0.source, |source| &source.object);
        let guidance = self.backend_error_guidance();
        if self
            .destination_entry_exists(source_path, &guidance)
            .await?
        {
            let live = self.object_ref_for_path(source_path, &src)?;
            if !same_target(&live, probe) {
                return Err("Drive move source path holds an unexpected entry".into());
            }
            match compare(src.adapter.as_ref(), &live, &overwrite.0.after, None, None).await {
                Ok(Match::Expected) => {
                    self.invalidate_transfer_path(source_path, &src, &live);
                    self.remember_remote_destination_if_known(&src, &live);
                    return Ok(());
                }
                _ => return Err("Drive move source path holds unexpected bytes".into()),
            }
        }
        match src.adapter.stat(probe).await {
            Ok(_) => {
                return Err(
                    "Drive move source identity no longer exists at its original path".into(),
                );
            }
            Err(error) if is_not_found(&error) => {}
            Err(error) => {
                return Err(format!("Drive move source is no longer available: {error}"));
            }
        }
        let create_ref = if is_drive(&overwrite.0.source) {
            // The fresh listing above proves the slot is vacant. Use the exact
            // parent's current context, never the removed file's resource key.
            let pending = self.object_ref_for_path(source_path, &src)?;
            if !pending.key.stable_id.0.starts_with("pending:")
                || pending.parent_stable_id != overwrite.0.source.parent_stable_id
            {
                return Err("Drive move source parent or destination slot changed".into());
            }
            pending
        } else {
            ObjectRef {
                key: ObjectKey {
                    backend_id: src.backend_id.clone(),
                    stable_id: StableId(format!(
                        "pending:recreate:{}",
                        overwrite.0.source.display_path
                    )),
                },
                parent_stable_id: overwrite.0.source.parent_stable_id.clone(),
                display_path: overwrite.0.source.display_path.clone(),
                context: None,
                local_path_is_lossy: false,
            }
        };
        let handle = overwrite
            .0
            .after
            .read_handle()
            .await
            .map_err(snapshot_error)?;
        let length = overwrite.0.after.len();
        let outcome = src
            .adapter
            .write_from_reader(
                &create_ref,
                handle.stream,
                Some(length),
                ConflictResolution::Fail,
            )
            .await
            .map_err(|error| error.to_string())?;
        // Google Drive cannot recreate the deleted source with its old file ID:
        // retain the newly created ref for Redo instead of claiming preservation.
        // A later stat could return an external edit (even one with identical bytes).
        // Only the successful create response can authorize Redo's source cleanup.
        let etag = outcome.stable_id.as_ref().and(outcome.etag);
        let new_ref = if let Some(stable_id) = outcome.stable_id {
            ObjectRef {
                key: ObjectKey {
                    backend_id: create_ref.key.backend_id.clone(),
                    stable_id,
                },
                ..create_ref.clone()
            }
        } else {
            self.object_ref_for_path(source_path, &src)
                .map_err(|error| format!("Drive move source is no longer available: {error}"))?
        };
        if let Some(mtime) = overwrite.0.after_mtime {
            let _ = src.adapter.set_mtime(&new_ref, mtime).await;
        }
        self.invalidate_transfer_path(source_path, &src, &new_ref);
        if !self
            .destination_entry_exists(source_path, &self.backend_error_guidance())
            .await?
        {
            return Err(recovery_error(
                "Recreated Drive move source is not present at its original path",
            ));
        }
        let live = self.object_ref_for_path(source_path, &src)?;
        if !same_target(&live, &new_ref) {
            return Err(recovery_error(
                "Recreated Drive move source identity changed",
            ));
        }
        // Verify the recreated bytes before reporting success.
        match compare(src.adapter.as_ref(), &live, &overwrite.0.after, None, None).await {
            Ok(Match::Expected) => {}
            _ => {
                return Err(recovery_error(
                    "Recreated Drive move source does not match the snapshot",
                ));
            }
        }
        *lock(&overwrite.0.recreated_source) = Some(RecreatedSource {
            object: live.clone(),
            etag,
        });
        self.remember_remote_destination_if_known(&src, &live);
        Ok(())
    }

    // Even when a listing now says the name is missing, a retry must not create a new ID.
    pub(in crate::runtime) fn check_drive_overwrite_target(
        &self,
        target: &ObjectRef,
        expected: Option<&ObjectRef>,
    ) -> Result<(), String> {
        if expected.is_some_and(|expected| !same_target(expected, target)) {
            return Err("The Drive overwrite target no longer matches the selected file".into());
        }
        let key = (target.key.backend_id.clone(), target.display_path.clone());
        if lock(&self.drive_overwrites.recovery)
            .get(&key)
            .is_some_and(|saved| !same_target(&saved.overwrite.0.target, target))
        {
            return Err(recovery_error(
                "The Drive overwrite target identity changed",
            ));
        }
        Ok(())
    }
}
