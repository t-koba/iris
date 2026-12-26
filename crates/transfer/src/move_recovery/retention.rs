use super::*;
use iris_backends::localfs::move_pin::{
    local_move_pin, require_move_source_pin,
    windows::{
        final_path_by_handle, stable_id_string, MoveDestinationReservation, RecoveryRestore,
        RecoverySibling,
    },
    LocalMoveSourcePin,
};
use iris_core_domain::types::object::{BackendId, ObjectRef, StableId};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, PartialEq)]
pub enum Refused {
    Pin,
    Journal,
    Rename,
}

fn selected_paths(
    store: &JobStore,
    selected: &MoveRecovery,
) -> Result<(PathBuf, PathBuf), Refused> {
    if !selected_on_disk(store, selected) {
        return Err(Refused::Journal);
    }
    selected.paths().map_err(|_| Refused::Journal)
}

/// Resolve only the selected row, never either file. Transfer the pin
/// to the writer: even after a reply timeout it may still remove the row.
/// On journal error, drain the writer and reload rather than assume failure.
pub(crate) fn acknowledge(store: &JobStore, selected: &MoveRecovery) -> Result<(), Refused> {
    let (original, retained) = selected_paths(store, selected)?;
    validate_recovery_locations(&original, &retained, &selected.recovery_id)
        .map_err(|_| Refused::Pin)?;
    let proof = hold(selected, &original, selected.original_parent).ok_or(Refused::Pin)?;
    store
        .remove_move_recovery(selected, proof)
        .map_err(|_| Refused::Journal)?;
    // Finished ownership: after Restore the sibling is empty, so remove
    // it when nothing else references it. Best-effort only.
    cleanup_empty_sibling(store, selected);
    Ok(())
}

/// Blocking, explicit restore only. Neither success nor refusal resolves
/// the record. The last journal observation is not a lock on the row.
pub(crate) fn restore(store: &JobStore, selected: &MoveRecovery) -> Result<(), Refused> {
    let (original, retained) = selected_paths(store, selected)?;
    let id = |index| windows_file_id(selected.volume, index);
    // hold validates both recorded locations before opening either path.
    let held = RecoveryRestore::hold(
        &retained,
        &selected.recovery_id,
        &id(selected.recovery_parent),
        &id(selected.source),
        &original,
        &id(selected.original_parent),
    )
    .map_err(|_| Refused::Pin)?;
    if !selected_on_disk(store, selected) {
        return Err(Refused::Journal);
    }
    held.rename_no_replace().map_err(|_| Refused::Rename)
}

/// Blocking, identity-bound discard of the retained original by the
/// selected row. A `Discarded` proof guards row removal; when marking
/// succeeds but removal fails the row stays, and the retry observes
/// `Absent` before removing it, so uncertain completion stays
/// checkable and retryable. The destination is never opened, renamed
/// or removed.
pub(crate) fn discard(store: &JobStore, selected: &MoveRecovery) -> Result<(), Refused> {
    let (original, retained) = selected_paths(store, selected)?;
    validate_recovery_locations(&original, &retained, &selected.recovery_id)
        .map_err(|_| Refused::Pin)?;
    let parent = retained.parent().ok_or(Refused::Pin)?.to_owned();
    match discard_recovery_file(
        &parent,
        Path::new(&selected.recovery_id),
        &windows_file_id(selected.volume, selected.recovery_parent),
        &windows_file_id(selected.volume, selected.source),
    ) {
        Ok(RecoveryDiscard::Discarded(proof)) => {
            if !selected_on_disk(store, selected) {
                return Err(Refused::Journal);
            }
            store
                .remove_move_recovery(selected, proof)
                .map_err(|_| Refused::Journal)?;
            // Finished ownership: the retained leaf is gone, so remove
            // the now-empty sibling when nothing else references it.
            // Best-effort only; resolution already succeeded.
            cleanup_empty_sibling(store, selected);
            Ok(())
        }
        Ok(RecoveryDiscard::Absent) => {
            store
                .remove_move_recovery(selected, ())
                .map_err(|_| Refused::Journal)?;
            cleanup_empty_sibling(store, selected);
            Ok(())
        }
        Err(_) => Err(Refused::Pin),
    }
}

/// Best-effort removal of the now-empty Iris-created recovery sibling
/// after its journal row is gone. Call only after successful row
/// removal; never fails resolution. Any doubt preserves the sibling
/// untouched: another row still referencing it (or a failed lookup,
/// which counts as referenced), an unparseable or relocated ancestry,
/// a replaced parent or sibling identity, a non-empty directory, or
/// any I/O error. The sibling is opened by identity from the live
/// retained parent handle and deleted by handle only.
fn cleanup_empty_sibling(store: &JobStore, selected: &MoveRecovery) {
    use iris_backends::localfs::move_pin::windows::{pin_directory, stable_id_string};
    match store.move_recovery_referenced(selected.volume, selected.recovery_parent) {
        Err(_) | Ok(true) => return,
        Ok(false) => {}
    }
    let (original, retained) = match selected.paths() {
        Ok(paths) => paths,
        Err(_) => return,
    };
    if validate_recovery_locations(&original, &retained, &selected.recovery_id).is_err() {
        return;
    }
    let sibling = match retained.parent() {
        Some(sibling) => sibling,
        None => return,
    };
    let leaf = match sibling.file_name() {
        Some(leaf) => leaf,
        None => return,
    };
    let sibling_parent = match sibling.parent() {
        Some(parent) => parent,
        None => return,
    };
    let parent = match pin_directory(sibling_parent) {
        Ok(parent) => parent,
        Err(_) => return,
    };
    // The sibling's parent must still be the recorded original parent;
    // a replaced ancestry is preserved, never adopted.
    match stable_id_string(&parent) {
        Ok(live) if live == windows_file_id(selected.volume, selected.original_parent).0 => {}
        _ => return,
    }
    let expected = windows_file_id(selected.volume, selected.recovery_parent);
    let _ = RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected);
}

// No clone, external release or cleanup: dropping at any point closes
// handles only. In particular an ack error need not mean rollback.
struct Source(Arc<LocalMoveSourcePin>);

pub struct Reservation {
    source: Source,
    store: Arc<JobStore>,
    sibling: Option<RecoverySibling>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

pub struct Pending {
    reservation: Reservation,
    file: File,
    _chain: Vec<File>,
    _ancestors: Vec<File>,
    intent: MoveRecovery,
}

fn identity(file: &File) -> Result<(u64, u64), Refused> {
    let id = stable_id_string(file).map_err(|_| Refused::Pin)?;
    let (volume, index) = id.split_once(':').ok_or(Refused::Pin)?;
    Ok((
        volume.parse().map_err(|_| Refused::Pin)?,
        index.parse().map_err(|_| Refused::Pin)?,
    ))
}

/// A private NTFS sibling bound to one backend and source parent.
/// Clones share the journal, not open filesystem handles or a source pin.
#[derive(Clone)]
pub struct MoveRetention {
    store: Arc<JobStore>,
    backend: BackendId,
    parent: String,
    leaf: String,
    directory: StableId,
}

fn with_parent<T>(
    store: &JobStore,
    pin: &LocalMoveSourcePin,
    action: impl FnOnce(&File, String) -> std::io::Result<T>,
) -> Result<T, Refused> {
    if !store.is_file_backed() {
        return Err(Refused::Journal);
    }
    if pin.is_ancestors_released()
        || pin.with_file(stable_id_string).map_err(|_| Refused::Pin)? != pin.stable_id.0
    {
        return Err(Refused::Pin);
    }
    pin.with_parent(|parent| action(parent, stable_id_string(parent)?))
        .map_err(|_| Refused::Pin)
}

impl MoveRetention {
    /// Blocking: create a new private sibling, never adopt an existing one.
    /// Propagate failure: omitting retention requests a different operation.
    /// Keep the pin live and pass the pinned object to the retained relay.
    /// Release it yourself afterwards, even if provisioning or admission fails.
    /// Each move rechecks the directory against its own live source pin.
    /// The caller owns the directory's lifetime, including after a failed
    /// creation check; dropping this configuration never removes anything.
    pub fn provision(
        store: Arc<JobStore>,
        object: &ObjectRef,
        backend: &BackendId,
        leaf: &str,
    ) -> Result<Self, Refused> {
        let pin = require_move_source_pin(object, backend).map_err(|_| Refused::Pin)?;
        let (parent, directory) = with_parent(&store, pin, |parent, id| {
            Ok((id, RecoverySibling::create_directory(parent, leaf)?))
        })?;
        Ok(Self {
            store,
            backend: backend.clone(),
            parent,
            leaf: leaf.into(),
            directory,
        })
    }

    /// Best-effort removal of the exact sibling this configuration
    /// created, after a definite failure before any durable record could
    /// refer to it. The directory identity is re-verified under the live
    /// source pin, no journal row may reference it, and it must still be
    /// empty; deletion is bound to the verified directory handle, never
    /// to its path. Anything else (drained pin, recorded row, non-empty
    /// or unverifiable directory) is preserved untouched.
    pub fn discard_if_empty(&self, object: &ObjectRef) -> bool {
        let pin = match require_move_source_pin(object, &self.backend) {
            Ok(pin) => pin,
            Err(_) => return false,
        };
        let Some((volume, index)) = self
            .directory
            .0
            .split_once(':')
            .and_then(|(volume, index)| {
                Some((volume.parse::<u64>().ok()?, index.parse::<u64>().ok()?))
            })
        else {
            return false;
        };
        match self.store.move_recovery_referenced(volume, index) {
            // A failed lookup must preserve the directory, like a row
            // that still refers to it.
            Err(_) | Ok(true) => return false,
            Ok(false) => {}
        }
        let leaf = self.leaf.clone();
        let expected = self.directory.clone();
        let removed = with_parent(&self.store, pin, |parent, _| {
            RecoverySibling::discard_if_empty(parent, Path::new(&leaf), &expected)
        });
        matches!(removed, Ok(true))
    }
}

impl Reservation {
    pub fn prepare(
        config: MoveRetention,
        object: &ObjectRef,
        backend: &BackendId,
    ) -> Result<Self, Refused> {
        let pin = require_move_source_pin(object, backend).map_err(|_| Refused::Pin)?;
        let source = Source(local_move_pin(object).ok_or(Refused::Pin)?.clone());
        let sibling = with_parent(&config.store, pin, |parent, id| {
            if config.backend != *backend || config.parent != id {
                return Err(std::io::Error::other("retention scope mismatch"));
            }
            RecoverySibling::hold(parent, Path::new(&config.leaf), &config.directory)
        })?;
        Ok(Self {
            source,
            store: config.store,
            sibling: Some(sibling),
        })
    }

    /// Close the held sibling directory handle without releasing the
    /// source pin. Failure cleanup opens the sibling for disposition,
    /// which the held handle's sharing mode would refuse while it is
    /// open; the pin stays live so cleanup can still verify the
    /// parent by identity. The reservation can no longer retain.
    pub fn release_sibling(&mut self) {
        drop(self.sibling.take());
    }

    pub fn matches(&self, object: &ObjectRef) -> bool {
        let pin = &self.source.0;
        object.key == pin.key && local_move_pin(object).is_some_and(|other| Arc::ptr_eq(pin, other))
    }

    pub fn take(self, verified: &ObjectRef) -> Result<Pending, Refused> {
        let pin = &self.source.0;
        if !self.matches(verified) {
            return Err(Refused::Pin);
        }
        // Drain even a partial pin. A concurrent release can only deny
        // the handoff, never invalidate handles already taken.
        let (Some(file), Some(chain), Some(ancestors)) =
            (pin.take_file(), pin.take_chain(), pin.take_ancestors())
        else {
            return Err(Refused::Pin);
        };
        let (volume, source) = identity(&file)?;
        if windows_file_id(volume, source) != pin.stable_id {
            return Err(Refused::Pin);
        }
        let parent = chain.last().ok_or(Refused::Pin)?;
        let sibling = self.sibling.as_ref().ok_or(Refused::Pin)?;
        let (original_volume, original_parent) = identity(parent)?;
        let (recovery_volume, recovery_parent) = identity(sibling.directory())?;
        if volume != original_volume || volume != recovery_volume {
            return Err(Refused::Pin);
        }
        // Use the physical GUID paths under the retained ancestry, not a
        // lexical root alias. The pin rejects invalid UTF-16, never repairs it.
        let path = |handle| {
            final_path_by_handle(handle)
                .map(PathBuf::from)
                .map_err(|_| Refused::Pin)
        };
        let original = path(&file)?;
        let retained = path(sibling.directory())?.join(sibling.name());
        let intent = MoveRecovery {
            recovery_id: sibling.name().into(),
            original_path: MoveRecovery::locator(&original),
            retained_path: MoveRecovery::locator(&retained),
            volume,
            original_parent,
            recovery_parent,
            source,
        };
        intent.paths().map_err(|_| Refused::Pin)?;
        validate_recovery_locations(&original, &retained, &intent.recovery_id)
            .map_err(|_| Refused::Pin)?;
        Ok(Pending {
            file,
            reservation: self,
            _chain: chain,
            _ancestors: ancestors,
            intent,
        })
    }
}

impl Pending {
    /// Blocking. The writer must acknowledge this exact, fresh intent
    /// before the same file handle can change names.
    pub fn retain(mut self) -> Result<String, Refused> {
        self.record()?;
        let sibling = self.reservation.sibling.take().ok_or(Refused::Rename)?;
        sibling
            .rename_no_replace(&self.file)
            .map_err(|_| Refused::Rename)?;
        Ok(self.intent.recovery_id)
    }

    fn record(&self) -> Result<(), Refused> {
        self.reservation
            .store
            .insert_move_recovery(&self.intent)
            .map_err(|_| Refused::Journal)
    }
}

/// Windows-only retained Move proposal: pin the source, preview the
/// escaped physical source, the reserved destination and a random
/// recovery sibling directory without creating it. Single use: `confirm`
/// consumes the proposal, `Drop` releases the pin and the reservation.
/// No resume, reuse or implicit fallback.
#[cfg(windows)]
pub struct RetainedMoveProposal {
    pub(crate) source: std::sync::Arc<iris_backends::localfs::adapter::LocalFsAdapter>,
    pub(crate) pinned: ObjectRef,
    pub(crate) store: std::sync::Arc<JobStore>,
    pub(crate) reservation: MoveDestinationReservation,
    pub(crate) source_physical: PathBuf,
    pub(crate) destination_physical: PathBuf,
    pub(crate) recovery_leaf: String,
    pub(crate) recovery_physical: PathBuf,
}

#[cfg(windows)]
impl RetainedMoveProposal {
    /// Pin `unpinned` through the real adapter, then derive the escaped
    /// review paths and a random sibling leaf inside `spawn_blocking`.
    /// The sibling directory is only previewed, never created here.
    /// Takes ownership of `destination` even on failure: when no proposal
    /// is returned it is dropped, releasing the held parent. If pinning
    /// succeeded but a later step fails, the pin is released explicitly
    /// before returning; dropping the `Arc` alone is only the backstop.
    pub async fn propose(
        source: std::sync::Arc<iris_backends::localfs::adapter::LocalFsAdapter>,
        unpinned: &ObjectRef,
        store: std::sync::Arc<JobStore>,
        destination: MoveDestinationReservation,
    ) -> Result<Self, iris_core_domain::types::error::BackendError> {
        use iris_backends::localfs::move_pin::local_move_pin;
        use iris_core_domain::backend_adapter::BackendAdapter;
        use iris_core_domain::types::error::BackendError;
        if !store.is_file_backed() {
            return Err(BackendError::Unsupported {
                operation: "retained move proposal requires a file-backed journal",
            });
        }
        if local_move_pin(unpinned).is_some() {
            return Err(BackendError::Unsupported {
                operation: "retained move proposal requires an unpinned source",
            });
        }
        let pinned = source.pin_move_source(unpinned).await?;
        // Explicit-release guard for every post-pin failure path below.
        // On success it is simply dropped; the proposal owns the pin.
        let pin_guard = local_move_pin(&pinned).cloned();
        let backend = pinned.key.backend_id.clone();
        let run = move || -> Result<
                (
                    ObjectRef,
                    MoveDestinationReservation,
                    PathBuf,
                    PathBuf,
                    String,
                    PathBuf,
                ),
                BackendError,
            > {
                let pin = require_move_source_pin(&pinned, &backend).map_err(|_| {
                    BackendError::Unsupported {
                        operation: "retained move proposal lost its pin",
                    }
                })?;
                let source_physical = pin
                    .with_file(|file| final_path_by_handle(file))
                    .map(PathBuf::from)
                    .map_err(|error| BackendError::Internal(Box::new(error)))?;
                let parent_physical = pin
                    .with_parent(|parent| final_path_by_handle(parent))
                    .map(PathBuf::from)
                    .map_err(|error| BackendError::Internal(Box::new(error)))?;
                let destination_physical = destination.physical_path().to_owned();
                let leaf =
                    iris_backends::localfs::move_pin::windows::new_recovery_name()
                        .map_err(|error| BackendError::Internal(Box::new(error)))?;
                let recovery_physical = parent_physical.join(&leaf);
                Ok((
                    pinned,
                    destination,
                    source_physical,
                    destination_physical,
                    leaf,
                    recovery_physical,
                ))
            };
        let outcome = tokio::task::spawn_blocking(run).await;
        let (
            pinned,
            destination,
            source_physical,
            destination_physical,
            recovery_leaf,
            recovery_physical,
        ) = match outcome {
            Ok(Ok(parts)) => parts,
            Ok(Err(error)) => {
                if let Some(pin) = &pin_guard {
                    pin.release_all();
                }
                return Err(error);
            }
            Err(error) => {
                if let Some(pin) = &pin_guard {
                    pin.release_all();
                }
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    error.to_string(),
                ))));
            }
        };
        Ok(Self {
            source,
            pinned,
            store,
            reservation: destination,
            source_physical,
            destination_physical,
            recovery_leaf,
            recovery_physical,
        })
    }

    pub fn set_stage_transport(
        &mut self,
        transport: impl iris_backends::localfs::adapter::StageTransport + 'static,
    ) {
        self.reservation.set_stage_transport(transport);
    }

    /// Escaped physical source, reserved destination and previewed
    /// recovery sibling directory. Nothing here is created or locked
    /// beyond the proposal itself.
    pub fn review(&self) -> (&Path, &Path, &Path) {
        (
            &self.source_physical,
            &self.destination_physical,
            &self.recovery_physical,
        )
    }
}

#[cfg(windows)]
impl Drop for RetainedMoveProposal {
    fn drop(&mut self) {
        if let Some(pin) = local_move_pin(&self.pinned) {
            pin.release_all();
        }
    }
}

#[cfg(test)]
mod tests;
