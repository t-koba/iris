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
pub(crate) mod retention;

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
