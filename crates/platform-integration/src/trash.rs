#[cfg(any(target_os = "linux", target_os = "macos"))]
mod guarded;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use guarded::TrashSource;

use crate::error::PlatformError;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashReceipt {
    pub original_path: PathBuf,
    pub trashed_path: Option<PathBuf>,
    /// Stable system Trash item ID on Windows/Freedesktop, not a restore pathname.
    pub trash_id: Option<OsString>,
    /// Backend original path captured before deletion; never recomputed during restore.
    pub normalized_path: Option<PathBuf>,
    /// Random per-deletion nonce recorded in the system Trash info file. Binds the
    /// receipt to one deletion instance even when a Trash ID is later reused.
    pub deletion_instance: Option<String>,
}

/// One item that could not be moved to or restored from Trash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashFailure {
    pub path: PathBuf,
    pub message: String,
}

/// Receipts and item-level failures from a multi-item move to Trash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrashBatchResult {
    pub receipts: Vec<TrashReceipt>,
    pub failures: Vec<TrashFailure>,
}

/// Per-item results from restoring a selection from Trash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrashRestoreResult {
    pub restored_paths: Vec<PathBuf>,
    pub failures: Vec<TrashFailure>,
}

/// Moves a file to the trash / Recycle Bin.
#[cfg(not(target_os = "macos"))]
pub fn trash_file(path: &Path) -> Result<(), PlatformError> {
    trash::delete(path).map_err(|e| PlatformError::Trash {
        message: format!("{}: {}", path.display(), e),
    })
}

/// Moves a file to the trash using NSFileManager.
#[cfg(target_os = "macos")]
pub fn trash_file(path: &Path) -> Result<(), PlatformError> {
    trash_file_with_receipt(path).map(|_| ())
}

/// Moves an item to Trash and returns the identity needed for undo.
pub fn trash_file_with_receipt(path: &Path) -> Result<TrashReceipt, PlatformError> {
    let batch = trash_files_with_receipts(std::slice::from_ref(&path.to_path_buf()))?;
    if let Some(failure) = batch.failures.into_iter().next() {
        return Err(PlatformError::Trash {
            message: failure.message,
        });
    }
    batch
        .receipts
        .into_iter()
        .next()
        .ok_or_else(|| PlatformError::Trash {
            message: format!("{} has no Trash receipt", path.display()),
        })
}

/// Moves a selection to Trash and returns per-item receipts and failures.
///
/// On Windows/Freedesktop, one snapshot before and one after the batch must identify
/// each successful move. Ambiguous candidates fail closed; no receipt is guessed.
/// This cannot prove attribution under arbitrary external Trash manipulation, such
/// as removal and ID reuse. Paths are parent-normalized and duplicates rejected before
/// deletion; receipts retain the caller path separately. macOS uses each resulting URL.
pub fn trash_files_with_receipts(paths: &[PathBuf]) -> Result<TrashBatchResult, PlatformError> {
    if paths.is_empty() {
        return Ok(TrashBatchResult::default());
    }
    trash_files_with_receipts_impl(paths)
}

#[cfg(any(
    target_os = "windows",
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    )
))]
fn trash_files_with_receipts_impl(paths: &[PathBuf]) -> Result<TrashBatchResult, PlatformError> {
    let normalized_paths = exact_items::normalize_paths(paths)?;
    // One snapshot on each side of the batch: no retries or ordering heuristics.
    let before = trash::os_limited::list().map_err(|e| PlatformError::Trash {
        message: format!("Cannot enumerate Trash before deleting selection: {e}"),
    })?;
    let mut completed = Vec::with_capacity(paths.len());
    let mut failures = Vec::new();
    for (path, normalized_path) in paths.iter().zip(&normalized_paths) {
        match trash_file(normalized_path) {
            Ok(()) => completed.push((path.clone(), normalized_path.clone())),
            Err(error) => failures.push(TrashFailure {
                path: path.clone(),
                message: error.to_string(),
            }),
        }
    }
    let after = trash::os_limited::list().map_err(|e| PlatformError::Trash {
        message: format!("Deleted selection, but cannot enumerate Trash for undo: {e}"),
    })?;
    let successful_paths = completed
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let successful_normalized_paths = completed
        .iter()
        .map(|(_, path)| path.clone())
        .collect::<Vec<_>>();
    let receipts = exact_items::bind_receipts(
        &successful_paths,
        &successful_normalized_paths,
        before,
        after,
    )?;
    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    let (receipts, stamp_failures) = stamp_deletion_instances(receipts);
    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    failures.extend(stamp_failures);
    Ok(TrashBatchResult { receipts, failures })
}

/// Stamp each new Freedesktop Trash entry independently so a single unwritable
/// info file does not discard safe receipts for the rest of the selection.
#[cfg(all(
    unix,
    not(target_os = "macos"),
    not(target_os = "ios"),
    not(target_os = "android")
))]
fn stamp_deletion_instances(receipts: Vec<TrashReceipt>) -> (Vec<TrashReceipt>, Vec<TrashFailure>) {
    use std::io::Write as _;

    let mut stamped = Vec::with_capacity(receipts.len());
    let mut failures = Vec::new();
    for mut receipt in receipts {
        let path = receipt.original_path.clone();
        let failure = |detail: &str| TrashFailure {
            path: path.clone(),
            message: format!(
                "Deleted {}, but cannot bind a deletion instance for undo: {detail}",
                path.display()
            ),
        };
        let Some(info_path) = receipt.trash_id.as_ref().map(PathBuf::from) else {
            failures.push(failure("missing Trash ID"));
            continue;
        };
        let mut bytes = [0u8; 16];
        if getrandom::fill(&mut bytes).is_err() {
            failures.push(failure("random nonce generation failed"));
            continue;
        }
        let nonce: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let result = std::fs::OpenOptions::new()
            .append(true)
            .open(&info_path)
            .and_then(|mut info| info.write_all(format!("X-Iris-Instance={nonce}\n").as_bytes()));
        if let Err(error) = result {
            failures.push(failure(&error.to_string()));
            continue;
        }
        receipt.deletion_instance = Some(nonce);
        stamped.push(receipt);
    }
    (stamped, failures)
}

#[cfg(not(any(
    target_os = "windows",
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    )
)))]
fn trash_files_with_receipts_impl(paths: &[PathBuf]) -> Result<TrashBatchResult, PlatformError> {
    let mut result = TrashBatchResult::default();
    for path in paths {
        match trash_file_with_receipt_impl(path) {
            Ok(receipt) => result.receipts.push(receipt),
            Err(error) => result.failures.push(TrashFailure {
                path: path.clone(),
                message: error.to_string(),
            }),
        }
    }
    Ok(result)
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(unix, not(target_os = "ios"), not(target_os = "android"))
)))]
fn trash_file_with_receipt_impl(path: &Path) -> Result<TrashReceipt, PlatformError> {
    trash::delete(path).map_err(|e| PlatformError::Trash {
        message: format!("{}: {}", path.display(), e),
    })?;
    Ok(TrashReceipt {
        original_path: path.to_path_buf(),
        trashed_path: None,
        trash_id: None,
        normalized_path: None,
        deletion_instance: None,
    })
}

#[cfg(target_os = "macos")]
fn trash_file_with_receipt_impl(path: &Path) -> Result<TrashReceipt, PlatformError> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    let path_str = path.to_string_lossy();
    let ns_path = NSString::from_str(&path_str);
    let url = NSURL::fileURLWithPath(&ns_path);
    let manager = NSFileManager::defaultManager();
    let mut resulting_url = None;
    manager
        .trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting_url))
        .map_err(|error| PlatformError::Trash {
            message: format!("{}: {}", path.display(), error),
        })?;
    let trashed_path = resulting_url
        .and_then(|url| url.path())
        .map(|path| PathBuf::from(path.to_string()))
        .ok_or_else(|| PlatformError::Trash {
            message: format!(
                "Moved {}, but the system did not return its Trash URL for undo",
                path.display()
            ),
        })?;
    Ok(TrashReceipt {
        original_path: path.to_path_buf(),
        trashed_path: Some(trashed_path),
        trash_id: None,
        normalized_path: None,
        deletion_instance: None,
    })
}

#[cfg(any(
    target_os = "windows",
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    )
))]
pub fn restore_files_with_receipts(
    receipts: &[TrashReceipt],
) -> Result<TrashRestoreResult, PlatformError> {
    let mut available = trash::os_limited::list().map_err(|e| PlatformError::Trash {
        message: e.to_string(),
    })?;
    // Resolve every receipt against one Trash snapshot before restoring anything.
    let mut selected = Vec::with_capacity(receipts.len());
    let mut result = TrashRestoreResult::default();
    for receipt in receipts {
        match exact_items::select_restore_item(&mut available, receipt) {
            Ok(item) => selected.push((receipt, item)),
            Err(error) => result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: error.to_string(),
            }),
        }
    }
    for (receipt, item) in selected {
        if receipt.original_path.exists() {
            result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: format!(
                    "{} already exists; refusing to overwrite it during undo",
                    receipt.original_path.display()
                ),
            });
            continue;
        }
        #[cfg(all(
            unix,
            not(target_os = "macos"),
            not(target_os = "ios"),
            not(target_os = "android")
        ))]
        if let Err(error) =
            verify_deletion_instances(std::slice::from_ref(receipt), std::slice::from_ref(&item))
        {
            result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: error.to_string(),
            });
            continue;
        }
        match trash::os_limited::restore_all(vec![item]) {
            Ok(()) => result.restored_paths.push(receipt.original_path.clone()),
            Err(error) => result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: error.to_string(),
            }),
        }
    }
    Ok(result)
}

/// Each receipt must still match the nonce in its own Trash info file before
/// that item is restored. Without this, a stale receipt can restore unrelated
/// content that later occupied the same Trash ID.
#[cfg(all(
    unix,
    not(target_os = "macos"),
    not(target_os = "ios"),
    not(target_os = "android")
))]
fn verify_deletion_instances(
    receipts: &[TrashReceipt],
    items: &[trash::TrashItem],
) -> Result<(), PlatformError> {
    for (receipt, item) in receipts.iter().zip(items) {
        let failure = || PlatformError::Trash {
            message: format!(
                "{} has no valid Trash deletion instance for undo",
                receipt.original_path.display()
            ),
        };
        let Some(nonce) = receipt.deletion_instance.as_deref() else {
            return Err(failure());
        };
        let info = std::fs::read_to_string(&item.id).map_err(|_| failure())?;
        let expected = format!("X-Iris-Instance={nonce}");
        if !info.lines().any(|line| line.trim() == expected) {
            return Err(failure());
        }
    }
    Ok(())
}

#[cfg(any(
    target_os = "windows",
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    )
))]
mod exact_items {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use trash::TrashItem;

    // Match trash 5.3.0's canonicalize_paths: resolve only the parent, not the
    // final component (which may itself be a symlink). Freeze all paths before
    // deletion, including rejecting aliases of the same selection entry.
    pub(super) fn normalize_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>, PlatformError> {
        let mut seen = HashSet::with_capacity(paths.len());
        paths
            .iter()
            .map(|path| {
                let error = || PlatformError::Trash {
                    message: format!("Cannot normalize a unique Trash path: {}", path.display()),
                };
                // A terminal `..` has no file name; the fallback below would
                // select its parent instead of the directory the caller named.
                if path.as_os_str().is_empty()
                    || matches!(
                        path.components().next_back(),
                        Some(std::path::Component::ParentDir)
                    )
                {
                    return Err(error());
                }
                let absolute = if path.is_relative() {
                    std::env::current_dir().map_err(|_| error())?.join(path)
                } else {
                    path.clone()
                };
                let parent = absolute.parent().ok_or_else(error)?;
                let parent = parent.canonicalize().map_err(|_| error())?;
                let normalized = match absolute.file_name() {
                    Some(name) => parent.join(name),
                    None => parent,
                };
                // The Windows backend converts canonical verbatim paths for the Shell.
                #[cfg(target_os = "windows")]
                let normalized = shell_path(normalized);
                if !seen.insert(normalized.clone()) {
                    return Err(error());
                }
                Ok(normalized)
            })
            .collect()
    }

    #[cfg(target_os = "windows")]
    fn shell_path(path: PathBuf) -> PathBuf {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let mut prefix = OsString::new();
        match components.next() {
            Some(Component::Prefix(component)) => match component.kind() {
                Prefix::VerbatimDisk(drive) => prefix.push(format!("{}:", drive as char)),
                Prefix::VerbatimUNC(host, share) => {
                    prefix.push(r"\\");
                    prefix.push(host);
                    prefix.push(r"\");
                    prefix.push(share);
                }
                _ => return path,
            },
            _ => return path,
        }
        prefix.push(components.as_path());
        prefix.into()
    }

    // IDs are .trashinfo paths on Freedesktop and Shell parsing names on Windows.
    pub(super) fn bind_receipts(
        paths: &[PathBuf],
        normalized_paths: &[PathBuf],
        before: Vec<TrashItem>,
        after: Vec<TrashItem>,
    ) -> Result<Vec<TrashReceipt>, PlatformError> {
        let binding_error = |path: &Path| PlatformError::Trash {
            message: format!(
                "Deleted {}, but cannot bind a unique new Trash ID for undo",
                path.display()
            ),
        };
        let previous_ids: HashSet<_> = before.into_iter().map(|item| item.id).collect();
        let mut candidates = HashMap::with_capacity(paths.len());
        for path in normalized_paths {
            if candidates.insert(path.clone(), None).is_some() {
                return Err(binding_error(path));
            }
        }
        let mut matched_ids = HashSet::new();
        for item in after {
            if previous_ids.contains(&item.id) {
                continue;
            }
            let path = item.original_path();
            if let Some(candidate) = candidates.get_mut(&path) {
                if candidate.is_some() || !matched_ids.insert(item.id.clone()) {
                    return Err(binding_error(&path));
                }
                *candidate = Some(item.id);
            }
        }
        paths
            .iter()
            .zip(normalized_paths)
            .map(|(path, normalized_path)| {
                let id = candidates
                    .remove(normalized_path)
                    .flatten()
                    .ok_or_else(|| binding_error(path))?;
                Ok(TrashReceipt {
                    original_path: path.clone(),
                    trashed_path: None,
                    trash_id: Some(id),
                    normalized_path: Some(normalized_path.clone()),
                    deletion_instance: None,
                })
            })
            .collect()
    }

    pub(super) fn select_restore_item(
        items: &mut Vec<TrashItem>,
        receipt: &TrashReceipt,
    ) -> Result<TrashItem, PlatformError> {
        let mut matches = items
            .iter()
            .enumerate()
            .filter(|(_, item)| receipt.trash_id.as_ref() == Some(&item.id));
        let position = match (matches.next(), matches.next()) {
            (Some((position, item)), None)
                if receipt.normalized_path.as_ref() == Some(&item.original_path()) =>
            {
                position
            }
            _ => {
                return Err(PlatformError::Trash {
                    message: format!(
                        "{} has no unique matching Trash ID and normalized path",
                        receipt.original_path.display()
                    ),
                })
            }
        };
        Ok(items.remove(position))
    }

    #[cfg(test)]
    pub(super) fn select_restore_items(
        mut items: Vec<TrashItem>,
        receipts: &[TrashReceipt],
    ) -> Result<Vec<TrashItem>, PlatformError> {
        receipts
            .iter()
            .map(|receipt| select_restore_item(&mut items, receipt))
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn item(id: &str, path: &Path) -> TrashItem {
            TrashItem {
                id: id.into(),
                name: path.file_name().unwrap().into(),
                original_parent: path.parent().unwrap().into(),
                time_deleted: 0, // Same metadata: only ID can distinguish the items.
            }
        }

        fn bind_receipt(
            path: &Path,
            before: Vec<TrashItem>,
            after: Vec<TrashItem>,
        ) -> Result<TrashReceipt, PlatformError> {
            bind_receipts(&[path.to_path_buf()], &[path.to_path_buf()], before, after)
                .map(|mut receipts| receipts.remove(0))
        }

        // Exercise pre-delete normalization and post-delete snapshots without OS Trash.
        fn assert_normalized_binding(path: PathBuf, normalized: Vec<PathBuf>) {
            let old = item("old-id", &normalized[0]);
            let new = item("new-id", &normalized[0]);
            let receipts = bind_receipts(
                std::slice::from_ref(&path),
                &normalized,
                vec![old.clone()],
                vec![new.clone(), old.clone()],
            )
            .unwrap();
            assert_eq!(receipts[0].original_path, path);
            assert_eq!(receipts[0].normalized_path.as_ref(), Some(&normalized[0]));
            assert_eq!(receipts[0].trash_id.as_ref(), Some(&new.id));
            let restored = select_restore_items(vec![old, new.clone()], &receipts).unwrap();
            assert_eq!(restored[0].id, new.id);
            assert!(select_restore_items(vec![item("new-id", &path)], &receipts,).is_err());
        }

        #[test]
        fn relative_input_binds_normalized_path_without_changing_cwd() {
            let cwd = std::env::current_dir().unwrap();
            let dir = tempfile::tempdir_in(&cwd).unwrap();
            let path = dir.path().strip_prefix(&cwd).unwrap().join("file");
            std::fs::write(&path, "selected").unwrap();
            let normalized = normalize_paths(std::slice::from_ref(&path)).unwrap();
            let expected = dir.path().canonicalize().unwrap().join("file");
            #[cfg(target_os = "windows")]
            let expected = shell_path(expected);
            assert_eq!(normalized, [expected]);
            assert!(normalize_paths(&[path.clone(), normalized[0].clone()]).is_err());
            for invalid in [PathBuf::new(), dir.path().join("missing-parent/file")] {
                assert!(normalize_paths(&[path.clone(), invalid]).is_err());
                assert!(path.exists());
            }
            std::fs::rename(&path, dir.path().join("simulated-trash")).unwrap();
            assert_normalized_binding(path, normalized);
        }

        #[test]
        fn terminal_parent_rejects_entire_batch_without_mutation() {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join("a");
            let child = parent.join("b");
            std::fs::create_dir_all(&child).unwrap();
            let valid = parent.join("file");
            let child_file = child.join("retained");
            std::fs::write(&valid, "selected").unwrap();
            std::fs::write(&child_file, "untouched").unwrap();

            // Call preflight directly: even a regression must never touch OS Trash.
            let result = normalize_paths(&[valid.clone(), child.join("..")]);
            assert!(matches!(result, Err(PlatformError::Trash { .. })));
            assert!(parent.is_dir());
            assert!(child.is_dir());
            assert_eq!(std::fs::read(&valid).unwrap(), b"selected");
            assert_eq!(std::fs::read(&child_file).unwrap(), b"untouched");

            // Internal parent components still resolve via parent canonicalization.
            let normalized = normalize_paths(&[child.join("..").join("file")]).unwrap();
            let expected = parent.canonicalize().unwrap().join("file");
            #[cfg(target_os = "windows")]
            let expected = shell_path(expected);
            assert_eq!(normalized, [expected]);
        }

        #[cfg(unix)] // Symlinks need no privileges here; no process-global cwd changes.
        #[test]
        fn symlinked_parent_binds_without_dereferencing_final_symlink() {
            use std::os::unix::fs::symlink;
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join("real");
            let alias = dir.path().join("alias");
            std::fs::create_dir(&parent).unwrap();
            symlink(&parent, &alias).unwrap();
            symlink("target", parent.join("file")).unwrap();
            let path = alias.join("file");
            let normalized = normalize_paths(std::slice::from_ref(&path)).unwrap();
            assert_eq!(normalized, [parent.canonicalize().unwrap().join("file")]);
            assert!(normalize_paths(&[path.clone(), normalized[0].clone()]).is_err());
            std::fs::rename(&path, dir.path().join("simulated-trash")).unwrap();
            std::fs::remove_file(&alias).unwrap();
            // Receipt validation must not re-resolve the caller's now-missing alias.
            assert_normalized_binding(path, normalized);
        }

        #[cfg(target_os = "windows")]
        #[test]
        fn canonical_windows_paths_use_shell_spelling() {
            for (canonical, shell) in [
                (r"\\?\C:\parent\file", r"C:\parent\file"),
                (r"\\?\UNC\host\share\file", r"\\host\share\file"),
            ] {
                assert_eq!(shell_path(canonical.into()), PathBuf::from(shell));
            }
        }

        #[test]
        fn same_path_receipts_restore_exact_ids_in_either_order() {
            let path = Path::new("parent/file");
            let first = item("first-id", path);
            let second = item("second-id", path);
            let receipt1 = bind_receipt(path, vec![], vec![first.clone()]).unwrap();
            for after in [
                vec![first.clone(), second.clone()],
                vec![second.clone(), first.clone()],
            ] {
                let receipt2 = bind_receipt(path, vec![first.clone()], after.clone()).unwrap();
                assert_eq!(receipt2.trash_id.as_ref(), Some(&second.id));
                for receipt in [&receipt1, &receipt2] {
                    let selected =
                        select_restore_items(after.clone(), std::slice::from_ref(receipt)).unwrap();
                    assert_eq!(selected.len(), 1);
                    assert_eq!(Some(&selected[0].id), receipt.trash_id.as_ref());
                }
            }
        }

        #[test]
        fn batch_binding_preserves_selection_order_not_trash_order() {
            let paths = [PathBuf::from("parent/a"), PathBuf::from("parent/b")];
            let old = item("old-a", &paths[0]);
            let first = item("new-a", &paths[0]);
            let second = item("new-b", &paths[1]);
            let unrelated = item("unrelated", Path::new("parent/other"));
            for after in [
                vec![
                    second.clone(),
                    old.clone(),
                    unrelated.clone(),
                    first.clone(),
                ],
                vec![first.clone(), unrelated, old.clone(), second.clone()],
            ] {
                for selection in [paths.clone(), [paths[1].clone(), paths[0].clone()]] {
                    let receipts =
                        bind_receipts(&selection, &selection, vec![old.clone()], after.clone())
                            .unwrap();
                    assert_eq!(receipts.len(), 2);
                    for (receipt, path) in receipts.iter().zip(&selection) {
                        assert_eq!(&receipt.original_path, path);
                        let expected = if path == &paths[0] {
                            &first.id
                        } else {
                            &second.id
                        };
                        assert_eq!(receipt.trash_id.as_ref(), Some(expected));
                    }
                    let restored = select_restore_items(after.clone(), &receipts).unwrap();
                    assert_eq!(restored.len(), 2);
                    for (item, receipt) in restored.iter().zip(receipts) {
                        assert_eq!(Some(item.id.clone()), receipt.trash_id);
                    }
                }
            }
        }

        #[test]
        fn batch_binding_rejects_incomplete_or_ambiguous_selection() {
            let paths = [PathBuf::from("parent/a"), PathBuf::from("parent/b")];
            let first = item("new-a", &paths[0]);
            let second = item("new-b", &paths[1]);
            for after in [
                vec![first.clone()], // One valid receipt cannot hide a missing item.
                vec![first.clone(), second.clone(), item("extra-b", &paths[1])],
                vec![first.clone(), second.clone(), second.clone()],
                vec![first.clone(), item("new-a", &paths[1])], // IDs must be unique too.
            ] {
                assert!(bind_receipts(&paths, &paths, vec![], after).is_err());
            }
            assert!(bind_receipts(
                &paths,
                &[paths[0].clone(), paths[0].clone()],
                vec![],
                vec![first]
            )
            .is_err());
        }

        #[test]
        fn binding_rejects_missing_or_ambiguous_new_ids() {
            let path = Path::new("parent/file");
            let old = item("old-id", path);
            let new = item("new-id", path);
            let other = item("other-id", Path::new("parent/other"));
            for after in [
                vec![],
                vec![old.clone(), other],
                vec![new.clone(), item("another-new-id", path)],
                vec![new.clone(), new.clone()],
            ] {
                assert!(bind_receipt(path, vec![old.clone()], after).is_err());
            }
            // An old ID must not become new just because its original path changed.
            let moved = item("old-id", Path::new("parent/other"));
            assert!(bind_receipt(path, vec![moved], vec![old]).is_err());
        }

        #[test]
        fn restore_rejects_missing_ambiguous_or_mismatched_ids_without_path_fallback() {
            let path = Path::new("parent/file");
            let target = item("target-id", path);
            let receipt = bind_receipt(path, vec![], vec![target.clone()]).unwrap();
            for items in [
                vec![],
                vec![item("other-id", path)],
                vec![target.clone(), target.clone()],
                vec![
                    item("target-id", Path::new("parent/other")),
                    item("other-id", path),
                ],
            ] {
                assert!(select_restore_items(items, std::slice::from_ref(&receipt)).is_err());
            }
            let missing_id = TrashReceipt {
                trash_id: None,
                ..receipt.clone()
            };
            assert!(select_restore_items(vec![target.clone()], &[missing_id]).is_err());
            let missing_path = TrashReceipt {
                normalized_path: None,
                ..receipt.clone()
            };
            assert!(select_restore_items(vec![target.clone()], &[missing_path]).is_err());
            // Duplicate receipt IDs cannot restore the same item twice.
            assert!(select_restore_items(vec![target], &[receipt.clone(), receipt]).is_err());
        }
    }
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(unix, not(target_os = "ios"), not(target_os = "android"))
)))]
pub fn restore_files_with_receipts(
    _receipts: &[TrashReceipt],
) -> Result<TrashRestoreResult, PlatformError> {
    Err(PlatformError::Trash {
        message: "Trash restore is not supported on this platform".to_string(),
    })
}

#[cfg(target_os = "macos")]
pub fn restore_files_with_receipts(
    receipts: &[TrashReceipt],
) -> Result<TrashRestoreResult, PlatformError> {
    let mut result = TrashRestoreResult::default();
    for receipt in receipts {
        let Some(trashed_path) = &receipt.trashed_path else {
            result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: format!(
                    "{} is missing a Trash receipt",
                    receipt.original_path.display()
                ),
            });
            continue;
        };
        if receipt.original_path.exists() {
            result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: format!("{} already exists", receipt.original_path.display()),
            });
            continue;
        }
        if let Some(parent) = receipt.original_path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                result.failures.push(TrashFailure {
                    path: receipt.original_path.clone(),
                    message: format!("{}: {}", parent.display(), error),
                });
                continue;
            }
        }
        match std::fs::rename(trashed_path, &receipt.original_path) {
            Ok(()) => result.restored_paths.push(receipt.original_path.clone()),
            Err(error) => result.failures.push(TrashFailure {
                path: receipt.original_path.clone(),
                message: format!(
                    "{} -> {}: {}",
                    trashed_path.display(),
                    receipt.original_path.display(),
                    error
                ),
            }),
        }
    }
    Ok(result)
}

#[cfg(all(
    test,
    unix,
    not(target_os = "macos"),
    not(target_os = "ios"),
    not(target_os = "android")
))]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    static XDG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct RestoreXdg(Option<std::ffi::OsString>);
    impl Drop for RestoreXdg {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("XDG_DATA_HOME", value),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
        }
    }

    // A Freedesktop Trash name is freed and reused when its item is purged.
    // Without a per-deletion nonce, the old undo receipt would restore whatever
    // content later occupied the same `.trashinfo` slot.
    #[test]
    fn reused_trash_slot_does_not_restore_stale_receipt() {
        let _guard = XDG_ENV_LOCK.lock().unwrap();
        let data_home = TempDir::new().unwrap();
        let previous = std::env::var_os("XDG_DATA_HOME");
        std::env::set_var("XDG_DATA_HOME", data_home.path());
        let _restore_env = RestoreXdg(previous);

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("undo-target.txt");
        fs::write(&path, "original").unwrap();
        let first = trash_file_with_receipt(&path).unwrap();
        assert!(first.deletion_instance.is_some());
        assert!(!path.exists());

        let item = trash::os_limited::list()
            .unwrap()
            .into_iter()
            .find(|item| first.trash_id.as_ref() == Some(&item.id))
            .expect("first deletion must be in Trash");
        trash::os_limited::purge_all(std::iter::once(item)).unwrap();

        // Same name, different deletion: Freedesktop reuses the freed info filename.
        fs::write(&path, "replacement").unwrap();
        let second = trash_file_with_receipt(&path).unwrap();
        assert_eq!(first.trash_id, second.trash_id);
        assert_ne!(first.deletion_instance, second.deletion_instance);
        assert!(!path.exists());

        let stale = restore_files_with_receipts(std::slice::from_ref(&first)).unwrap();
        assert!(stale.restored_paths.is_empty());
        assert_eq!(stale.failures.len(), 1);
        assert!(!path.exists());
        assert!(trash::os_limited::list()
            .unwrap()
            .iter()
            .any(|item| second.trash_id.as_ref() == Some(&item.id)));

        let restored = restore_files_with_receipts(std::slice::from_ref(&second)).unwrap();
        assert_eq!(
            restored.restored_paths.as_slice(),
            std::slice::from_ref(&path)
        );
        assert!(restored.failures.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn partial_batch_delete_and_restore_keep_successful_items_recoverable() {
        let _guard = XDG_ENV_LOCK.lock().unwrap();
        let data_home = TempDir::new().unwrap();
        let previous = std::env::var_os("XDG_DATA_HOME");
        std::env::set_var("XDG_DATA_HOME", data_home.path());
        let _restore_env = RestoreXdg(previous);

        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.txt");
        let later = dir.path().join("later.txt");
        let unavailable = PathBuf::from("/proc/self/status");
        fs::write(&first, "first").unwrap();
        fs::write(&later, "later").unwrap();

        let batch = trash_files_with_receipts(&[first.clone(), unavailable.clone(), later.clone()])
            .unwrap();
        assert_eq!(batch.receipts.len(), 2);
        assert_eq!(batch.receipts[0].original_path, first);
        assert_eq!(batch.receipts[1].original_path, later);
        assert_eq!(batch.failures.len(), 1);
        assert_eq!(batch.failures[0].path, unavailable);
        assert!(!first.exists());
        assert!(!later.exists());

        // One destination collision must not prevent restoring the other receipt.
        fs::write(&later, "replacement").unwrap();
        let restored = restore_files_with_receipts(&batch.receipts).unwrap();
        assert_eq!(
            restored.restored_paths.as_slice(),
            std::slice::from_ref(&first)
        );
        assert_eq!(restored.failures.len(), 1);
        assert_eq!(restored.failures[0].path, later);
        assert_eq!(fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(fs::read_to_string(&later).unwrap(), "replacement");
    }
}
