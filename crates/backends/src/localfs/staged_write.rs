use crate::common::rename_no_replace;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::options::ConflictResolution;
use iris_platform_integration::path::numbered_sibling_path;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Staged writes own an exclusively created sibling directory and commit only after the stream completes.
/// Streamed regular-file overwrites stage; copy and existing-symlink overwrite paths remain direct.
/// Drop removes owned staging on errors and cancelled futures.
///
/// Existing regular files are updated in place so their mode, ACLs, xattrs and
/// other file-object metadata survive. On Windows, absent destinations are
/// finalized after the stream through a handle-relative sentinel (`NtCreateFile`
/// with `RootDirectory` bound to the verified destination-parent handle) and a
/// handle-bound no-replace rename anchored to the same handle, then the
/// direct-parent reference DACL is applied to the same installed handle with
/// DELETE sharing denied;
/// elsewhere absent destinations keep the no-replace rename fast path with no
/// second copy. The precreated staged identity and parent identity are bound
/// at creation, the writer handle is verified before any payload, and the
/// final handle is verified again before broadening its DACL. A concurrent
/// regular-file creator is updated in place, while links and non-regular
/// entries fail closed. On Unix the staging directory has mode 0o700; on
/// Windows it is created atomically with a protected owner-only DACL
/// (`CreateDirectoryW` plus explicit `SECURITY_ATTRIBUTES` carrying an
/// owner-rights ACE with object/container inheritance), so children inherit a
/// private DACL before any payload path exists and the staged file stays
/// owner-only for the whole stream. macOS ACL privacy is separate unverified
/// work and is not claimed here.
pub(super) struct WriteDestination {
    path: PathBuf,
    pub(super) staging_dir: Option<PathBuf>,
    overwrite_identity: Option<StableId>,
    #[cfg(windows)]
    pub(super) stage_identity: Option<StableId>,
    #[cfg(windows)]
    parent_identity: Option<StableId>,
}

impl WriteDestination {
    pub(super) fn new(dst: &Path, resolution: &ConflictResolution) -> Result<Self, BackendError> {
        if matches!(resolution, ConflictResolution::Overwrite) {
            return Ok(Self {
                path: dst.to_path_buf(),
                staging_dir: None,
                overwrite_identity: None,
                #[cfg(windows)]
                stage_identity: None,
                #[cfg(windows)]
                parent_identity: None,
            });
        }
        Self::new_staged(dst)
    }

    pub(super) fn new_streamed(
        dst: &Path,
        resolution: &ConflictResolution,
        stage_regular_overwrite: bool,
    ) -> Result<Self, BackendError> {
        // Unsupported targets keep the previous direct-overwrite behavior:
        // no identity capture and no staging, so existing writes keep working.
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let _ = stage_regular_overwrite;
            return Self::new(dst, resolution);
        }
        if !stage_regular_overwrite || !matches!(resolution, ConflictResolution::Overwrite) {
            return Self::new(dst, resolution);
        }
        match std::fs::symlink_metadata(dst) {
            Ok(metadata) if metadata.file_type().is_file() => {
                let identity = capture_regular_identity(dst)?;
                Self::new_staged_inner(dst, Some(identity))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::new_staged_inner(dst, None)
            }
            Ok(_) => Self::new(dst, resolution),
            Err(error) => Err(BackendError::Internal(Box::new(error))),
        }
    }

    pub(super) fn new_staged(dst: &Path) -> Result<Self, BackendError> {
        Self::new_staged_inner(dst, None)
    }

    fn new_staged_inner(
        dst: &Path,
        overwrite_identity: Option<StableId>,
    ) -> Result<Self, BackendError> {
        let parent = dst.parent().ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::other("destination has no parent")))
        })?;
        // Ensure the destination parent exists before capturing its identity
        // so valid writes to a missing parent do not fail closed here; the
        // reservation below re-ensures it idempotently before creating staging.
        std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
        #[cfg(windows)]
        let expected_parent = crate::localfs::stable_id::get_stable_id(parent)
            .map_err(|e| {
                std::io::Error::other(format!("staging parent identity unavailable: {e:?}"))
            })
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let reserve = || -> Result<Self, BackendError> {
            std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
            static NEXT_WRITE_ID: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT_WRITE_ID.fetch_add(1, Ordering::Relaxed);
                let dir = parent.join(format!(".iris-write-{}-{id}", std::process::id()));
                #[cfg(unix)]
                let dir_created = {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&dir)
                };
                #[cfg(windows)]
                let dir_created = crate::common::create_private_staging_dir(&dir);
                #[cfg(not(any(unix, windows)))]
                let dir_created = std::fs::create_dir(&dir);
                match dir_created {
                    Ok(()) => {
                        // Windows precreates the empty payload so the private
                        // DACL exists before any payload bytes are staged;
                        // exclusive creation fails closed on a planted entry and
                        // the caller retries with a fresh id. Unix keeps the
                        // long-standing fast path: only the 0o700 directory is
                        // created here and the payload file is created by the
                        // writer (`create_new` for ranges, truncate-create for
                        // streams), so no extra file is precreated there.
                        #[cfg(windows)]
                        {
                            let staged_path = dir.join("data");
                            match std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&staged_path)
                            {
                                Ok(file) => {
                                    use std::os::windows::io::AsHandle as _StageHandleExt;
                                    let staged_id =
                                        match crate::localfs::stable_id::get_stable_id_from_handle(
                                            file.as_handle(),
                                        ) {
                                            Ok(staged_id) => staged_id,
                                            Err(error) => {
                                                drop(file);
                                                let _ = std::fs::remove_file(&staged_path);
                                                let _ = std::fs::remove_dir(&dir);
                                                return Err(error);
                                            }
                                        };
                                    drop(file);
                                    return Ok(Self {
                                        path: staged_path,
                                        staging_dir: Some(dir),
                                        overwrite_identity: overwrite_identity.clone(),
                                        stage_identity: Some(staged_id),
                                        parent_identity: Some(expected_parent.clone()),
                                    });
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                                    let _ = std::fs::remove_dir(&dir);
                                    continue;
                                }
                                Err(error) => {
                                    let _ = std::fs::remove_file(dir.join("data"));
                                    let _ = std::fs::remove_dir(&dir);
                                    return Err(BackendError::Internal(Box::new(error)));
                                }
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            return Ok(Self {
                                path: dir.join("data"),
                                staging_dir: Some(dir),
                                overwrite_identity: overwrite_identity.clone(),
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(BackendError::Internal(Box::new(e))),
                }
            }
        };
        reserve()
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Bind Copy Undo to the staged file, never to a later occupant of the public path.
    pub(super) fn install_id(&self, resolution: &ConflictResolution) -> Option<StableId> {
        if self.staging_dir.is_none() || matches!(resolution, ConflictResolution::Overwrite) {
            return None;
        }
        #[cfg(windows)]
        {
            self.stage_identity.clone()
        }
        #[cfg(not(windows))]
        {
            super::stable_id::get_stable_id(self.path()).ok()
        }
    }

    pub(super) fn install(
        self,
        dst: &Path,
        resolution: &ConflictResolution,
    ) -> Result<PathBuf, BackendError> {
        if self.staging_dir.is_none() {
            return Ok(self.path.clone());
        }
        if matches!(resolution, ConflictResolution::Overwrite) {
            #[cfg(windows)]
            {
                let expected_stage = self.stage_identity.as_ref().ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged overwrite lacks bound stage identity",
                    )))
                })?;
                let expected_parent = self.parent_identity.as_ref().ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged overwrite lacks bound parent identity",
                    )))
                })?;
                commit_staged_overwrite(
                    &self.path,
                    dst,
                    self.overwrite_identity.as_ref(),
                    Some(expected_stage),
                    Some(expected_parent),
                )?;
            }
            #[cfg(not(windows))]
            commit_staged_overwrite(&self.path, dst, self.overwrite_identity.as_ref())?;
            return Ok(dst.to_path_buf());
        }

        #[cfg(windows)]
        {
            let expected_stage = self.stage_identity.as_ref().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staged install lacks bound stage identity",
                )))
            })?;
            let expected_parent = self.parent_identity.as_ref().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staged install lacks bound parent identity",
                )))
            })?;
            install_staged_with_conflict(
                &self.path,
                dst,
                resolution,
                expected_stage,
                expected_parent,
            )
        }
        #[cfg(not(windows))]
        {
            install_staged_with_conflict(&self.path, dst, resolution)
        }
    }
}

#[cfg(windows)]
pub(super) fn open_verified_staged_writer(
    path: &Path,
    expected: &StableId,
) -> Result<std::fs::File, BackendError> {
    use std::os::windows::fs::{
        MetadataExt as _VerifiedMetaExt, OpenOptionsExt as _VerifiedOpenExt,
    };
    use std::os::windows::io::AsHandle as _VerifiedHandleExt;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    };
    // FILE_SHARE_DELETE lets Drop remove the staging file while this writer
    // handle is still open during task cancellation. Linux unlinks open files;
    // without DELETE sharing Windows would leak the staging directory.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .access_mode(GENERIC_WRITE | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = file
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    let attrs = metadata.file_attributes();
    if !metadata.is_file()
        || (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
    {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged file is not a regular non-reparse file: {}",
                path.display()
            ),
        ))));
    }
    let actual = crate::localfs::stable_id::get_stable_id_from_handle(file.as_handle())?;
    if actual != *expected {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("staged file identity changed: {}", path.display()),
        ))));
    }
    // Fail closed on the exact handle before any payload: the staged file must
    // carry the single inherited OWNER RIGHTS allow ACE. The check runs through
    // the audited Windows security boundary against the open handle, never a
    // pathname, so a swapped or broadened DACL cannot reach the stream.
    crate::common::windows_security_operation(
        crate::common::WindowsSecurityOperation::VerifyStagedWriterDacl {
            handle: file.as_handle(),
        },
    )
    .map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(file)
}

impl Drop for WriteDestination {
    fn drop(&mut self) {
        if let Some(dir) = &self.staging_dir {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Commit an overwrite after the stream completes without replacing regular-file metadata.
/// Existing files are updated in place; on Windows absent destinations are
/// finalized through a handle-relative sentinel and handle-bound rename anchored
/// to the verified parent, then the reference DACL is applied to the same
/// installed handle, while
/// elsewhere they use the no-replace rename fast path directly. If a
/// concurrent regular-file creator wins, update that file in place; links and
/// non-regular entries are rejected. The final in-place write is not atomic,
/// but cancellation during streaming leaves the existing destination untouched.
#[cfg(not(windows))]
fn commit_staged_overwrite(
    src: &Path,
    dst: &Path,
    expected: Option<&StableId>,
) -> Result<(), BackendError> {
    if let Some(expected_id) = expected {
        // Identity-bound overwrite selected against an existing regular file:
        // reopen no-follow, compare identity on that same handle, and only
        // then update the verified object in place. A disappeared or replaced
        // target fails closed without creating a parent-DACL file or touching
        // the racer.
        return copy_staged_into_verified(src, dst, expected_id);
    }
    match std::fs::symlink_metadata(dst) {
        Ok(_) => copy_staged_into_place(src, dst),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let install = rename_no_replace(src, dst);
            match install {
                Ok(()) => Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(dst) =>
                {
                    // Never replace a racer with the stage file's inherited metadata.
                    copy_staged_into_place(src, dst)
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        }
        Err(error) => Err(BackendError::Internal(Box::new(error))),
    }
}

#[cfg(windows)]
fn commit_staged_overwrite(
    src: &Path,
    dst: &Path,
    expected: Option<&StableId>,
    expected_stage: Option<&StableId>,
    expected_parent: Option<&StableId>,
) -> Result<(), BackendError> {
    if let Some(expected_id) = expected {
        // Identity-bound overwrite selected against an existing regular file:
        // reopen no-follow, compare identity on that same handle, and only
        // then update the verified object in place. A disappeared or replaced
        // target fails closed without creating a parent-DACL file or touching
        // the racer.
        return copy_staged_into_verified(src, dst, expected_id);
    }
    let (stage_id, parent_id) = match (expected_stage, expected_parent) {
        (Some(stage), Some(parent)) => (stage, parent),
        _ => {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "staged finalization requires bound stage and parent identity",
            ))));
        }
    };
    match std::fs::symlink_metadata(dst) {
        Ok(_) => copy_staged_into_place(src, dst),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let install = crate::common::finalize_staged_absent(
                src,
                dst,
                &stage_id.to_string(),
                &parent_id.to_string(),
            );
            match install {
                Ok(()) => Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(dst) =>
                {
                    // Never replace a racer with the stage file's inherited metadata.
                    copy_staged_into_place(src, dst)
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        }
        Err(error) => Err(BackendError::Internal(Box::new(error))),
    }
}

/// Staged-install variant of conflict handling for `WriteDestination` only.
/// On Windows absent candidates are finalized through a handle-relative sentinel
/// and handle-bound rename anchored to the verified parent, then the reference
/// DACL is applied to the same installed handle; elsewhere this keeps the
/// no-replace rename fast path
/// with no second copy. Existing entries keep conflict/skip/rename behavior
/// with no-replace races as the authority.
/// Identity-bound Move sources retain the same no-replace conflict handling.
#[cfg(not(windows))]
fn install_staged_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
) -> Result<PathBuf, BackendError> {
    install_with_conflict(src, dst, resolution)
}

#[cfg(windows)]
fn install_staged_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
    expected_stage: &StableId,
    expected_parent: &StableId,
) -> Result<PathBuf, BackendError> {
    if matches!(resolution, ConflictResolution::Overwrite) {
        commit_staged_overwrite(src, dst, None, Some(expected_stage), Some(expected_parent))?;
        return Ok(dst.to_path_buf());
    }
    let mut candidate = dst.to_path_buf();
    let mut suffixes = 1u64..=u64::MAX;
    loop {
        match std::fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match crate::common::finalize_staged_absent(
                    src,
                    &candidate,
                    &expected_stage.to_string(),
                    &expected_parent.to_string(),
                ) {
                    Ok(()) => return Ok(candidate),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::AlreadyExists
                            || is_occupied(&candidate) =>
                    {
                        // A racer won between the absent check and the no-replace
                        // rename; fall through to occupied handling below.
                    }
                    Err(error) => return Err(BackendError::Internal(Box::new(error))),
                }
            }
            Err(error) => return Err(BackendError::Internal(Box::new(error))),
            Ok(_) => {}
        }
        // Occupied: files, directories and dangling links all classify as taken.
        if matches!(resolution, ConflictResolution::Rename) {
            let index = suffixes.next().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::other(
                    "sibling name suffixes exhausted",
                )))
            })?;
            candidate = numbered_sibling_path(dst, index);
        } else {
            return Err(conflict_for(&candidate.to_string_lossy()));
        }
    }
}

/// Capture the stable identity of an existing regular destination through a
/// no-follow handle at selection time. The identity is read from the opened
/// handle itself, never from a second path lookup, so a link swap between the
/// metadata probe and the open cannot bind the wrong object.
fn capture_regular_identity(dst: &Path) -> Result<StableId, BackendError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(dst)
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let metadata = file
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let attrs = metadata.file_attributes();
        if !metadata.is_file()
            || (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "staged overwrite destination is not a regular file: {}",
                    dst.display()
                ),
            ))));
        }
        crate::localfs::stable_id::get_stable_id_from_handle(file.as_handle())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const NOFOLLOW: i32 = 0o400000;
        #[cfg(target_os = "macos")]
        const NOFOLLOW: i32 = 0x100;
        #[cfg(target_os = "linux")]
        const NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const NONBLOCK: i32 = 0x0004;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW | NONBLOCK)
            .open(dst)
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let metadata = file
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        if !metadata.is_file() {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "staged overwrite destination is not a regular file: {}",
                    dst.display()
                ),
            ))));
        }
        crate::localfs::stable_id::get_stable_id_from_metadata(dst, &metadata)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = dst;
        Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "staged overwrite safety is unavailable on this platform",
        ))))
    }
}

/// Read the stable identity from an already-opened destination handle. The
/// handle was opened no-follow, so this describes the exact object that will
/// be truncated, not whatever path currently resolves to.
fn stable_id_from_opened_target(
    dst: &Path,
    target: &std::fs::File,
) -> Result<StableId, BackendError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let _ = dst;
        crate::localfs::stable_id::get_stable_id_from_handle(target.as_handle())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let metadata = target
            .metadata()
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        crate::localfs::stable_id::get_stable_id_from_metadata(dst, &metadata)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (dst, target);
        Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "staged overwrite safety is unavailable on this platform",
        ))))
    }
}

/// Copy staged bytes into the exact destination object selected at staging
/// time. The destination is reopened no-follow and its handle identity is
/// compared on that same handle before any truncation. Disappearance or a
/// changed identity fails closed without creating a new file or modifying the
/// replacement.
fn copy_staged_into_verified(
    src: &Path,
    dst: &Path,
    expected: &StableId,
) -> Result<(), BackendError> {
    let mut staged = std::fs::File::open(src).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let mut target =
        open_destination_nofollow(dst).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = target
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    #[cfg(windows)]
    let is_regular = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.is_file()
            && metadata.file_attributes()
                & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)
                == 0
    };
    #[cfg(not(windows))]
    let is_regular = metadata.is_file();
    if !is_regular {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination is not a regular file: {}",
                dst.display()
            ),
        ))));
    }
    let actual = stable_id_from_opened_target(dst, &target)?;
    if actual != *expected {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination identity changed: {}",
                dst.display()
            ),
        ))));
    }
    target
        .set_len(0)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    std::io::copy(&mut staged, &mut target).map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(())
}

/// Copy staged bytes into the existing destination file object.
///
/// Open the existing destination without following a newly substituted link,
/// validate the opened handle as a regular file, and only then truncate and copy.
/// Staging keeps the target file's mode, ACLs, xattrs and other security
/// metadata attached to its file object; it does not make the final in-place
/// commit atomic, so an I/O error during commit can leave partial new contents.
fn copy_staged_into_place(src: &Path, dst: &Path) -> Result<(), BackendError> {
    let mut staged = std::fs::File::open(src).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let mut target =
        open_destination_nofollow(dst).map_err(|e| BackendError::Internal(Box::new(e)))?;
    let metadata = target
        .metadata()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    #[cfg(windows)]
    let is_regular = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    };
    #[cfg(not(windows))]
    let is_regular = metadata.is_file();
    if !is_regular {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "staged overwrite destination is not a regular file: {}",
                dst.display()
            ),
        ))));
    }
    target
        .set_len(0)
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
    std::io::copy(&mut staged, &mut target).map_err(|e| BackendError::Internal(Box::new(e)))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_destination_nofollow(dst: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "linux")]
    const NOFOLLOW: i32 = 0o400000;
    #[cfg(target_os = "macos")]
    const NOFOLLOW: i32 = 0x100;
    #[cfg(target_os = "linux")]
    const NONBLOCK: i32 = 0o4000;
    #[cfg(target_os = "macos")]
    const NONBLOCK: i32 = 0x0004;
    // O_NONBLOCK prevents an adversarial FIFO replacement from hanging this
    // synchronous commit; it has no effect on regular-file I/O.
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(dst)
}

#[cfg(windows)]
fn open_destination_nofollow(dst: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dst)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_destination_nofollow(_dst: &Path) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "staged overwrite safety is unavailable on this platform",
    ))
}

pub(super) fn install_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
) -> Result<PathBuf, BackendError> {
    install_with_conflict_using(src, dst, resolution, rename_no_replace)
}

pub(super) fn conflict_for(display_path: &str) -> BackendError {
    BackendError::Conflict {
        object: Box::new(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("local".to_string()),
                stable_id: StableId("unknown".to_string()),
            },
            parent_stable_id: None,
            display_path: display_path.to_string(),
        }),
    }
}

fn is_occupied(path: &Path) -> bool {
    // symlink_metadata treats files, directories and dangling links as taken.
    std::fs::symlink_metadata(path).is_ok()
}

pub(super) fn install_with_conflict_using(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf, BackendError> {
    if matches!(resolution, ConflictResolution::Overwrite) {
        std::fs::rename(src, dst).map_err(|e| BackendError::Internal(Box::new(e)))?;
        return Ok(dst.to_path_buf());
    }
    let mut candidate = dst.to_path_buf();
    let mut suffixes = 1u64..=u64::MAX;
    loop {
        match rename(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) => {
                // Normalize every destination-type collision: files, directories and
                // dangling links must classify as Conflict (or retry for Rename).
                // Some filesystems report directory collisions without AlreadyExists,
                // so an existing entry always means occupied here.
                let occupied =
                    e.kind() == std::io::ErrorKind::AlreadyExists || is_occupied(&candidate);
                if !occupied {
                    return Err(BackendError::Internal(Box::new(e)));
                }
                if matches!(resolution, ConflictResolution::Rename) {
                    let index = suffixes.next().ok_or_else(|| {
                        BackendError::Internal(Box::new(std::io::Error::other(
                            "sibling name suffixes exhausted",
                        )))
                    })?;
                    candidate = numbered_sibling_path(dst, index);
                } else {
                    return Err(conflict_for(&candidate.to_string_lossy()));
                }
            }
        }
    }
}
