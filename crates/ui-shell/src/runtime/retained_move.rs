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

/// Blocking regular-file probe: only a non-directory non-symlink entry passes.
/// Broken links, directories and unreadable entries fall back to ordinary Move.
#[cfg(any(test, windows))]
fn is_regular_source_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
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
    /// Routing only. Do not probe a potentially remote filesystem on the UI thread.
    pub(crate) fn retained_move_candidate(
        &self,
        source: &iris_core_domain::types::object::ObjectRef,
        destination_path: &str,
    ) -> bool {
        let src_path = Path::new(&source.display_path);
        let dst_path = Path::new(destination_path);
        let src = &source.key.backend_id;
        if source.local_path_is_lossy || !src.0.starts_with("local") {
            return false;
        }
        if self.parse_virtual_path(src_path).is_some()
            || self.parse_virtual_path(dst_path).is_some()
        {
            return false;
        }
        let dst = self.drive_route_id(dst_path);
        *src != dst && dst.0.starts_with("local")
    }
}

#[cfg(windows)]
pub(crate) enum Proposal {
    Local(Box<iris_transfer::executor::RetainedMoveProposal>),
    Share(Box<iris_transfer::executor::ShareMove>),
}

#[cfg(windows)]
pub(crate) type RetainedMoveReview = (String, String, String);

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

/// None means ordinary Move admission (not permission to retry a retained job).
/// Reservation and pin failures instead return errors and never authorize fallback.
#[cfg(windows)]
pub(crate) async fn prepare_retained_proposal(
    job_id: iris_core_domain::types::transfer::JobId,
    item: crate::state::PendingFileItem,
) -> (
    iris_core_domain::types::transfer::JobId,
    crate::state::PendingFileItem,
    Result<Option<RetainedMoveReview>, String>,
) {
    let outcome = prepare_retained_proposal_inner(&item.source, &item.destination_path).await;
    let review = outcome.map(|prepared| {
        prepared.map(|(proposal, review)| {
            super::app_runtime().store_retained_move_proposal(&job_id, proposal);
            review
        })
    });
    (job_id, item, review)
}

#[cfg(windows)]
async fn prepare_retained_proposal_inner(
    source: &iris_core_domain::types::object::ObjectRef,
    destination_path: &str,
) -> Result<Option<(Proposal, RetainedMoveReview)>, String> {
    use iris_backends::localfs::move_pin::windows::ShareSource;
    enum Source {
        Share(ShareSource),
        Local(std::sync::Arc<LocalFsAdapter>),
    }
    let runtime = super::app_runtime();
    let source = source.clone();
    let destination_path = destination_path.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        let src_path = Path::new(&source.display_path);
        let dst_path = Path::new(&destination_path);
        let src_resolved = runtime.resolve_backend(src_path);
        let dst_resolved = runtime.resolve_backend(dst_path);
        if src_resolved.backend_id != source.key.backend_id {
            return Err("Move source backend changed before consent".to_string());
        }
        use iris_platform_integration::mount::VolumeKind;
        if src_resolved.backend_id == dst_resolved.backend_id
            || !dst_resolved.backend_id.0.starts_with("local")
        {
            return Err("Move destination backend changed before consent".into());
        }
        if src_resolved.kind != VolumeKind::Local
            || dst_resolved.kind != VolumeKind::Local
            || !src_path.starts_with(&src_resolved.root_path)
            || !is_concrete_local_adapter(&src_resolved)
            || !is_concrete_local_adapter(&dst_resolved)
        {
            return Ok(None);
        }
        if !is_regular_source_file(src_path) || !retained_destination_available(dst_path) {
            return Ok(None);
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
        let selected = runtime.source_object_ref(&source, &src_resolved)?;

        let dst_adapter = LocalFsAdapter::new(dst_resolved.root_path, dst_resolved.backend_id);
        let reservation = if to_share {
            dst_adapter.reserve_share_destination(&relative)
        } else {
            dst_adapter.reserve_move_destination(&relative)
        }
        .map_err(|error| error.to_string())?;
        let origin = if from_share {
            Source::Share(
                ShareSource::open(&src_resolved.root_path, &selected)
                    .map_err(|error| error.to_string())?,
            )
        } else {
            Source::Local(std::sync::Arc::new(LocalFsAdapter::new(
                src_resolved.root_path,
                src_resolved.backend_id,
            )))
        };
        Ok::<_, String>(Some((reservation, origin, selected)))
    })
    .await
    .map_err(|error| error.to_string())??;
    let Some((reservation, origin, selected)) = prepared else {
        return Ok(None);
    };
    let proposal = match origin {
        Source::Share(source) => Proposal::Share(Box::new(
            iris_transfer::executor::ShareMove::new(source, reservation),
        )),
        Source::Local(adapter) => Proposal::Local(Box::new(
            iris_transfer::executor::RetainedMoveProposal::propose(
                adapter,
                &selected,
                std::sync::Arc::clone(&runtime.job_store),
                reservation,
            )
            .await
            .map_err(|error| error.to_string())?,
        )),
    };
    let (src_physical, dst_physical, recovery_physical) = match &proposal {
        Proposal::Share(p) => p.review(),
        Proposal::Local(p) => p.review(),
    };
    let review = (
        src_physical.to_string_lossy().into_owned(),
        dst_physical.to_string_lossy().into_owned(),
        recovery_physical.to_string_lossy().into_owned(),
    );
    Ok(Some((proposal, review)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
