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
use super::path_routing::root_relative_path_for_backend;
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
fn is_retained_move_backend_id(id: &str) -> bool {
    id.starts_with("local") || id.starts_with("smb:")
}

#[cfg(windows)]
fn is_retained_share_endpoint(
    kind: iris_platform_integration::mount::VolumeKind,
    mapped: bool,
) -> bool {
    matches!(kind, iris_platform_integration::mount::VolumeKind::Smb) || mapped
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
        if source.local_path_is_lossy
            || !is_retained_move_backend_id(&src.0)
            || self.parse_virtual_path(src_path).is_some()
            || self.parse_virtual_path(dst_path).is_some()
        {
            return false;
        }
        let dst = self.drive_route_id(dst_path);
        let src_is_share = src.0.starts_with("smb:") || self.has_mapped_parent(src_path);
        let dst_is_share = dst.0.starts_with("smb:") || self.has_mapped_parent(dst_path);
        *src != dst && is_retained_move_backend_id(&dst.0) && !(src_is_share && dst_is_share)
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
    let runtime = super::app_runtime();
    let outcome =
        prepare_retained_proposal_inner(runtime.clone(), &item.source, &item.destination_path)
            .await;
    let review = outcome.map(|prepared| {
        prepared.map(|(proposal, review)| {
            runtime.store_retained_move_proposal(&job_id, proposal);
            review
        })
    });
    (job_id, item, review)
}

#[cfg(windows)]
async fn prepare_retained_proposal_inner(
    runtime: std::sync::Arc<AppRuntime>,
    source: &iris_core_domain::types::object::ObjectRef,
    destination_path: &str,
) -> Result<Option<(Proposal, RetainedMoveReview)>, String> {
    use iris_backends::localfs::move_pin::windows::ShareSource;
    enum Source {
        Share(Box<ShareSource>),
        Local(std::sync::Arc<LocalFsAdapter>),
    }
    let job_store = std::sync::Arc::clone(&runtime.job_store);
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
            || !matches!(dst_resolved.kind, VolumeKind::Local | VolumeKind::Smb)
        {
            return Err("Move destination backend changed before consent".into());
        }
        if !matches!(src_resolved.kind, VolumeKind::Local | VolumeKind::Smb)
            || root_relative_path_for_backend(src_path, &src_resolved).is_err()
            || !is_concrete_local_adapter(&src_resolved)
            || !is_concrete_local_adapter(&dst_resolved)
        {
            return Ok(None);
        }
        if !is_regular_source_file(src_path) || !retained_destination_available(dst_path) {
            return Ok(None);
        }
        let relative = root_relative_path_for_backend(dst_path, &dst_resolved)?;
        let from_share =
            is_retained_share_endpoint(src_resolved.kind, runtime.has_mapped_parent(src_path));
        let to_share =
            is_retained_share_endpoint(dst_resolved.kind, runtime.has_mapped_parent(dst_path));
        if from_share && to_share {
            return Err("Retained Move requires a local endpoint".into());
        }
        let selected = runtime.source_object_ref(&source, &src_resolved)?;

        let dst_adapter = LocalFsAdapter::new(dst_resolved.root_path, dst_resolved.backend_id);
        let reservation = if to_share {
            dst_adapter.reserve_share_destination(&relative)
        } else {
            dst_adapter.reserve_move_destination(&relative)
        }
        .map_err(|error| error.to_string())?;
        let origin = if from_share {
            Source::Share(Box::new(
                ShareSource::open(&src_resolved.root_path, &selected)
                    .map_err(|error| error.to_string())?,
            ))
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
            iris_transfer::executor::ShareMove::new(*source, reservation),
        )),
        Source::Local(adapter) => Proposal::Local(Box::new(
            iris_transfer::executor::RetainedMoveProposal::propose(
                adapter,
                &selected,
                job_store,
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

    #[cfg(windows)]
    #[test]
    fn mounted_smb_is_a_retained_move_endpoint_in_both_directions() {
        use iris_platform_integration::mount::NetworkMountProtocol;
        let temp = tempfile::tempdir().unwrap();
        use iris_platform_integration::mount::VolumeKind;
        let share = temp.path().join("share");
        let other_share = temp.path().join("other-share");
        let local = temp.path().join("local");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(&other_share).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        let share_source = share.join("from-share.bin");
        let local_source = local.join("from-local.bin");
        std::fs::write(&share_source, b"share").unwrap();
        std::fs::write(&local_source, b"local").unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        runtime
            .register_network_mount(&share, NetworkMountProtocol::Smb)
            .unwrap();
        runtime
            .register_network_mount(&other_share, NetworkMountProtocol::Smb)
            .unwrap();
        assert!(is_retained_share_endpoint(VolumeKind::Smb, false));
        assert!(!is_retained_share_endpoint(VolumeKind::Local, false));

        let from_share = runtime.object_ref_for_drop_path(&share_source).unwrap();
        let from_local = runtime.object_ref_for_drop_path(&local_source).unwrap();
        let canonical_share_source_path = std::fs::canonicalize(&share_source).unwrap();
        let canonical_share_source = runtime
            .object_ref_for_drop_path(&canonical_share_source_path)
            .unwrap();
        let canonical_share_directory = std::fs::canonicalize(&share).unwrap();
        let canonical_share_destination = canonical_share_directory.join("to-share.bin");
        let local_destination = local.join("to-local.bin");
        let share_destination = share.join("to-share.bin");
        let other_share_destination = other_share.join("to-other-share.bin");
        assert_eq!(
            runtime.resolve_backend(&canonical_share_source_path).kind,
            VolumeKind::Smb
        );
        assert_eq!(
            canonical_share_source.key.backend_id,
            from_share.key.backend_id
        );
        assert!(runtime.retained_move_candidate(
            &canonical_share_source,
            local_destination.to_string_lossy().as_ref(),
        ));
        assert!(runtime.retained_move_candidate(
            &from_local,
            canonical_share_destination.to_string_lossy().as_ref(),
        ));
        assert!(runtime
            .retained_move_candidate(&from_share, local_destination.to_string_lossy().as_ref(),));
        assert!(runtime
            .retained_move_candidate(&from_local, share_destination.to_string_lossy().as_ref(),));
        assert!(!runtime.retained_move_candidate(
            &from_share,
            other_share_destination.to_string_lossy().as_ref(),
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn unmapped_smb_share_prepares_moves_in_both_local_directions() {
        let Ok(share_name) = std::env::var("IRIS_TEST_SHARE_NAME") else {
            return;
        };
        use iris_platform_integration::mount::{
            list_mounted_volumes, mount_network_share, unmount_volume, NetworkMountProtocol,
            NetworkMountRequest, VolumeKind,
        };
        let request = NetworkMountRequest {
            protocol: NetworkMountProtocol::Smb,
            server: "localhost".into(),
            share_path: share_name.clone(),
            username: None,
        };
        eprintln!("retained SMB test: mounting fixture share");
        let mounted = tokio::task::spawn_blocking(move || mount_network_share(&request))
            .await
            .expect("SMB mount worker failed")
            .expect("could not mount test SMB share");
        assert!(
            mounted.remote.as_ref().is_some_and(|remote| {
                !remote.server.is_empty() && remote.remote_path.eq_ignore_ascii_case(&share_name)
            }),
            "mapped SMB drive must expose its server/share identity"
        );
        eprintln!("retained SMB test: mounted fixture share");
        // The local retained destination rejects reparse ancestors; the system temp path may use one.
        let workspace = std::env::current_dir().expect("get test working directory");
        let temp = tempfile::tempdir_in(workspace).expect("create local test directory");
        let share_dir = tempfile::tempdir_in(&mounted.mount_path)
            .expect("create test directory on mounted SMB share");
        let local_dir = temp.path().join("local");
        std::fs::create_dir_all(&local_dir).expect("create local source directory");
        eprintln!("retained SMB test: created share and local directories");
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let volumes = list_mounted_volumes().expect("enumerate mapped SMB drive");
        assert!(volumes.iter().any(|volume| {
            volume.mount_path == mounted.mount_path && volume.kind == VolumeKind::Smb
        }));
        runtime.sync_mounted_backends(&volumes);
        assert_eq!(
            runtime.resolve_backend(&mounted.mount_path).kind,
            VolumeKind::Smb
        );
        eprintln!("retained SMB test: discovery registered fixture share");

        let share_source_path = share_dir.path().join("from-share.bin");
        let local_source_path = local_dir.join("from-local.bin");
        let local_destination = local_dir.join("to-local.bin");
        let share_destination = share_dir.path().join("to-share.bin");
        let unicode_share_path = share_dir.path().join("共有ファイル.txt");
        let folder_share_path = share_dir.path().join("folder");
        std::fs::write(&share_source_path, b"share source").unwrap();
        std::fs::write(&local_source_path, b"local source").unwrap();
        std::fs::write(&unicode_share_path, b"unicode").unwrap();
        std::fs::create_dir(&folder_share_path).unwrap();

        let share_directory = runtime
            .object_ref_for_drop_path(share_dir.path())
            .expect("resolve SMB directory for listing");
        let rows = iris_backends::localfs::adapter::local_directory_entries(
            share_dir.path().to_path_buf(),
            share_directory.key.backend_id,
            share_directory.key.stable_id,
        )
        .await
        .expect("open SMB directory listing");
        use futures_util::TryStreamExt;
        let rows = rows
            .try_collect::<Vec<_>>()
            .await
            .expect("read SMB directory listing");
        let share_row = rows
            .iter()
            .find(|row| row.name().name == "from-share.bin")
            .expect("SMB listing omitted its regular file");
        assert!(
            share_row.name().is_type_known
                && !share_row.name().is_dir
                && !share_row.name().is_symlink
        );
        let iris_core_domain::types::list::ListedEntry::WithMeta(share_meta) = share_row else {
            panic!("SMB listing omitted regular-file metadata")
        };
        let expected_meta = std::fs::metadata(&share_source_path).expect("read SMB file metadata");
        assert_eq!(share_meta.size, Some(expected_meta.len()));
        assert_eq!(share_meta.mtime, expected_meta.modified().ok());
        assert_eq!(share_meta.ctime, expected_meta.created().ok());
        assert!(rows.iter().any(|row| row.name().name == "共有ファイル.txt"));
        let folder_row = rows
            .iter()
            .find(|row| row.name().name == "folder")
            .expect("SMB listing omitted its directory");
        assert!(folder_row.name().is_type_known && folder_row.name().is_dir);

        let share_source = runtime
            .object_ref_for_drop_path(&share_source_path)
            .expect("resolve SMB source file");
        let local_source = runtime
            .object_ref_for_drop_path(&local_source_path)
            .expect("resolve local source file");
        let canonical_share_directory =
            std::fs::canonicalize(share_dir.path()).expect("canonicalize SMB folder");
        let canonical_local_directory =
            std::fs::canonicalize(&local_dir).expect("canonicalize local folder");
        let canonical_share_source_path =
            std::fs::canonicalize(&share_source_path).expect("canonicalize SMB source");
        let canonical_local_source_path =
            std::fs::canonicalize(&local_source_path).expect("canonicalize local source");
        let canonical_local_destination = canonical_local_directory.join("to-local-verbatim.bin");
        let canonical_share_destination = canonical_share_directory.join("to-share-verbatim.bin");
        let canonical_share_source = runtime
            .object_ref_for_drop_path(&canonical_share_source_path)
            .expect("resolve canonicalized SMB source file");
        let canonical_local_source = runtime
            .object_ref_for_drop_path(&canonical_local_source_path)
            .expect("resolve canonicalized local source file");
        assert_eq!(
            runtime
                .resolve_backend(&canonical_share_directory)
                .backend_id,
            runtime.resolve_backend(share_dir.path()).backend_id,
            "canonicalized folder must use the same registered share route"
        );
        assert_eq!(
            canonical_share_source.key.backend_id, share_source.key.backend_id,
            "canonicalized listing path must keep the SMB backend identity"
        );
        assert_eq!(
            canonical_share_source.key.stable_id, share_source.key.stable_id,
            "canonicalized and mapped-drive paths must use the same LocalFS entry key"
        );
        assert!(!runtime.has_mapped_parent(&share_source_path));
        assert!(!runtime.has_mapped_parent(&share_destination));
        assert!(runtime
            .retained_move_candidate(&share_source, local_destination.to_string_lossy().as_ref(),));
        assert!(runtime
            .retained_move_candidate(&local_source, share_destination.to_string_lossy().as_ref(),));
        assert!(runtime.retained_move_candidate(
            &canonical_share_source,
            canonical_local_destination.to_string_lossy().as_ref(),
        ));
        assert!(runtime.retained_move_candidate(
            &canonical_local_source,
            canonical_share_destination.to_string_lossy().as_ref(),
        ));
        eprintln!("retained SMB test: ordinary and canonicalized move routes are candidates");

        let (share_proposal, share_review) = prepare_retained_proposal_inner(
            runtime.clone(),
            &canonical_share_source,
            canonical_local_destination.to_string_lossy().as_ref(),
        )
        .await
        .expect("share-to-local preparation failed")
        .expect("share-to-local move was not eligible");
        eprintln!("retained SMB test: prepared share-to-local move");
        assert!(matches!(&share_proposal, Proposal::Share(_)));
        assert!(share_review.2.ends_with(".iris-recovery"));

        let (local_proposal, _) = prepare_retained_proposal_inner(
            runtime.clone(),
            &canonical_local_source,
            canonical_share_destination.to_string_lossy().as_ref(),
        )
        .await
        .expect("local-to-share preparation failed")
        .expect("local-to-share move was not eligible");
        eprintln!("retained SMB test: prepared local-to-share move");
        assert!(matches!(&local_proposal, Proposal::Local(_)));
        drop((share_proposal, local_proposal));
        drop(share_dir);
        unmount_volume(&mounted.mount_path).expect("unmount test SMB share");
        let volumes = list_mounted_volumes().expect("enumerate after SMB unmount");
        runtime.sync_mounted_backends(&volumes);
        assert_eq!(
            runtime.resolve_backend(&mounted.mount_path).kind,
            VolumeKind::Local
        );
        println!("IRIS_UNMAPPED_SMB_RETAINED_MOVE_OK");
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
