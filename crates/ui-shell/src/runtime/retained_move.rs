//! Windows-only one-time retained Move consent.
//!
//! The generic Move path never retains the source (`can_pin_move_source` and
//! `can_conditional_trash` stay false). This module gates the single-file
//! local-to-local retained flow behind explicit conditions plus `cfg(windows)`:
//! exactly one regular source file moving between concrete `LocalFsAdapter`s,
//! destination reservable on NTFS or an explicitly mapped share. The proposal is captured
//! before the prompt, owned by `AppRuntime` keyed by prompt/job identity, and
//! consumed with its `TransferControl`/progress and `Fail` semantics.

#[cfg(windows)]
use std::any::Any;
#[cfg(any(test, windows))]
use std::path::Path;

#[cfg(windows)]
use iris_backends::localfs::adapter::LocalFsAdapter;

#[cfg(windows)]
use super::{AppRuntime, ResolvedBackend};

/// Pure eligibility gate shared by all Move entry points. Filesystem identity
/// (directory/symlink) is supplied by the caller; reservation and pinning are
/// proven later by `reserve_move_destination`/`propose` and fail closed.
#[cfg(any(test, windows))]
#[allow(clippy::too_many_arguments)]
fn retained_move_eligible(
    is_move: bool,
    item_count: usize,
    undo_is_record_transfer: bool,
    is_dir: bool,
    is_symlink: bool,
    src_backend_id: &str,
    dst_backend_id: &str,
    src_kind_is_local: bool,
    dst_kind_is_local: bool,
    src_is_virtual: bool,
    dst_is_virtual: bool,
) -> bool {
    if !is_move
        || item_count != 1
        || !undo_is_record_transfer
        || is_dir
        || is_symlink
        || !src_kind_is_local
        || !dst_kind_is_local
        || src_is_virtual
        || dst_is_virtual
        || src_backend_id == dst_backend_id
    {
        return false;
    }
    src_backend_id.starts_with("local") && dst_backend_id.starts_with("local")
}

/// Blocking regular-file probe: only a non-directory non-symlink entry passes.
/// Broken links, directories and unreadable entries fall back to ordinary Move.
#[cfg(any(test, windows))]
fn is_regular_source_file(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => !meta.is_dir() && !meta.file_type().is_symlink() && meta.is_file(),
        Err(_) => false,
    }
}

/// A retained Move is only offered when the destination leaf is absent and
/// its parent directory exists. An existing destination keeps the ordinary
/// Move conflict flow (skip/rename/overwrite); a missing parent stays on the
/// ordinary path too, which can create it. The retained relay itself remains
/// no-replace against late races.
#[cfg(any(test, windows))]
fn retained_destination_available(path: &Path) -> bool {
    if std::fs::symlink_metadata(path).is_ok() {
        return false;
    }
    match path.parent() {
        Some(parent) => std::fs::metadata(parent).is_ok_and(|meta| meta.is_dir()),
        None => false,
    }
}

/// True when the resolved backend is backed by a concrete `LocalFsAdapter`.
#[cfg(windows)]
fn is_concrete_local_adapter(resolved: &ResolvedBackend) -> bool {
    (resolved.adapter.as_ref() as &dyn Any)
        .downcast_ref::<LocalFsAdapter>()
        .is_some()
}

#[cfg(windows)]
impl super::AppRuntime {
    /// Synchronous UI-shell gate: concrete local adapters, non-virtual local
    /// kinds, distinct local backends and one regular source file. Reservation
    /// and pinning are proven later and fail closed.
    pub(crate) fn retained_move_applies(
        &self,
        source: &iris_core_domain::types::object::ObjectRef,
        destination_path: &str,
        is_move: bool,
    ) -> bool {
        use iris_platform_integration::mount::VolumeKind;

        if !is_move || source.local_path_is_lossy {
            return false;
        }
        let src_path = Path::new(&source.display_path);
        let dst_path = Path::new(destination_path);
        if dst_path.to_str().is_none() {
            return false;
        }
        if self.parse_virtual_path(src_path).is_some()
            || self.parse_virtual_path(dst_path).is_some()
        {
            return false;
        }
        let src_resolved = self.resolve_backend(src_path);
        let dst_resolved = self.resolve_backend(dst_path);
        if src_resolved.backend_id != source.key.backend_id {
            return false;
        }
        if src_resolved.kind != VolumeKind::Local || dst_resolved.kind != VolumeKind::Local {
            return false;
        }
        if !src_path.starts_with(&src_resolved.root_path)
            || !dst_path.starts_with(&dst_resolved.root_path)
        {
            return false;
        }
        if !is_concrete_local_adapter(&src_resolved) || !is_concrete_local_adapter(&dst_resolved) {
            return false;
        }
        if !retained_destination_available(dst_path) {
            return false;
        }
        let metadata = match std::fs::symlink_metadata(src_path) {
            Ok(meta) => meta,
            Err(_) => return false,
        };
        let is_dir = metadata.is_dir();
        let is_symlink = metadata.file_type().is_symlink();
        retained_move_eligible(
            true,
            1,
            true,
            is_dir,
            is_symlink,
            &src_resolved.backend_id.0,
            &dst_resolved.backend_id.0,
            true,
            true,
            false,
            false,
        ) && is_regular_source_file(src_path)
    }
}

#[cfg(windows)]
pub(crate) enum Proposal {
    Local(Box<iris_transfer::executor::RetainedMoveProposal>),
    Share(Box<iris_transfer::executor::ShareMove>),
}

#[cfg(windows)]
#[derive(Clone, Debug)]
pub(crate) struct RetainedMoveReview {
    pub source: String,
    pub destination: String,
    pub recovery: String,
}

#[cfg(windows)]
impl AppRuntime {
    /// Drop any proposal that is no longer the preparing prompt, the visible
    /// consent dialog or the pending job. Dropping releases pins/reservation.
    pub(crate) fn gc_retained_move_proposals(
        &self,
        active: Option<&iris_core_domain::types::transfer::JobId>,
        preparing: Option<&iris_core_domain::types::transfer::JobId>,
        pending: Option<&iris_core_domain::types::transfer::JobId>,
    ) {
        self.retained_moves
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|key, _| Some(key) == active || Some(key) == preparing || Some(key) == pending);
    }

    pub(crate) fn store_retained_move_proposal(
        &self,
        job_id: &iris_core_domain::types::transfer::JobId,
        proposal: Proposal,
    ) {
        self.retained_moves
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(job_id.clone(), proposal);
    }

    pub(crate) fn take_retained_move_proposal(
        &self,
        job_id: &iris_core_domain::types::transfer::JobId,
    ) -> Option<Proposal> {
        self.retained_moves
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(job_id)
    }

    pub(crate) fn remove_retained_move_proposal(
        &self,
        job_id: &iris_core_domain::types::transfer::JobId,
    ) {
        self.retained_moves
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(job_id);
    }
}

/// Windows-only preparation: reserve the NTFS destination, pin the source and
/// preview the escaped physical paths plus the random recovery sibling.
/// On success the proposal is owned by `AppRuntime` keyed by `job_id`; the
/// caller displays the returned review strings. On failure nothing is stored
/// and the caller fails closed without writes; it never degrades to an
/// ordinary copy-delete Move.
#[cfg(windows)]
pub(crate) async fn prepare_retained_proposal(
    job_id: iris_core_domain::types::transfer::JobId,
    item: crate::state::PendingFileItem,
) -> (
    iris_core_domain::types::transfer::JobId,
    crate::state::PendingFileItem,
    Result<RetainedMoveReview, String>,
) {
    let outcome = prepare_retained_proposal_inner(&item.source, &item.destination_path).await;
    match outcome {
        Ok((proposal, review)) => {
            super::app_runtime().store_retained_move_proposal(&job_id, proposal);
            (job_id, item, Ok(review))
        }
        Err(error) => (job_id, item, Err(error)),
    }
}

#[cfg(windows)]
async fn prepare_retained_proposal_inner(
    source: &iris_core_domain::types::object::ObjectRef,
    destination_path: &str,
) -> Result<(Proposal, RetainedMoveReview), String> {
    let runtime = super::app_runtime();
    let src_path = Path::new(&source.display_path);
    let dst_path = Path::new(destination_path);
    let src_resolved = runtime.resolve_backend(src_path);
    let dst_resolved = runtime.resolve_backend(dst_path);
    if src_resolved.backend_id != source.key.backend_id {
        return Err("Move source backend changed before consent".to_string());
    }
    {
        use iris_platform_integration::mount::VolumeKind;
        if src_resolved.kind != VolumeKind::Local || dst_resolved.kind != VolumeKind::Local {
            return Err("Retained Move requires local volumes".to_string());
        }
    }
    if !src_path.starts_with(&src_resolved.root_path) {
        return Err("Move source is outside its local root".to_string());
    }
    if !is_concrete_local_adapter(&src_resolved) || !is_concrete_local_adapter(&dst_resolved) {
        return Err("Retained Move requires concrete local adapters".to_string());
    }
    if !retained_destination_available(dst_path) {
        return Err("Move destination is not available for a retained Move".to_string());
    }
    let relative = dst_path
        .strip_prefix(&dst_resolved.root_path)
        .map_err(|error| error.to_string())?;
    let from_share = runtime.has_mapped_parent(src_path);
    let to_share = runtime.has_mapped_parent(dst_path);
    if from_share && to_share {
        return Err("Retained Move requires a local endpoint".into());
    }
    let relative = relative.to_owned();
    let selected = runtime.source_object_ref(source, &src_resolved)?;
    let root = src_resolved.root_path.clone();
    let (reservation, share, selected) = tokio::task::spawn_blocking(move || {
        let dst_adapter = LocalFsAdapter::new(dst_resolved.root_path, dst_resolved.backend_id);
        let reservation = if to_share {
            dst_adapter.reserve_share_destination(&relative)
        } else {
            dst_adapter.reserve_move_destination(&relative)
        }
        .map_err(|error| error.to_string())?;
        let share = from_share
            .then(|| iris_backends::localfs::move_pin::windows::ShareSource::open(&root, &selected))
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((reservation, share, selected))
    })
    .await
    .map_err(|error| error.to_string())??;
    let proposal = if let Some(source) = share {
        Proposal::Share(Box::new(iris_transfer::executor::ShareMove::new(
            source,
            reservation,
        )))
    } else {
        let src_adapter = std::sync::Arc::new(LocalFsAdapter::new(
            src_resolved.root_path,
            src_resolved.backend_id,
        ));
        let store = std::sync::Arc::clone(&runtime.job_store);
        Proposal::Local(Box::new(
            iris_transfer::executor::RetainedMoveProposal::propose(
                src_adapter,
                &selected,
                store,
                reservation,
            )
            .await
            .map_err(|error| error.to_string())?,
        ))
    };
    let (src_physical, dst_physical, recovery_physical) = match &proposal {
        Proposal::Share(p) => p.review(),
        Proposal::Local(p) => p.review(),
    };
    let review = RetainedMoveReview {
        source: src_physical.to_string_lossy().into_owned(),
        destination: dst_physical.to_string_lossy().into_owned(),
        recovery: recovery_physical.to_string_lossy().into_owned(),
    };
    Ok((proposal, review))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_regular_local_to_local_move_is_eligible() {
        assert!(retained_move_eligible(
            true,
            1,
            true,
            false,
            false,
            "local:C:\\",
            "local:D:\\",
            true,
            true,
            false,
            false,
        ));
    }

    #[test]
    fn retained_consent_excludes_directories_symlinks_and_batches() {
        for (is_dir, is_symlink, count) in [
            (true, false, 1),
            (false, true, 1),
            (false, false, 2),
            (false, false, 0),
        ] {
            assert!(
                !retained_move_eligible(
                    true,
                    count,
                    true,
                    is_dir,
                    is_symlink,
                    "local:C:\\",
                    "local:D:\\",
                    true,
                    true,
                    false,
                    false,
                ),
                "dir={is_dir} symlink={is_symlink} count={count}"
            );
        }
    }

    #[test]
    fn retained_consent_excludes_copy_resume_replay_and_virtual_or_network() {
        // Copy.
        assert!(!retained_move_eligible(
            false,
            1,
            true,
            false,
            false,
            "local:C:\\",
            "local:D:\\",
            true,
            true,
            false,
            false,
        ));
        // Replay/ordinary Undo do not use RecordTransfer.
        assert!(!retained_move_eligible(
            true,
            1,
            false,
            false,
            false,
            "local:C:\\",
            "local:D:\\",
            true,
            true,
            false,
            false,
        ));
        // Same backend (same-drive rename) stays on the ordinary path.
        assert!(!retained_move_eligible(
            true,
            1,
            true,
            false,
            false,
            "local:C:\\",
            "local:C:\\",
            true,
            true,
            false,
            false,
        ));
        // Virtual or non-local ends are never retained.
        assert!(!retained_move_eligible(
            true,
            1,
            true,
            false,
            false,
            "local:C:\\",
            "local:D:\\",
            true,
            true,
            true,
            false,
        ));
        assert!(!retained_move_eligible(
            true,
            1,
            true,
            false,
            false,
            "local:C:\\",
            "local:D:\\",
            true,
            false,
            false,
            false,
        ));
        // Non-local backend ids are never retained even when the kind looks local.
        assert!(!retained_move_eligible(
            true,
            1,
            true,
            false,
            false,
            "smb:share",
            "local:D:\\",
            true,
            true,
            false,
            false,
        ));
    }

    #[test]
    fn retained_destination_requires_absent_leaf_and_existing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("new.bin");
        assert!(retained_destination_available(&absent));
        std::fs::write(&absent, b"taken").unwrap();
        assert!(!retained_destination_available(&absent));
        let orphan = dir.path().join("missing").join("new.bin");
        assert!(!retained_destination_available(&orphan));
    }

    #[test]
    fn regular_file_probe_rejects_directories_symlinks_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kept.bin");
        std::fs::write(&file, b"retained").unwrap();
        assert!(is_regular_source_file(&file));
        assert!(!is_regular_source_file(dir.path()));
        #[cfg(unix)]
        {
            let link = dir.path().join("link.bin");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(!is_regular_source_file(&link));
        }
        assert!(!is_regular_source_file(&dir.path().join("missing.bin")));
    }
}
