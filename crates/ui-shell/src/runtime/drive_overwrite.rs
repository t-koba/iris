//! Exact-ID Drive overwrites. A comparison is not a server-side write condition;
//! uncertainty never authorizes replacing bytes that match neither snapshot.
use super::transfer_driver::DestinationWriteEvidence;
use super::*;
use crate::undo::UndoItem;
use crate::undo_backup::{SnapshotLease, SnapshotStore};
use iris_backends::localfs::adapter::LocalFsAdapter;
use iris_core_domain::types::metadata::is_strong_http_etag;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_transfer::executor::{client_relay_copy_from_handle, delete_source_after_verify};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
pub(super) struct DriveOverwrites {
    store: Mutex<Option<SnapshotStore>>,
    active: Mutex<HashSet<(BackendId, String)>>,
    recovery: Mutex<HashMap<(BackendId, String), Recovery>>,
}

type Target = (BackendId, String);
type Transfer = (JobId, usize);

#[derive(Clone)]
struct Recovery {
    overwrite: DriveOverwrite,
    undo: bool,
    transfer: Option<Transfer>,
    uncertain: bool,
    is_move: bool,
}

#[derive(Debug)]
struct Change {
    source: ObjectRef,
    target: ObjectRef,
    before: SnapshotLease,
    after: SnapshotLease,
    before_mtime: Option<SystemTime>,
    after_mtime: Option<SystemTime>,
    is_move: bool,
    source_etag: Option<String>,
    /// Undo recreates a new object; Redo must use that write's identity and revision.
    recreated_source: Mutex<Option<RecreatedSource>>,
}

#[derive(Clone, Debug)]
struct RecreatedSource {
    object: ObjectRef,
    etag: Option<String>,
}

/// The journal owns both leases together. Equality is identity of this capture, not its bytes.
#[derive(Clone, Debug)]
pub(crate) struct DriveOverwrite(Arc<Change>);

impl PartialEq for DriveOverwrite {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for DriveOverwrite {}

impl DriveOverwrite {
    pub(crate) fn is_move(&self) -> bool {
        self.0.is_move
    }

    pub(super) fn destination(&self) -> &ObjectRef {
        &self.0.target
    }

    pub(super) fn source_etag(&self) -> Option<&str> {
        self.0.source_etag.as_deref()
    }

    pub(super) async fn verify_directory_move_source(
        &self,
        source_adapter: &dyn BackendAdapter,
        destination_adapter: &dyn BackendAdapter,
        source: &ObjectRef,
        control: &TransferControl,
    ) -> Result<(), String> {
        if !same_target(source, &self.0.source)
            || compare(source_adapter, source, &self.0.after, None, Some(control)).await?
                != Match::Expected
        {
            return Err("Drive Move source changed before deletion".into());
        }
        if compare(
            destination_adapter,
            &self.0.target,
            &self.0.after,
            None,
            Some(control),
        )
        .await?
            != Match::Expected
        {
            return Err("Drive Move destination changed before source deletion".into());
        }
        Ok(())
    }

    /// Keep Undo as a copy until directory cleanup has actually removed this source.
    pub(super) fn mark_directory_move_source_removed(&mut self) {
        let copy = &self.0;
        self.0 = Arc::new(Change {
            source: copy.source.clone(),
            target: copy.target.clone(),
            before: copy.before.clone(),
            after: copy.after.clone(),
            before_mtime: copy.before_mtime,
            after_mtime: copy.after_mtime,
            is_move: true,
            source_etag: copy.source_etag.clone(),
            recreated_source: Mutex::new(None),
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

struct Reservation<'a> {
    state: &'a DriveOverwrites,
    key: Target,
}

struct ApplyContext<'a> {
    progress: &'a watch::Sender<ProgressInfo>,
    control: Option<&'a TransferControl>,
    evidence: Option<&'a DestinationWriteEvidence>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(&self.state.active).remove(&self.key);
    }
}

impl DriveOverwrites {
    fn reserve(&self, target: &ObjectRef) -> Result<Reservation<'_>, String> {
        let key = (target.key.backend_id.clone(), target.display_path.clone());
        if !lock(&self.active).insert(key.clone()) {
            return Err("Another Drive overwrite is in progress for this target".into());
        }
        Ok(Reservation { state: self, key })
    }

    pub(super) fn discard_unchanged(&self, job: &JobId, index: Option<usize>) {
        lock(&self.recovery).retain(|_, recovery| {
            recovery.is_move
                || recovery.uncertain
                || !recovery
                    .transfer
                    .as_ref()
                    .is_some_and(|(id, task)| id == job && index.is_none_or(|index| index == *task))
        });
    }

    pub(super) fn shutdown(&self) {
        lock(&self.recovery).clear();
        if let Some(store) = lock(&self.store).take() {
            if let Err(error) = store.close() {
                tracing::warn!(%error, "Could not close the Undo snapshot session");
            }
        }
    }
}

impl AppRuntime {
    async fn overwrite_store(self: &Arc<Self>) -> Result<SnapshotStore, String> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = lock(&runtime.drive_overwrites.store);
            if let Some(store) = store.as_ref() {
                return Ok(store.clone());
            }
            let created = SnapshotStore::new().map_err(snapshot_error)?;
            *store = Some(created.clone());
            Ok(created)
        })
        .await
        .map_err(snapshot_error)?
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Carries exact endpoints and the parent transfer controls"
    )]
    pub(super) async fn overwrite_drive_file(
        self: &Arc<Self>,
        source: &ObjectRef,
        destination: &Path,
        dst: &ResolvedBackend,
        target: &ObjectRef,
        transfer: Transfer,
        progress: &watch::Sender<ProgressInfo>,
        control: &TransferControl,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        let source_path = Path::new(&source.display_path);
        let src = self.resolve_backend(source_path);
        let source = self.source_object_ref(source, &src)?;
        let reservation = self.drive_overwrites.reserve(target)?;
        let saved = reservation.saved();
        if saved.as_ref().is_some_and(|saved| saved.is_move) {
            return Err(recovery_error(
                "A pending Drive move still needs reconciliation",
            ));
        }
        let owner_changed = saved
            .as_ref()
            .is_some_and(|saved| saved.transfer.as_ref() != Some(&transfer));
        let superseded = if owner_changed {
            if let Some(saved) = saved.as_ref().filter(|saved| saved.uncertain) {
                if saved.is_move {
                    return Err(recovery_error(
                        "A pending Drive move still needs reconciliation",
                    ));
                }
                if !same_target(&saved.overwrite.0.target, target) {
                    return Err(recovery_error(
                        "The previous Drive overwrite target identity changed",
                    ));
                }
                match compare(
                    dst.adapter.as_ref(),
                    target,
                    &saved.overwrite.0.before,
                    Some(&saved.overwrite.0.after),
                    Some(control),
                )
                .await?
                {
                    Match::Expected | Match::Replacement => Some(saved.clone()),
                    Match::Neither => {
                        return Err(recovery_error(
                            "The previous Drive overwrite target matches neither retained snapshot",
                        ));
                    }
                }
            } else {
                lock(&self.drive_overwrites.recovery).remove(&reservation.key);
                None
            }
        } else {
            None
        };
        let overwrite = if let Some(saved) = saved.as_ref().filter(|_| !owner_changed) {
            if saved.undo
                || saved.is_move
                || saved.transfer.is_none()
                || saved.overwrite.0.source.key != source.key
                || !same_target(&saved.overwrite.0.target, target)
            {
                return Err(recovery_error(
                    "A different Drive write still needs reconciliation",
                ));
            }
            saved.overwrite.clone()
        } else {
            let store = self.overwrite_store().await?;
            let (after, source_metadata) =
                capture(&store, src.adapter.as_ref(), &source, false, control).await?;
            let (before, target_metadata) =
                capture(&store, dst.adapter.as_ref(), target, true, control).await?;
            DriveOverwrite(Arc::new(Change {
                source,
                target: target.clone(),
                before,
                after,
                before_mtime: target_metadata.mtime,
                after_mtime: source_metadata.mtime,
                source_etag: source_metadata.etag,
                is_move: false,
                recreated_source: Mutex::new(None),
            }))
        };
        // The old remote comparison happens before potentially lengthy source capture.
        // Validate the freshly captured target bytes too, so a concurrent edit during
        // that capture cannot silently become the new overwrite baseline.
        if let Some(previous) = &superseded {
            let matches_before = snapshots_equal(
                &overwrite.0.before,
                &previous.overwrite.0.before,
                Some(control),
            )
            .await?;
            let matches_after = if matches_before {
                false
            } else {
                snapshots_equal(
                    &overwrite.0.before,
                    &previous.overwrite.0.after,
                    Some(control),
                )
                .await?
            };
            if !matches_before && !matches_after {
                return Err(recovery_error(
                    "The captured Drive target matches neither retained snapshot",
                ));
            }
        }
        let result = reservation
            .apply(
                dst.adapter.as_ref(),
                &overwrite,
                false,
                Some(transfer),
                superseded.as_ref(),
                ApplyContext {
                    progress,
                    control: Some(control),
                    evidence: Some(evidence),
                },
            )
            .await;
        self.invalidate_transfer_path(destination, dst, target);
        if result.is_ok() {
            self.remember_remote_destination_if_known(dst, target);
        }
        result.map(|bytes| {
            (
                bytes,
                UndoItem {
                    source_path: source_path.to_owned(),
                    destination_path: destination.to_owned(),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: Some(overwrite),
                    drive_transfer_move: None,
                    exact_move: None,
                },
            )
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Carries exact endpoints and the parent transfer controls"
    )]
    pub(super) async fn move_drive_file(
        self: &Arc<Self>,
        source: &ObjectRef,
        destination: &Path,
        dst: &ResolvedBackend,
        target: &ObjectRef,
        transfer: Transfer,
        progress: &watch::Sender<ProgressInfo>,
        control: &TransferControl,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        let source_path = Path::new(&source.display_path);
        let src = self.resolve_backend(source_path);
        let source = self.source_object_ref(source, &src)?;
        if source.key == target.key {
            return Err("Cannot move a Drive file onto itself".into());
        }
        // This separate overwrite/undo path needs a reversible destination snapshot and
        // conditional source cleanup; do not let it bypass copy-delete move admission.
        let capabilities = src.adapter.capabilities();
        if capabilities.can_pin_move_source
            || !(capabilities.can_etag && capabilities.can_conditional_trash)
        {
            return Err(self
                .backend_error_guidance()
                .drive_existing_target_move_unsupported
                .clone());
        }
        let reservation = self.drive_overwrites.reserve(target)?;
        let saved = reservation.saved();
        if saved.as_ref().is_some_and(|saved| !saved.is_move) {
            return Err(recovery_error(
                "A pending Drive copy still needs reconciliation",
            ));
        }
        if saved.as_ref().is_some_and(|saved| {
            saved.undo
                || saved.transfer.is_none()
                || saved.overwrite.0.source.key != source.key
                || !same_target(&saved.overwrite.0.source, &source)
                || !same_target(&saved.overwrite.0.target, target)
        }) {
            return Err(recovery_error(
                "A different Drive move still needs reconciliation",
            ));
        }
        let guidance = self.backend_error_guidance();
        let source_present = self
            .destination_entry_exists(source_path, &guidance)
            .await?;
        let overwrite = if let Some(saved) = saved.as_ref() {
            if !source_present {
                match src.adapter.stat(&saved.overwrite.0.source).await {
                    Err(error) if is_not_found(&error) => {}
                    Ok(_) => {
                        return Err(recovery_error(
                            "Drive move source identity no longer exists at its original path",
                        ));
                    }
                    Err(error) => return Err(recovery_error(&error.to_string())),
                }
                match compare(
                    dst.adapter.as_ref(),
                    target,
                    &saved.overwrite.0.after,
                    None,
                    Some(control),
                )
                .await?
                {
                    Match::Expected => {
                        lock(&self.drive_overwrites.recovery).remove(&reservation.key);
                        self.invalidate_transfer_path(source_path, &src, &saved.overwrite.0.source);
                        self.reconcile_remote_mutation(dst, target, Some(target), true);
                        return Ok((
                            saved.overwrite.0.after.len(),
                            drive_move_undo_item(source_path, destination, saved.overwrite.clone()),
                        ));
                    }
                    Match::Replacement | Match::Neither => {
                        return Err(recovery_error(
                            "Drive move source is missing and destination is not the completed snapshot",
                        ));
                    }
                }
            }
            let live_source = self.object_ref_for_path(source_path, &src)?;
            if !same_target(&live_source, &saved.overwrite.0.source) {
                return Err(recovery_error(
                    "Drive move source path now names another object",
                ));
            }
            match compare(
                src.adapter.as_ref(),
                &live_source,
                &saved.overwrite.0.after,
                None,
                Some(control),
            )
            .await?
            {
                Match::Expected => {}
                Match::Replacement | Match::Neither => {
                    return Err(recovery_error(
                        "Drive move source no longer matches the captured snapshot",
                    ));
                }
            }
            match compare(
                dst.adapter.as_ref(),
                target,
                &saved.overwrite.0.before,
                Some(&saved.overwrite.0.after),
                Some(control),
            )
            .await?
            {
                Match::Expected | Match::Replacement => {}
                Match::Neither => {
                    return Err(recovery_error(
                        "Drive move destination matches neither retained snapshot",
                    ));
                }
            }
            if saved.transfer.as_ref() != Some(&transfer) {
                if let Some(recovery) =
                    lock(&self.drive_overwrites.recovery).get_mut(&reservation.key)
                {
                    recovery.transfer = Some(transfer.clone());
                }
            }
            saved.overwrite.clone()
        } else {
            if !source_present {
                return Err("Drive move source is no longer present at its selected path".into());
            }
            let live_source = self.object_ref_for_path(source_path, &src)?;
            if !same_target(&live_source, &source) {
                return Err("Drive move source identity changed at its selected path".into());
            }
            let store = self.overwrite_store().await?;
            let (after, source_metadata) =
                capture(&store, src.adapter.as_ref(), &live_source, true, control).await?;
            let (before, target_metadata) =
                capture(&store, dst.adapter.as_ref(), target, true, control).await?;
            DriveOverwrite(Arc::new(Change {
                source: live_source,
                target: target.clone(),
                before,
                after,
                before_mtime: target_metadata.mtime,
                after_mtime: source_metadata.mtime,
                source_etag: source_metadata.etag,
                is_move: true,
                recreated_source: Mutex::new(None),
            }))
        };
        if !overwrite.source_etag().is_some_and(is_strong_http_etag) {
            return Err(if saved.is_some() {
                recovery_error(
                    "captured source has no strong ETag, so conditional cleanup cannot be authorized",
                )
            } else {
                "Drive move requires a strong ETag on the selected source before overwriting; destination was left unchanged".into()
            });
        }
        // Exact-ID overwrite preserving the destination ID.
        let bytes = reservation
            .apply(
                dst.adapter.as_ref(),
                &overwrite,
                false,
                Some(transfer.clone()),
                None,
                ApplyContext {
                    progress,
                    control: Some(control),
                    evidence: Some(evidence),
                },
            )
            .await;
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => {
                self.invalidate_transfer_path(destination, dst, target);
                return Err(error);
            }
        };
        self.reconcile_remote_mutation(dst, target, Some(target), true);
        if control.cancel_token().is_cancelled() {
            return Err(recovery_error("transfer canceled"));
        }
        // Verify the exact destination before removing the source.
        match compare(
            dst.adapter.as_ref(),
            target,
            &overwrite.0.after,
            None,
            Some(control),
        )
        .await
        {
            Ok(Match::Expected) => {}
            Ok(Match::Replacement) | Ok(Match::Neither) => {
                return Err(recovery_error(
                    "Drive move destination changed before source deletion",
                ));
            }
            Err(error) => {
                if control.cancel_token().is_cancelled() {
                    return Err(recovery_error("transfer canceled"));
                }
                return Err(recovery_error(&error));
            }
        }
        if control.cancel_token().is_cancelled() {
            return Err(recovery_error("transfer canceled"));
        }
        // Verify the selected source path still names the exact captured object.
        if !self
            .destination_entry_exists(source_path, &self.backend_error_guidance())
            .await
            .map_err(|error| recovery_error(&error))?
        {
            return Err(recovery_error(
                "Drive move source disappeared before deletion",
            ));
        }
        let live_source = self
            .object_ref_for_path(source_path, &src)
            .map_err(|error| recovery_error(&error))?;
        if !same_target(&live_source, &overwrite.0.source) {
            return Err(recovery_error(
                "Drive move source path now names another object",
            ));
        }
        // Verify the source still matches the captured bytes before deleting it.
        match compare(
            src.adapter.as_ref(),
            &live_source,
            &overwrite.0.after,
            None,
            Some(control),
        )
        .await
        {
            Ok(Match::Expected) => {}
            Ok(Match::Replacement) | Ok(Match::Neither) => {
                return Err(recovery_error("Drive move source changed before deletion"));
            }
            Err(error) => {
                if control.cancel_token().is_cancelled() {
                    return Err(recovery_error("transfer canceled"));
                }
                return Err(recovery_error(&error));
            }
        }
        if control.cancel_token().is_cancelled() {
            return Err(recovery_error("transfer canceled"));
        }
        delete_exact_source(src.adapter.as_ref(), &live_source, overwrite.source_etag()).await?;
        // Once cleanup succeeds, cancellation cannot undo it.
        lock(&self.drive_overwrites.recovery).remove(&reservation.key);
        self.invalidate_transfer_path(source_path, &src, &live_source);
        Ok((
            bytes,
            drive_move_undo_item(source_path, destination, overwrite),
        ))
    }

    pub(crate) async fn replay_drive_overwrite(
        &self,
        item: &UndoItem,
        undo: bool,
    ) -> Result<(), String> {
        let overwrite = item
            .drive_overwrite
            .as_ref()
            .ok_or("Missing Drive overwrite snapshots")?;
        if !overwrite.0.is_move {
            let target = &overwrite.0.target;
            let dst = self.resolve_backend(&item.destination_path);
            if dst.backend_id != target.key.backend_id {
                return Err("The exact Drive target backend is unavailable".into());
            }
            let reservation = self.drive_overwrites.reserve(target)?;
            let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = reservation
                .apply(
                    dst.adapter.as_ref(),
                    overwrite,
                    undo,
                    None,
                    None,
                    ApplyContext {
                        progress: &progress,
                        control: None,
                        evidence: None,
                    },
                )
                .await;
            self.invalidate_transfer_path(&item.destination_path, &dst, target);
            if result.is_ok() {
                self.remember_remote_destination_if_known(&dst, target);
            }
            return result.map(|_| ());
        }
        if undo {
            self.replay_drive_move_undo(item, overwrite).await
        } else {
            self.replay_drive_move_redo(item, overwrite).await
        }
    }

    async fn replay_drive_move_undo(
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
        if saved
            .as_ref()
            .is_some_and(|saved| !saved.is_move || !saved.undo || saved.overwrite != *overwrite)
        {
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

    async fn replay_drive_move_redo(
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
        if saved
            .as_ref()
            .is_some_and(|saved| !saved.is_move || saved.undo || saved.overwrite != *overwrite)
        {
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

    async fn recreate_drive_move_source(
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
    pub(super) fn check_drive_overwrite_target(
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

fn drive_move_undo_item(
    source_path: &Path,
    destination: &Path,
    overwrite: DriveOverwrite,
) -> UndoItem {
    UndoItem {
        source_path: source_path.to_owned(),
        destination_path: destination.to_owned(),
        size: None,
        mtime: None,
        trashed_path: None,
        trash_id: None,
        normalized_path: None,
        deletion_instance: None,
        drive_overwrite: Some(overwrite),
        drive_transfer_move: None,
        exact_move: None,
    }
}

fn same_target(a: &ObjectRef, b: &ObjectRef) -> bool {
    a.key == b.key && a.parent_stable_id == b.parent_stable_id && a.display_path == b.display_path
}

impl Reservation<'_> {
    fn saved(&self) -> Option<Recovery> {
        lock(&self.state.recovery).get(&self.key).cloned()
    }

    async fn apply(
        &self,
        backend: &dyn BackendAdapter,
        overwrite: &DriveOverwrite,
        undo: bool,
        transfer: Option<Transfer>,
        superseded: Option<&Recovery>,
        context: ApplyContext<'_>,
    ) -> Result<u64, String> {
        let ApplyContext {
            progress,
            control,
            evidence,
        } = context;
        let change = &overwrite.0;
        let (expected, replacement, mtime) = if undo {
            (&change.after, &change.before, change.before_mtime)
        } else {
            (&change.before, &change.after, change.after_mtime)
        };
        let saved = self.saved();
        if let Some(superseded) = superseded {
            if !saved.as_ref().is_some_and(|saved| {
                saved.overwrite == superseded.overwrite
                    && saved.undo == superseded.undo
                    && saved.transfer == superseded.transfer
                    && saved.uncertain == superseded.uncertain
                    && saved.is_move == superseded.is_move
            }) {
                return Err(recovery_error(
                    "The previous Drive recovery changed before replacement",
                ));
            }
            if superseded.is_move != overwrite.0.is_move {
                return Err(recovery_error(
                    "A pending Drive move still needs reconciliation",
                ));
            }
        } else if saved.as_ref().is_some_and(|saved| {
            saved.overwrite != *overwrite
                || saved.undo != undo
                || saved.is_move != overwrite.0.is_move
        }) {
            return Err(recovery_error(
                "A different Drive write still needs reconciliation",
            ));
        }
        let handle = read_probe(control, || async {
            replacement.read_handle().await.map_err(snapshot_error)
        })
        .await?;
        let uncertain = superseded.is_none()
            && saved
                .as_ref()
                .is_some_and(|saved| saved.uncertain || saved.is_move);
        match compare(
            backend,
            &change.target,
            expected,
            uncertain.then_some(replacement),
            control,
        )
        .await
        {
            Ok(Match::Expected) => {}
            Ok(Match::Replacement) => {
                if !change.is_move {
                    lock(&self.state.recovery).remove(&self.key);
                }
                return Ok(
                    iris_transfer::executor::finish_file(progress, replacement.len())
                        .bytes_transferred,
                );
            }
            Ok(Match::Neither) => {
                let error = "Drive target bytes no longer match the expected snapshot";
                return Err(if uncertain {
                    recovery_error(error)
                } else {
                    error.into()
                });
            }
            Err(error) => {
                return Err(if uncertain {
                    recovery_error(&error)
                } else {
                    error
                })
            }
        }
        read_probe(control, || async { Ok(()) }).await?;
        // Install recovery ownership before the write, also covering a dropped future.
        lock(&self.state.recovery).insert(
            self.key.clone(),
            Recovery {
                overwrite: overwrite.clone(),
                undo,
                transfer: transfer.clone(),
                uncertain: true,
                is_move: overwrite.0.is_move,
            },
        );
        if let Some(evidence) = evidence {
            evidence.may_have_written();
        }
        let result = client_relay_copy_from_handle(
            handle,
            mtime,
            backend,
            &change.target,
            progress,
            ConflictResolution::Overwrite,
            control,
        )
        .await;
        let error = match result {
            Ok(result)
                if result
                    .destination
                    .as_ref()
                    .is_some_and(|dst| same_target(dst, &change.target)) =>
            {
                if !change.is_move {
                    lock(&self.state.recovery).remove(&self.key);
                } else if let Some(recovery) = lock(&self.state.recovery).get_mut(&self.key) {
                    recovery.uncertain = false;
                }
                return Ok(result.bytes_transferred);
            }
            Ok(_) => "Drive did not confirm the exact overwrite target".to_owned(),
            Err(error) => error.to_string(),
        };
        // A canceled write may have reached Drive. Do not start another full read or
        // release either snapshot; the owning transfer can reconcile on a later retry.
        if control.is_some_and(|control| control.cancel_token().is_cancelled()) {
            return Err(recovery_error("transfer canceled"));
        }
        // Reconcile an ambiguous response only while the transfer remains active.
        let comparison = compare(
            backend,
            &change.target,
            replacement,
            Some(expected),
            control,
        )
        .await;
        if control.is_some_and(|control| control.cancel_token().is_cancelled()) {
            return Err(recovery_error("transfer canceled"));
        }
        match comparison {
            Ok(Match::Expected) => {
                if !change.is_move {
                    lock(&self.state.recovery).remove(&self.key);
                } else if let Some(recovery) = lock(&self.state.recovery).get_mut(&self.key) {
                    recovery.uncertain = false;
                }
                Ok(
                    iris_transfer::executor::finish_file(progress, replacement.len())
                        .bytes_transferred,
                )
            }
            Ok(Match::Replacement) => {
                if change.is_move {
                    lock(&self.state.recovery).remove(&self.key);
                } else if let Some(recovery) = lock(&self.state.recovery).get_mut(&self.key) {
                    recovery.uncertain = false;
                }
                Err(error)
            }
            Ok(Match::Neither) => Err(recovery_error(&error)),
            Err(compare_error) => Err(recovery_error(&compare_error)),
        }
    }
}

fn snapshot_error(error: impl std::fmt::Display) -> String {
    format!("Drive overwrite snapshot: {error}")
}

pub(super) async fn delete_exact_source(
    backend: &dyn BackendAdapter,
    source: &ObjectRef,
    source_etag: Option<&str>,
) -> Result<(), String> {
    let conditional = backend.capabilities().can_conditional_trash;
    let result = delete_source_after_verify(backend, source, source_etag).await;
    if result.is_ok() {
        return Ok(());
    }
    let error = result.expect_err("checked failed cleanup");
    // A conditional conflict proves the pinned revision changed. Other failures
    // may be lost acknowledgements; a missing source means cleanup already completed.
    if conditional && matches!(error, BackendError::Conflict { .. }) {
        return Err(recovery_error(&error.to_string()));
    }
    let delete_error = Some(error.to_string());
    match backend.stat(source).await {
        Err(error) if is_not_found(&error) => Ok(()),
        Ok(_) => Err(recovery_error(
            delete_error
                .as_deref()
                .unwrap_or("Drive move source still exists after deletion"),
        )),
        Err(error) => Err(recovery_error(&error.to_string())),
    }
}

fn is_not_found(error: &BackendError) -> bool {
    matches!(error, BackendError::NotFound { .. })
        || matches!(
            error,
            BackendError::Internal(cause)
                if cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
        )
}

fn recovery_error(error: &str) -> String {
    format!("{error}. Drive overwrite was not reconciled; both snapshots are kept for this session")
}

fn is_drive(object: &ObjectRef) -> bool {
    is_google_drive_backend_id(&object.key.backend_id)
}

/// A pause drops this read attempt, leaving the caller's captured bytes intact.
async fn read_until_paused<T>(
    control: Option<&TransferControl>,
    read: impl std::future::Future<Output = Result<T, String>>,
) -> Result<Option<T>, String> {
    let Some(control) = control else {
        return read.await.map(Some);
    };
    let cancel = control.cancel_token();
    let mut pause = control.pause_receiver();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("transfer canceled".into()),
        result = async {
            pause.wait_for(|paused| !*paused).await.map_err(snapshot_error)?;
            tokio::select! {
                biased;
                paused = pause.wait_for(|paused| *paused) => {
                    paused.map_err(snapshot_error)?;
                    Ok(None)
                }
                result = read => result.map(Some),
            }
        } => result,
    }
}

/// Recreate only read-only, retryable probes on resume, never a backend write.
async fn read_probe<T, F>(
    control: Option<&TransferControl>,
    mut probe: impl FnMut() -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    loop {
        if let Some(result) = read_until_paused(control, probe()).await? {
            return Ok(result);
        }
    }
}

async fn full_handle(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
) -> Result<(ReadHandle, MetadataResult, StableId), String> {
    let id = &object.key.stable_id;
    if id.0.is_empty() || id.0.starts_with("pending:") || (is_drive(object) && id.0 == "root") {
        return Err("Drive overwrite requires exact file identities".into());
    }
    // LocalFs ObjectRefs use path keys for listing; capture the OS identity separately.
    let identity = if (backend as &dyn std::any::Any).is::<LocalFsAdapter>() {
        backend
            .get_stable_id(object)
            .await
            .map_err(snapshot_error)?
    } else {
        id.clone()
    };
    let metadata = backend.stat(object).await.map_err(snapshot_error)?;
    if metadata.is_dir
        || (require_binary_size
            && is_drive(object)
            && metadata.content_type.as_deref().is_none_or(|mime| {
                let mime = mime.trim().to_ascii_lowercase();
                mime.is_empty() || mime.starts_with("application/vnd.google-apps.")
            }))
    {
        return Err("Drive overwrite requires binary files, not directories or exports".into());
    }
    if require_binary_size && metadata.size.is_none() {
        return Err("Drive overwrite requires a known binary file size (not an export)".into());
    }
    let handle = backend.read(object, None).await.map_err(snapshot_error)?;
    if handle.content_range.is_some()
        || (require_binary_size && handle.content_length != metadata.size)
        || metadata
            .size
            .zip(handle.content_length)
            .is_some_and(|(expected, actual)| expected != actual)
    {
        return Err("Drive overwrite requires a full stream matching the file size".into());
    }
    if backend
        .get_stable_id(object)
        .await
        .map_err(snapshot_error)?
        != identity
    {
        return Err("Drive overwrite file identity changed".into());
    }
    Ok((handle, metadata, identity))
}

async fn capture(
    store: &SnapshotStore,
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
    control: &TransferControl,
) -> Result<(SnapshotLease, MetadataResult), String> {
    let (handle, metadata, identity) = read_probe(Some(control), || async {
        full_handle(backend, object, require_binary_size).await
    })
    .await?;
    let content_length = handle.content_length;
    let snapshot = capture_controlled(store, handle.stream, control).await?;
    if content_length.is_some_and(|size| size != snapshot.len())
        || metadata.size.is_some_and(|size| size != snapshot.len())
    {
        return Err("Drive overwrite stream did not match its declared size".into());
    }
    if read_probe(Some(control), || async {
        backend.get_stable_id(object).await.map_err(snapshot_error)
    })
    .await?
        != identity
    {
        return Err("Drive overwrite file identity changed during capture".into());
    }
    Ok((snapshot, metadata))
}

async fn capture_controlled<R>(
    store: &SnapshotStore,
    mut source: R,
    control: &TransferControl,
) -> Result<SnapshotLease, String>
where
    R: tokio::io::AsyncRead + Unpin + Send,
{
    const RELAY_CHUNK: usize = 64 * 1024;
    let (mut writer, reader) = tokio::io::duplex(RELAY_CHUNK);
    let capture = async { store.capture(reader).await.map_err(snapshot_error) };
    let relay = async move {
        let mut buffer = vec![0; RELAY_CHUNK];
        loop {
            let read = read_stream(&mut source, &mut buffer, Some(control)).await?;
            if read == 0 {
                return Ok(());
            }
            writer
                .write_all(&buffer[..read])
                .await
                .map_err(snapshot_error)?;
        }
    };
    let cancel = control.cancel_token();
    // The snapshot can still be flushing after the relay reaches EOF.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("transfer canceled".into()),
        result = async { tokio::try_join!(capture, relay).map(|(snapshot, ())| snapshot) } => result,
    }
}

async fn snapshots_equal(
    first: &SnapshotLease,
    second: &SnapshotLease,
    control: Option<&TransferControl>,
) -> Result<bool, String> {
    if first.len() != second.len() {
        return Ok(false);
    }
    let mut remaining = first.len();
    let mut first = first.reader().await.map_err(snapshot_error)?;
    let mut second = second.reader().await.map_err(snapshot_error)?;
    let mut first_chunk = [0; 16 * 1024];
    let mut second_chunk = [0; 16 * 1024];
    while remaining > 0 {
        let count = remaining.min(first_chunk.len() as u64) as usize;
        read_exact_for_compare(&mut first, &mut first_chunk[..count], control).await?;
        read_exact_for_compare(&mut second, &mut second_chunk[..count], control).await?;
        if first_chunk[..count] != second_chunk[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    let mut extra = [0; 1];
    Ok(read_stream(&mut first, &mut extra, control).await? == 0
        && read_stream(&mut second, &mut extra, control).await? == 0)
}

#[derive(PartialEq, Eq)]
enum Match {
    Expected,
    Replacement,
    Neither,
}

async fn read_stream<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<usize, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    loop {
        // AsyncReadExt::read is cancellation safe; keep the reader at the same offset.
        if let Some(count) = read_until_paused(control, async {
            reader.read(buffer).await.map_err(snapshot_error)
        })
        .await?
        {
            return Ok(count);
        }
    }
}

async fn read_exact_for_compare<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buffer.len() {
        let count = read_stream(reader, &mut buffer[filled..], control).await?;
        if count == 0 {
            return Err(snapshot_error(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        filled += count;
    }
    Ok(())
}

async fn compare(
    backend: &dyn BackendAdapter,
    target: &ObjectRef,
    expected: &SnapshotLease,
    replacement: Option<&SnapshotLease>,
    control: Option<&TransferControl>,
) -> Result<Match, String> {
    let (handle, metadata, _) = read_probe(control, || full_handle(backend, target, true)).await?;
    let size = metadata.size.ok_or("Drive target size is unavailable")?;
    let mut remote = handle.stream;
    let mut expected = if expected.len() == size {
        Some(expected.reader().await.map_err(snapshot_error)?)
    } else {
        None
    };
    let mut replacement = match replacement {
        Some(lease) if lease.len() == size => Some(lease.reader().await.map_err(snapshot_error)?),
        _ => None,
    };
    let mut chunk = vec![0; 16 * 1024];
    let mut previous = vec![0; chunk.len()];
    let mut remaining = size;
    while expected.is_some() || replacement.is_some() {
        let n = remaining.min(chunk.len() as u64) as usize;
        if n > 0 {
            read_exact_for_compare(&mut remote, &mut chunk[..n], control).await?;
        } else if read_stream(&mut remote, &mut chunk[..1], control).await? != 0 {
            return Err("Drive target stream is longer than its declared size".into());
        }
        for candidate in [&mut expected, &mut replacement] {
            if let Some(reader) = candidate {
                if n == 0 {
                    // Verify the snapshot terminator even for an empty object.
                    if read_stream(reader, &mut previous[..1], control).await? != 0 {
                        return Err("Unexpected trailing Drive snapshot data".into());
                    }
                } else {
                    read_exact_for_compare(reader, &mut previous[..n], control).await?;
                    if previous[..n] != chunk[..n] {
                        *candidate = None;
                    }
                }
            }
        }
        if n == 0 {
            break;
        }
        remaining -= n as u64;
    }
    Ok(if expected.is_some() {
        Match::Expected
    } else if replacement.is_some() {
        Match::Replacement
    } else {
        Match::Neither
    })
}

#[cfg(test)]
mod tests;
