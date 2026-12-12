//! Journaled local move retention prototype and explicit recovery.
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

// Not wired into method selection or disposition. No path mutation fallback
// exists on other platforms.
#[cfg(windows)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod retention {
    use super::*;
    use iris_backends::localfs::move_pin::windows::{
        final_path_by_handle, pin_ntfs_regular_file, stable_id_string, RecoveryRestore,
        RecoverySibling,
    };
    use iris_core_domain::types::object::StableId;
    use std::{
        fs::File,
        path::{Path, PathBuf},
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
            .map_err(|_| Refused::Journal)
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

    // No clone, external release or cleanup: dropping at any point closes
    // handles only. In particular an ack error need not mean rollback.
    pub struct Pending {
        file: File,
        sibling: RecoverySibling,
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

    impl Pending {
        pub fn pin(
            root: &Path,
            root_id: &StableId,
            relative: &Path,
            expected: &StableId,
            recovery_dir: &Path,
            directory_id: &StableId,
        ) -> Result<Self, Refused> {
            // Do not let component normalization turn a directory spelling
            // into a file or an alternate stream into a base-file operation.
            let bytes = relative.as_os_str().as_encoded_bytes();
            if bytes.contains(&b':')
                || !relative
                    .file_name()
                    .is_some_and(|leaf| bytes.ends_with(leaf.as_encoded_bytes()))
            {
                return Err(Refused::Pin);
            }
            let (ancestors, chain, file) =
                pin_ntfs_regular_file(root, relative, expected, Some(root_id))
                    .map_err(|_| Refused::Pin)?;
            let parent = chain.last().ok_or(Refused::Pin)?;
            let sibling = RecoverySibling::hold(parent, recovery_dir, directory_id)
                .map_err(|_| Refused::Pin)?;
            let (volume, source) = identity(&file)?;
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
            Ok(Self {
                file,
                sibling,
                _chain: chain,
                _ancestors: ancestors,
                intent,
            })
        }

        /// Blocking. The writer must acknowledge this exact, fresh intent
        /// before the same file handle can change names.
        pub fn retain(self, store: Option<&JobStore>) -> Result<String, Refused> {
            self.record(store)?;
            self.sibling
                .rename_no_replace(&self.file)
                .map_err(|_| Refused::Rename)?;
            Ok(self.intent.recovery_id)
        }

        fn record(&self, store: Option<&JobStore>) -> Result<(), Refused> {
            store
                .filter(|s| s.is_file_backed())
                .ok_or(Refused::Journal)?
                .insert_move_recovery(&self.intent)
                .map_err(|_| Refused::Journal)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use iris_backends::localfs::stable_id::get_stable_id;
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

        fn create(root: &Path) -> std::io::Result<StableId> {
            let relative = Path::new(r"nested\原本");
            let (_ancestors, chain, _file) = pin_ntfs_regular_file(
                root,
                relative,
                &get_stable_id(&root.join(relative)).unwrap(),
                Some(&get_stable_id(root).unwrap()),
            )
            .unwrap();
            RecoverySibling::create_directory(chain.last().unwrap(), "saved")
        }

        fn setup() -> (tempfile::TempDir, StableId) {
            let temp = tempfile::tempdir().unwrap();
            fs::create_dir(temp.path().join("nested")).unwrap();
            fs::write(temp.path().join(r"nested\原本"), b"original").unwrap();
            let id = create(temp.path()).unwrap();
            (temp, id)
        }

        fn try_pin(root: &Path, sibling: &str, id: &StableId) -> Result<Pending, Refused> {
            let relative = Path::new(r"nested\原本");
            Pending::pin(
                root,
                &get_stable_id(root).unwrap(),
                relative,
                &get_stable_id(&root.join(relative)).unwrap(),
                Path::new(sibling),
                id,
            )
        }

        fn pin(root: &Path, id: &StableId) -> Pending {
            try_pin(root, "saved", id).unwrap()
        }

        #[test]
        fn localfs_pinned_move_checks_directory_at_pin_and_retention() {
            let (temp, saved) = setup();
            let root = temp.path();
            fixture_acl(root, "O:USERD:P(A;OICI;FA;;;USER)", false);
            assert!(create(root).is_err());
            fs::create_dir(root.join(r"nested\ordinary")).unwrap();
            assert!(matches!(
                try_pin(
                    root,
                    "ordinary",
                    &get_stable_id(&root.join(r"nested\ordinary")).unwrap()
                ),
                Err(Refused::Pin)
            ));

            // Change only the trustee or only the owner. Keep saved empty
            // until we restore the private descriptor below.
            use std::os::windows::fs::OpenOptionsExt;
            for descriptor in ["O:USERD:P(A;;FA;;;WD)", "O:BAD:P(A;;FA;;;OW)"] {
                if !fixture_acl(root, descriptor, true) {
                    continue;
                }
                assert!(create(root).is_err());
                assert!(fixture_acl(root, descriptor, false));
                // Match rename_directory: access denial must not explain refusal.
                fs::OpenOptions::new()
                    .access_mode(0x8000_0002) // GENERIC_READ | FILE_ADD_FILE
                    .share_mode(3) // read and write
                    .custom_flags(0x0220_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                    .open(root.join(r"nested\saved"))
                    .unwrap();
                assert!(matches!(try_pin(root, "saved", &saved), Err(Refused::Pin)));
            }
            fixture_acl(root, "O:USERD:P(A;;FA;;;OW)", true);
            let pending = pin(root, &saved);
            let intent = pending.intent.clone();
            let store = JobStore::open(&root.join("jobs.sqlite")).unwrap();
            fixture_acl(root, "O:USERD:P(A;;FA;;;USER)(A;;FR;;;S-1-0-0)", true);
            assert_eq!(pending.retain(Some(&store)), Err(Refused::Rename));
            assert!(matches!(try_pin(root, "saved", &saved), Err(Refused::Pin)));
            let (original, retained) = intent.paths().unwrap();
            assert_eq!(fs::read(original).unwrap(), b"original");
            assert!(!retained.try_exists().unwrap());
            acknowledge(&store, &intent).unwrap();
        }

        #[test]
        fn localfs_pinned_move_requires_fresh_durable_ack() {
            let (temp, saved) = setup();
            let root = temp.path();
            let root_id = get_stable_id(root).unwrap();
            let relative = Path::new(r"nested\原本");
            let source_id = get_stable_id(&root.join(relative)).unwrap();
            assert!(matches!(
                Pending::pin(
                    root,
                    &root_id,
                    relative,
                    &source_id,
                    Path::new("saved"),
                    &root_id
                ),
                Err(Refused::Pin)
            ));
            assert_eq!(pin(root, &saved).retain(None), Err(Refused::Journal));
            let memory = JobStore::open_in_memory().unwrap();
            assert_eq!(
                pin(root, &saved).retain(Some(&memory)),
                Err(Refused::Journal)
            );
            let db = root.join("jobs.sqlite");
            let store = JobStore::open(&db).unwrap();
            let pending = pin(root, &saved);
            let id = pending.intent.recovery_id.clone();
            pending.record(Some(&store)).unwrap();
            assert!(locate(&store, &id).unwrap().is_none());
            assert_eq!(acknowledge(&store, &pending.intent), Err(Refused::Pin));
            drop(pending); // interrupted just after acknowledgement
            drop(store);
            let store = JobStore::open(&db).unwrap();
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
            let next = pin(root, &saved);
            assert_ne!(next.intent.recovery_id, id);
            next.record(Some(&store)).unwrap();
            assert_eq!(next.retain(Some(&store)), Err(Refused::Journal));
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

        #[test]
        fn localfs_pinned_move_restore_after_restart() {
            let (temp, saved) = setup();
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let id = pin(root, &saved)
                .retain(Some(&JobStore::open(&db).unwrap()))
                .unwrap();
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

        #[test]
        fn localfs_pinned_move_retention_collision_and_restart() {
            let (temp, saved) = setup();
            let root = temp.path();
            let db = root.join("jobs.sqlite");
            let store = JobStore::open(&db).unwrap();
            let pending = pin(root, &saved);
            let collision = pending.intent.clone();
            let (original, occupied) = collision.paths().unwrap();
            fs::write(&occupied, b"occupied").unwrap();
            assert_eq!(pending.retain(Some(&store)), Err(Refused::Rename));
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
            let id = pin(root, &saved).retain(Some(&store)).unwrap();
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
