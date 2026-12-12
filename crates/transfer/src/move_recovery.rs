//! Read-only inspection of journaled local moves after restart.
use iris_backends::localfs::{
    move_pin::{windows::hold_recovery_file, RecoveryFileProof},
    stable_id::windows_file_id,
};
use iris_jobstore::{repository::JobStoreError, writer_task::JobStore};

/// Holds the recorded file and ancestry until dropped. Neither variant says
/// anything about the other name or authorizes replacing it.
pub enum HeldLocation {
    Retained(RecoveryFileProof),
    Original(RecoveryFileProof),
}

/// `None` means no proof, not that the file is absent. The journal is
/// rechecked under the hold but may change after that observation.
pub fn locate(store: &JobStore, id: &str) -> Result<Option<HeldLocation>, JobStoreError> {
    let Some(intent) = store.move_recovery(id)? else {
        return Ok(None);
    };
    let (original, retained) = intent.paths()?;
    let source = windows_file_id(intent.volume, intent.source);
    let hold = |path: &std::path::Path, parent| {
        hold_recovery_file(
            path.parent()?,
            path.file_name()?.as_ref(),
            &windows_file_id(intent.volume, parent),
            &source,
        )
        .ok()
    };
    let held = hold(&retained, intent.recovery_parent)
        .map(HeldLocation::Retained)
        .or_else(|| hold(&original, intent.original_parent).map(HeldLocation::Original));
    if held.is_some() && store.move_recovery(id)?.as_ref() != Some(&intent) {
        return Ok(None);
    }
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_jobstore::repository::MoveRecovery;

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
        assert!(store.move_recovery("ab").unwrap() == Some(intent));
    }

    #[cfg(windows)]
    #[test]
    fn localfs_pinned_move_recovery_after_restart() {
        use iris_backends::localfs::{
            move_pin::windows::pin_ntfs_regular_file, stable_id::get_stable_id,
        };
        use std::{fs, path::Path};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = root.join("jobs.sqlite");
        let saved = root.join("saved");
        let original = root.join("source");
        let retained = saved.join("file");
        fs::create_dir(&saved).unwrap();
        fs::write(&original, b"original").unwrap();
        let ids = |path: &Path| -> (u64, u64) {
            let id = get_stable_id(path).unwrap();
            let (volume, index) = id.0.split_once(':').unwrap();
            (volume.parse().unwrap(), index.parse().unwrap())
        };
        let (volume, source) = ids(&original);
        let intent = MoveRecovery {
            recovery_id: "move".into(),
            original_path: MoveRecovery::locator(&original),
            retained_path: MoveRecovery::locator(&retained),
            volume,
            original_parent: ids(root).1,
            recovery_parent: ids(&saved).1,
            source,
        };
        let store = JobStore::open(&db).unwrap();
        let owner = pin_ntfs_regular_file(
            root,
            Path::new("source"),
            &windows_file_id(volume, source),
            Some(&windows_file_id(volume, intent.original_parent)),
        )
        .unwrap();
        store.insert_move_recovery(&intent).unwrap();
        assert!(locate(&store, "move").unwrap().is_none());
        drop(owner);
        assert!(matches!(
            locate(&store, "move").unwrap(),
            Some(HeldLocation::Original(_))
        ));
        drop(store);
        fs::rename(&original, &retained).unwrap();
        fs::write(&original, b"replacement").unwrap();
        let store = JobStore::open(&db).unwrap();
        let proof = locate(&store, "move").unwrap();
        assert!(matches!(proof, Some(HeldLocation::Retained(_))));
        assert!(fs::rename(&retained, saved.join("other")).is_err());
        drop(proof);
        assert!(locate(&store, "missing").unwrap().is_none());
        assert!(store.move_recovery("move").unwrap().as_ref() == Some(&intent));
        store.remove_move_recovery(&intent).unwrap();
        let stale = MoveRecovery {
            source: ids(&db).1,
            ..intent
        };
        store.insert_move_recovery(&stale).unwrap();
        assert!(locate(&store, "move").unwrap().is_none());
        assert_eq!(fs::read(original).unwrap(), b"replacement");
        assert_eq!(fs::read(retained).unwrap(), b"original");
    }
}
