//! Journaled local move retention prototype and explicit recovery.
#[cfg(windows)]
use iris_backends::localfs::move_pin::windows::{discard_recovery_file, RecoveryDiscard};
use iris_backends::localfs::{
    move_pin::{validate_recovery_locations, windows::hold_recovery_file, RecoveryFileProof},
    stable_id::windows_file_id,
};
use iris_jobstore::{
    repository::{JobStoreError, MoveRecovery},
    writer_task::JobStore,
};

/// Holds the recorded file and ancestry until dropped. Neither variant says
/// anything about the other name or authorizes replacing it.
pub enum HeldLocation {
    Retained(RecoveryFileProof),
    Original(RecoveryFileProof),
}

/// `None` means no proof, not that the file is absent. The journal is
/// rechecked under the hold but may change after that observation.
pub fn locate(store: &JobStore, id: &str) -> Result<Option<HeldLocation>, JobStoreError> {
    if !store.is_file_backed() {
        return Ok(None);
    }
    let Some(intent) = store.move_recovery(id)? else {
        return Ok(None);
    };
    locate_current(store, &intent)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifiedLocation {
    Original,
    Retained,
}

/// Blocking, read-only observation of the selected snapshot. Release all
/// handles here: the result is neither a live pin nor proof of absence.
pub fn check_selected(store: &JobStore, selected: &MoveRecovery) -> Option<VerifiedLocation> {
    if !selected_on_disk(store, selected) {
        return None;
    }
    Some(match locate_current(store, selected).ok()?? {
        HeldLocation::Original(_) => VerifiedLocation::Original,
        HeldLocation::Retained(_) => VerifiedLocation::Retained,
    })
}

// Only called with a row just observed in the file-backed journal.
fn locate_current(
    store: &JobStore,
    intent: &MoveRecovery,
) -> Result<Option<HeldLocation>, JobStoreError> {
    let id = &intent.recovery_id;
    let (original, retained) = intent.paths()?;
    if validate_recovery_locations(&original, &retained, id).is_err() {
        return Ok(None);
    }
    let held = hold(intent, &retained, intent.recovery_parent)
        .map(HeldLocation::Retained)
        .or_else(|| hold(intent, &original, intent.original_parent).map(HeldLocation::Original));
    if held.is_some() && store.move_recovery(id)?.as_ref() != Some(intent) {
        return Ok(None);
    }
    Ok(held)
}

fn hold(intent: &MoveRecovery, path: &std::path::Path, parent: u64) -> Option<RecoveryFileProof> {
    hold_recovery_file(
        path.parent()?,
        path.file_name()?.as_ref(),
        &windows_file_id(intent.volume, parent),
        &windows_file_id(intent.volume, intent.source),
    )
    .ok()
}

fn selected_on_disk(store: &JobStore, selected: &MoveRecovery) -> bool {
    store.is_file_backed()
        && matches!(store.move_recovery(&selected.recovery_id), Ok(Some(row)) if row == *selected)
}

/// Blocking, no-replace restore of a confirmed selection. False means the
/// rename was not confirmed; neither outcome clears the journal entry.
#[cfg(windows)]
pub fn restore_selected(store: &JobStore, selected: &MoveRecovery) -> bool {
    retention::restore(store, selected).is_ok()
}

/// Blocking, explicit removal of just the verified record. On false the
/// outcome is unknown: flush the writer and reload before retrying.
#[cfg(windows)]
pub fn clear_selected(store: &JobStore, selected: &MoveRecovery) -> bool {
    retention::acknowledge(store, selected).is_ok()
}

/// Blocking, identity-bound discard of the retained original. True means the
/// journal row is gone; neither outcome touches the destination.
#[cfg(windows)]
pub fn discard_selected(store: &JobStore, selected: &MoveRecovery) -> bool {
    retention::discard(store, selected).is_ok()
}

// Not wired into method selection or disposition. No path mutation fallback
// exists on other platforms.
#[cfg(windows)]
pub(crate) mod retention {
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

    /// Resolve only the selected row, never either file. Transfer the pin
    /// to the writer: even after a reply timeout it may still remove the row.
    /// On journal error, drain the writer and reload rather than assume failure.
    pub(crate) fn acknowledge(store: &JobStore, selected: &MoveRecovery) -> Result<(), Refused> {
        if !selected_on_disk(store, selected) {
            return Err(Refused::Journal);
        }
        let (original, retained) = selected.paths().map_err(|_| Refused::Journal)?;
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
        if !selected_on_disk(store, selected) {
            return Err(Refused::Journal);
        }
        let (original, retained) = selected.paths().map_err(|_| Refused::Journal)?;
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
        if !selected_on_disk(store, selected) {
            return Err(Refused::Journal);
        }
        let (original, retained) = selected.paths().map_err(|_| Refused::Journal)?;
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
            let Some((volume, index)) =
                self.directory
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
            object.key == pin.key
                && local_move_pin(object).is_some_and(|other| Arc::ptr_eq(pin, other))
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
    mod tests {
        use super::*;
        use iris_backends::localfs::{adapter::LocalFsAdapter, stable_id::get_stable_id};
        use iris_core_domain::{backend_adapter::BackendAdapter, types::object::ObjectKey};
        use std::fs;

        // Independently inspect the existing folder; edit only for negative fixtures.
        fn fixture_acl(root: &Path, descriptor: &str, set: bool) -> bool {
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", r#"
                    $ErrorActionPreference = 'Stop'
                    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
                    $sddl = $env:IRIS_SDDL.Replace('USER', $identity.User.Value)
                    if ($sddl.StartsWith('O:BA')) {
                        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
                        if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
                            if ($env:RUNNER_ENVIRONMENT -eq 'github-hosted') { throw 'Expected enabled Administrators' }
                            exit 77
                        }
                    }
                    $acl = [Security.AccessControl.DirectorySecurity]::new()
                    $acl.SetSecurityDescriptorSddlForm($sddl, 'Owner,Access')
                    $path = $env:IRIS_FIXTURE
                    if ($env:IRIS_EDIT -eq '1') {
                        [IO.Directory]::SetAccessControl($path, $acl)
                    }
                    # Ignore only the auto-inherited control bit, not protection or ACE flags.
                    $actual = [IO.Directory]::GetAccessControl($path).GetSecurityDescriptorSddlForm('Owner,Access')
                    if ($actual.Replace('D:PAI', 'D:P') -ne $acl.GetSecurityDescriptorSddlForm('Owner,Access')) {
                        throw 'Unexpected recovery directory owner or DACL'
                    }
                "#])
                .env("IRIS_FIXTURE", root.join(r"nested\saved"))
                .env("IRIS_SDDL", descriptor)
                .env("IRIS_EDIT", if set { "1" } else { "0" })
                .output().unwrap();
            if output.status.code() == Some(77) {
                return false;
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            true
        }

        async fn capture(root: &Path) -> (LocalFsAdapter, BackendId, ObjectRef) {
            let backend = BackendId("local".into());
            let adapter = LocalFsAdapter::new(root.into(), backend.clone());
            let dir = ObjectRef {
                key: ObjectKey {
                    backend_id: backend.clone(),
                    stable_id: StableId("nested".into()),
                },
                display_path: "nested".into(),
                parent_stable_id: None,
                local_path_is_lossy: false,
                context: None,
            };
            let page = adapter.list_names(&dir, None).await.unwrap();
            let entry = page
                .entries
                .iter()
                .map(iris_core_domain::types::list::ListedEntry::name)
                .find(|n| n.name == "原本")
                .unwrap();
            let object = adapter.pin_move_source(&entry.object_ref).await.unwrap();
            (adapter, backend, object)
        }

        async fn create(root: &Path) -> std::io::Result<StableId> {
            let (_, backend, object) = capture(root).await;
            require_move_source_pin(&object, &backend)
                .unwrap()
                .with_parent(|parent| RecoverySibling::create_directory(parent, "saved"))
        }

        async fn setup() -> (tempfile::TempDir, StableId) {
            let temp = tempfile::tempdir().unwrap();
            fs::create_dir(temp.path().join("nested")).unwrap();
            fs::write(temp.path().join(r"nested\原本"), b"original").unwrap();
            let id = create(temp.path()).await.unwrap();
            (temp, id)
        }

        // Negative fixtures also need to inject invalid IDs, ACLs and stores.
        fn fixture(store: &Arc<JobStore>, root: &Path, leaf: &str, id: &StableId) -> MoveRetention {
            MoveRetention {
                store: store.clone(),
                backend: BackendId("local".into()),
                parent: get_stable_id(&root.join("nested")).unwrap().0,
                leaf: leaf.into(),
                directory: id.clone(),
            }
        }

        async fn try_pin(
            store: &Arc<JobStore>,
            root: &Path,
            sibling: &str,
            id: &StableId,
        ) -> Result<Pending, Refused> {
            let (_, backend, object) = capture(root).await;
            Reservation::prepare(fixture(store, root, sibling, id), &object, &backend)?
                .take(&object)
        }

        async fn pin(store: &Arc<JobStore>, root: &Path, id: &StableId) -> Pending {
            try_pin(store, root, "saved", id).await.unwrap()
        }

        #[tokio::test]
        async fn localfs_pinned_move_rejects_invalid_handoff() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let store = Arc::new(JobStore::open(&root.join("jobs.sqlite")).unwrap());
            let prepare = |object: &ObjectRef, backend: &BackendId| {
                Reservation::prepare(fixture(&store, root, "saved", &saved), object, backend)
            };
            let refused = |object: &ObjectRef, backend: &BackendId| {
                assert!(matches!(prepare(object, backend), Err(Refused::Pin)));
            };
            let (_, backend, object) = capture(root).await;
            let mut foreign = fixture(&store, root, "saved", &saved);
            foreign.backend = BackendId("other".into());
            assert!(matches!(
                Reservation::prepare(foreign, &object, &backend),
                Err(Refused::Pin)
            ));

            let (_, backend, object) = capture(root).await;
            let reservation = prepare(&object, &backend).unwrap();
            let (other, _) = setup().await;
            let (_, _, mut different) = capture(other.path()).await;
            // A matching entry key cannot substitute for the reserved pin.
            different.key = object.key.clone();
            assert!(matches!(reservation.take(&different), Err(Refused::Pin)));
            assert!(require_move_source_pin(&object, &backend)
                .unwrap()
                .is_fully_released());
            let (adapter, backend, object) = capture(root).await;
            let mut wrong = object.clone();
            wrong.key.stable_id = saved.clone();
            refused(&wrong, &backend);
            refused(&object, &BackendId("other".into()));
            adapter.release_move_source_pin(&object).await.unwrap();
            refused(&object, &backend);

            let (_, backend, object) = capture(root).await;
            let pin = require_move_source_pin(&object, &backend).unwrap();
            let provision = |store| MoveRetention::provision(store, &object, &backend, "new");
            assert!(matches!(
                provision(Arc::new(JobStore::open_in_memory().unwrap())),
                Err(Refused::Journal)
            ));
            drop(pin.take_ancestors().unwrap());
            assert!(matches!(provision(store.clone()), Err(Refused::Pin)));
            assert!(!root.join("nested/new").try_exists().unwrap());
            refused(&object, &backend);
            assert!(pin.is_fully_released());

            let (_, backend, object) = capture(root).await;
            let reservation = prepare(&object, &backend).unwrap();
            let pin = require_move_source_pin(&object, &backend).unwrap();
            drop(pin.take_chain().unwrap());
            assert!(matches!(reservation.take(&object), Err(Refused::Pin)));
            assert!(pin.is_fully_released());
            assert!(store.move_recoveries(None, 1).unwrap().is_empty());

            // Preserve all real handles but substitute another native identity.
            use iris_backends::localfs::move_pin::{pinned_context, windows::create_pin};
            let (_, backend, object) = capture(root).await;
            let pin = require_move_source_pin(&object, &backend).unwrap();
            let inconsistent = create_pin(
                object.key.clone(),
                saved.clone(),
                pin.take_ancestors().unwrap(),
                pin.take_chain().unwrap(),
                pin.take_file().unwrap(),
            );
            refused(&pinned_context(&object, inconsistent), &backend);
        }

        #[tokio::test]
        async fn localfs_pinned_move_checks_directory_at_pin_and_retention() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let store = Arc::new(JobStore::open(&root.join("jobs.sqlite")).unwrap());
            fixture_acl(root, "O:USERD:P(A;OICI;FA;;;USER)", false);
            assert!(create(root).await.is_err());
            fs::create_dir(root.join(r"nested\ordinary")).unwrap();
            assert!(matches!(
                try_pin(
                    &store,
                    root,
                    "ordinary",
                    &get_stable_id(&root.join(r"nested\ordinary")).unwrap()
                )
                .await,
                Err(Refused::Pin)
            ));

            // Change only the trustee or only the owner. Keep saved empty
            // until we restore the private descriptor below.
            use std::os::windows::fs::OpenOptionsExt;
            for descriptor in ["O:USERD:P(A;;FA;;;WD)", "O:BAD:P(A;;FA;;;OW)"] {
                if !fixture_acl(root, descriptor, true) {
                    continue;
                }
                assert!(create(root).await.is_err());
                assert!(fixture_acl(root, descriptor, false));
                // Match rename_directory: access denial must not explain refusal.
                fs::OpenOptions::new()
                    .access_mode(0x8000_0002) // GENERIC_READ | FILE_ADD_FILE
                    .share_mode(3) // read and write
                    .custom_flags(0x0220_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                    .open(root.join(r"nested\saved"))
                    .unwrap();
                assert!(matches!(
                    try_pin(&store, root, "saved", &saved).await,
                    Err(Refused::Pin)
                ));
            }
            fixture_acl(root, "O:USERD:P(A;;FA;;;OW)", true);
            let pending = pin(&store, root, &saved).await;
            let intent = pending.intent.clone();

            fixture_acl(root, "O:USERD:P(A;;FA;;;USER)(A;;FR;;;S-1-0-0)", true);
            assert_eq!(pending.retain(), Err(Refused::Rename));
            assert!(matches!(
                try_pin(&store, root, "saved", &saved).await,
                Err(Refused::Pin)
            ));
            let (original, retained) = intent.paths().unwrap();
            assert_eq!(fs::read(original).unwrap(), b"original");
            assert!(!retained.try_exists().unwrap());
            acknowledge(&store, &intent).unwrap();
        }

        #[tokio::test]
        async fn localfs_pinned_move_requires_fresh_durable_ack() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let root_id = get_stable_id(root).unwrap();
            let relative = Path::new(r"nested\原本");
            assert!(matches!(
                try_pin(&store, root, "saved", &root_id).await,
                Err(Refused::Pin)
            ));
            let memory = Arc::new(JobStore::open_in_memory().unwrap());
            assert!(matches!(
                try_pin(&memory, root, "saved", &saved).await,
                Err(Refused::Journal)
            ));
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.record().unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(acknowledge(&store, &pending.intent), Err(Refused::Pin));
            drop(pending); // interrupted just after acknowledgement
            drop(store);
            let store = Arc::new(JobStore::open(&db).unwrap());
            assert!(matches!(
                locate(&store, &id).unwrap(),
                Some(HeldLocation::Original(_))
            ));
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let alias = MoveRecovery {
                original_path: MoveRecovery::locator(&root.join(relative)),
                ..selected.clone()
            };
            assert_eq!(acknowledge(&store, &alias), Err(Refused::Journal));
            let next = pin(&store, root, &saved).await;
            assert_ne!(next.intent.recovery_id, id);
            next.record().unwrap();
            assert_eq!(next.retain(), Err(Refused::Journal));
            assert_eq!(store.move_recoveries(None, 3).unwrap().len(), 2);
            acknowledge(&store, &selected).unwrap();
            drop(store);
            let store = JobStore::open(&db).unwrap();
            assert!(store.move_recovery(&id).unwrap().is_none());
            assert_eq!(store.move_recoveries(None, 3).unwrap().len(), 1);
            store.insert_move_recovery(&alias).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(acknowledge(&store, &alias), Err(Refused::Pin));
            assert!(selected_on_disk(&store, &alias));
            // A malformed unused location must also prevent an original pin.
            store.remove_move_recovery(&alias, ()).unwrap();
            let bad = MoveRecovery {
                retained_path: MoveRecovery::locator(&root.join("nested/saved").join(&id)),
                ..selected
            };
            store.insert_move_recovery(&bad).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(acknowledge(&store, &bad), Err(Refused::Pin));
            assert!(selected_on_disk(&store, &bad));
            assert_eq!(fs::read(root.join(r"nested\原本")).unwrap(), b"original");
        }

        #[tokio::test]
        async fn localfs_pinned_move_restore_after_restart() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            use tokio::io::AsyncReadExt;
            let (adapter, backend, object) = capture(root).await;
            let store = Arc::new(JobStore::open(&db).unwrap());
            let prepare =
                || Reservation::prepare(fixture(&store, root, "saved", &saved), &object, &backend);
            let reservation = prepare().unwrap();
            let mut bytes = Vec::new();
            adapter
                .read(&object, None)
                .await
                .unwrap()
                .stream
                .read_to_end(&mut bytes)
                .await
                .unwrap();
            assert_eq!(bytes, b"original");
            use std::os::windows::io::AsRawHandle;
            let handle = require_move_source_pin(&object, &backend)
                .unwrap()
                .with_file(|f| Ok(f.as_raw_handle()))
                .unwrap();
            let pending = reservation.take(&object).unwrap();
            assert_eq!(pending.file.as_raw_handle(), handle);
            assert!(matches!(prepare(), Err(Refused::Pin)));
            adapter.release_move_source_pin(&object).await.unwrap();
            assert!(fs::rename(root.join(r"nested\原本"), root.join("other")).is_err());
            let id = pending.retain().unwrap();
            drop(store);
            let store = JobStore::open(&db).unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            assert_eq!(
                check_selected(&store, &selected),
                Some(VerifiedLocation::Retained)
            );
            assert!(selected_on_disk(&store, &selected));
            // Same ID, still a valid pin at the retained location, but not
            // the inspected row. Neither selection may follow the other.
            let changed = MoveRecovery {
                original_path: MoveRecovery::locator(
                    &selected.paths().unwrap().0.with_file_name("another"),
                ),
                ..selected.clone()
            };
            assert_eq!(check_selected(&store, &changed), None);
            store.remove_move_recovery(&selected, ()).unwrap();
            store.insert_move_recovery(&changed).unwrap();
            assert_eq!(check_selected(&store, &selected), None);
            store.remove_move_recovery(&changed, ()).unwrap();
            store.insert_move_recovery(&selected).unwrap();
            let (original, retained) = selected.paths().unwrap();
            let stream = |path: &Path| {
                let mut name = path.as_os_str().to_owned();
                name.push(":late");
                PathBuf::from(name)
            };
            assert_eq!(acknowledge(&store, &selected), Err(Refused::Pin));
            // Even a matching retained file cannot authorize an alias for
            // the recorded destination.
            store.remove_move_recovery(&selected, ()).unwrap();
            let alias = MoveRecovery {
                original_path: MoveRecovery::locator(&root.join(r"nested\原本")),
                ..selected.clone()
            };
            store.insert_move_recovery(&alias).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(restore(&store, &alias), Err(Refused::Pin));
            assert!(selected_on_disk(&store, &alias));
            store.remove_move_recovery(&alias, ()).unwrap();
            store.insert_move_recovery(&selected).unwrap();
            // A later directory ACL change must not strand an existing file.
            fixture_acl(root, "O:USERD:P(A;;FA;;;USER)(A;;FR;;;S-1-0-0)", true);
            fs::write(stream(&retained), b"extra").unwrap();
            // Preserve the recovery directory and file IDs under a different
            // original parent at the same spelling.
            fs::rename(root.join("nested"), root.join("old")).unwrap();
            fs::create_dir(root.join("nested")).unwrap();
            fs::rename(root.join(r"old\saved"), root.join(r"nested\saved")).unwrap();
            assert_eq!(restore(&store, &selected), Err(Refused::Pin));
            assert!(!original.try_exists().unwrap());
            fs::rename(root.join(r"nested\saved"), root.join(r"old\saved")).unwrap();
            fs::rename(root.join("nested"), root.join("other")).unwrap();
            fs::rename(root.join("old"), root.join("nested")).unwrap();

            fs::write(&original, b"occupied").unwrap();
            assert_eq!(restore(&store, &selected), Err(Refused::Rename));
            assert_eq!(acknowledge(&store, &selected), Err(Refused::Pin));
            assert!(selected_on_disk(&store, &selected));
            assert_eq!(fs::read(&original).unwrap(), b"occupied");
            fs::rename(&original, root.join("occupied")).unwrap();
            store.remove_move_recovery(&selected, ()).unwrap();
            assert_eq!(restore(&store, &selected), Err(Refused::Journal));
            assert_eq!(fs::read(&retained).unwrap(), b"original");
            store.insert_move_recovery(&selected).unwrap();
            restore(&store, &selected).unwrap();
            assert!(!retained.try_exists().unwrap());
            assert!(selected_on_disk(&store, &selected));
            assert!(matches!(
                locate(&store, &id).unwrap(),
                Some(HeldLocation::Original(_))
            ));
            assert_eq!(
                check_selected(&store, &selected),
                Some(VerifiedLocation::Original)
            );
            assert_eq!(restore(&store, &selected), Err(Refused::Pin));
            acknowledge(&store, &selected).unwrap();
            drop(store);
            assert!(JobStore::open(&db)
                .unwrap()
                .move_recovery(&id)
                .unwrap()
                .is_none());
            assert_eq!(fs::read(&original).unwrap(), b"original");
            assert_eq!(fs::read(stream(&original)).unwrap(), b"extra");
        }

        #[tokio::test]
        async fn localfs_pinned_move_retention_collision_and_restart() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let collision = pending.intent.clone();
            let (original, occupied) = collision.paths().unwrap();
            fs::write(&occupied, b"occupied").unwrap();
            assert_eq!(pending.retain(), Err(Refused::Rename));
            assert!(
                store
                    .move_recovery(&collision.recovery_id)
                    .unwrap()
                    .as_ref()
                    == Some(&collision)
            );
            assert_eq!(fs::read(&occupied).unwrap(), b"occupied");
            assert_eq!(fs::read(&original).unwrap(), b"original");
            assert!(matches!(
                locate(&store, &collision.recovery_id).unwrap(),
                Some(HeldLocation::Original(_))
            ));
            let id = pin(&store, root, &saved).await.retain().unwrap();
            assert!(!original.try_exists().unwrap());
            drop(store);
            fs::write(&original, b"replacement").unwrap();
            let store = JobStore::open(&db).unwrap();
            let intent = store.move_recovery(&id).unwrap().unwrap();
            let (_, retained) = intent.paths().unwrap();
            let proof = locate(&store, &id).unwrap();
            assert!(matches!(proof, Some(HeldLocation::Retained(_))));
            assert!(fs::rename(&retained, root.join("other")).is_err());
            drop(proof);
            assert!(locate(&store, &collision.recovery_id).unwrap().is_none());
            assert!(store.move_recovery(&id).unwrap().as_ref() == Some(&intent));
            store.remove_move_recovery(&intent, ()).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            let stale = MoveRecovery {
                source: identity(&File::open(&occupied).unwrap()).unwrap().1,
                ..intent
            };
            store.insert_move_recovery(&stale).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(fs::read(original).unwrap(), b"replacement");
            assert_eq!(fs::read(retained).unwrap(), b"original");
        }

        #[tokio::test]
        async fn localfs_pinned_move_discard_after_restart() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.retain().unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let (original, retained) = selected.paths().unwrap();
            assert!(!original.try_exists().unwrap());
            assert_eq!(fs::read(&retained).unwrap(), b"original");
            // Stand-in for the Move copy: discard must never touch it.
            let destination = root.join("destination.bin");
            fs::write(&destination, b"original").unwrap();
            drop(store);
            let store = JobStore::open(&db).unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            assert_eq!(
                check_selected(&store, &selected),
                Some(VerifiedLocation::Retained)
            );
            assert!(discard_selected(&store, &selected));
            assert!(!retained.try_exists().unwrap());
            assert_eq!(fs::read(&destination).unwrap(), b"original");
            // Finished ownership: the resolved row takes its now-empty
            // sibling with it.
            assert!(!root.join(r"nested\saved").try_exists().unwrap());
            assert!(store.move_recovery(&id).unwrap().is_none());
        }

        #[tokio::test]
        async fn localfs_pinned_move_discard_absent_after_manual_deletion() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.retain().unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let (_, retained) = selected.paths().unwrap();
            fs::remove_file(&retained).unwrap();
            // Stand-in for the Move copy: discard must never touch it.
            let destination = root.join("destination.bin");
            fs::write(&destination, b"original").unwrap();
            assert!(discard_selected(&store, &selected));
            assert!(!retained.try_exists().unwrap());
            assert_eq!(fs::read(&destination).unwrap(), b"original");
            assert!(!root.join(r"nested\saved").try_exists().unwrap());
            assert!(store.move_recovery(&id).unwrap().is_none());
        }

        #[tokio::test]
        async fn localfs_pinned_move_discard_preserves_nonempty_sibling() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.retain().unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let (_, retained) = selected.paths().unwrap();
            let sibling = retained.parent().unwrap().to_owned();
            fs::write(sibling.join("extra"), b"unrelated").unwrap();
            assert!(discard_selected(&store, &selected));
            // The row and the retained leaf are gone, but a sibling that
            // still contains files is left for the user.
            assert!(!retained.try_exists().unwrap());
            assert!(store.move_recovery(&id).unwrap().is_none());
            assert_eq!(fs::read(sibling.join("extra")).unwrap(), b"unrelated");
            assert!(sibling.is_dir());
        }

        #[tokio::test]
        async fn localfs_pinned_move_discard_preserves_sibling_with_second_row() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.retain().unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let (_, retained) = selected.paths().unwrap();
            // A second row still referencing the same sibling pins it:
            // the first discard resolves its own row but leaves the folder.
            // Its retained leaf differs (retained_path is unique) but lives
            // in the same sibling directory.
            // NTFS identities are near-sequential, so source + 1 can
            // collide with a parent identity, which paths() rejects.
            let mut peer_source = selected.source.wrapping_add(1);
            while peer_source == 0
                || peer_source == selected.source
                || peer_source == selected.original_parent
                || peer_source == selected.recovery_parent
            {
                peer_source = peer_source.wrapping_add(1);
            }
            let peer = MoveRecovery {
                recovery_id: format!("{id}-peer"),
                retained_path: iris_platform_integration::staging::encode_path(
                    &retained.parent().unwrap().join("peer.bin"),
                ),
                source: peer_source,
                ..selected.clone()
            };
            store.insert_move_recovery(&peer).unwrap();
            assert!(discard_selected(&store, &selected));
            assert!(store.move_recovery(&id).unwrap().is_none());
            assert!(store.move_recovery(&peer.recovery_id).unwrap().is_some());
            assert!(!retained.try_exists().unwrap());
            assert!(root.join(r"nested\saved").is_dir());
            store.remove_move_recovery(&peer, ()).unwrap();
        }

        #[tokio::test]
        async fn localfs_pinned_move_discard_preserves_substituted_file() {
            let (temp, saved) = setup().await;
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let pending = pin(&store, root, &saved).await;
            let id = pending.intent.recovery_id.clone();
            pending.retain().unwrap();
            let selected = store.move_recovery(&id).unwrap().unwrap();
            let (_, retained) = selected.paths().unwrap();
            assert_eq!(fs::read(&retained).unwrap(), b"original");
            fs::remove_file(&retained).unwrap();
            fs::write(&retained, b"substitute").unwrap();
            assert!(!discard_selected(&store, &selected));
            assert_eq!(fs::read(&retained).unwrap(), b"substitute");
            assert!(store.move_recovery(&id).unwrap().as_ref() == Some(&selected));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localfs_pinned_move_recovery_exact_disk_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = root.join("jobs.sqlite");
        let intent = MoveRecovery {
            recovery_id: "ab".into(),
            original_path: MoveRecovery::locator(&root.join("source")),
            retained_path: MoveRecovery::locator(&root.join("saved/ab")),
            volume: 1,
            original_parent: 2,
            recovery_parent: 3,
            source: u64::MAX,
        };
        JobStore::open(&db)
            .unwrap()
            .insert_move_recovery(&intent)
            .unwrap();
        let store = JobStore::open(&db).unwrap();
        assert!(store.move_recovery("a").unwrap().is_none());
        assert!(locate(&store, "a").unwrap().is_none());
        assert!(locate(&store, "ab").unwrap().is_none());
        assert!(selected_on_disk(&store, &intent));
        let memory = JobStore::open_in_memory().unwrap();
        assert!(!selected_on_disk(&memory, &intent));
        assert_eq!(check_selected(&memory, &intent), None);
        let stale = MoveRecovery {
            original_path: MoveRecovery::locator(&root.join("other")),
            ..intent
        };
        assert!(!selected_on_disk(&store, &stale));
        assert_eq!(check_selected(&store, &stale), None);
    }
}
