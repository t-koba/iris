#[cfg(unix)]
mod unix;
use crate::common::rename_no_replace;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::options::ConflictResolution;
use iris_platform_integration::path::numbered_sibling_path;
use std::fs::File;
use std::io::{self, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Staged writes own an exclusively created sibling directory and commit only after the stream completes.
/// Streamed regular-file overwrites stage; links are never opened through to their targets.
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
/// entries fail closed. Unix requests mode 0o700 and requires owner-only
/// access for overwrite recovery and exclusive write access for new files. On
/// Windows it is created atomically with a protected owner-only DACL
/// (`CreateDirectoryW` plus explicit `SECURITY_ATTRIBUTES` carrying an
/// owner-rights ACE with object/container inheritance), so children inherit a
/// private DACL before any payload path exists and the staged file stays
/// owner-only for the whole stream. macOS ACL privacy is separate unverified
/// work and is not claimed here.
pub(super) struct WriteDestination {
    path: PathBuf,
    #[cfg(unix)]
    stage: unix::Stage,
    overwrite_identity: Option<StableId>,
    #[cfg(windows)]
    pub(super) stage_identity: StableId,
    #[cfg(windows)]
    parent_identity: StableId,
}

impl WriteDestination {
    pub(super) fn new(dst: &Path, resolution: &ConflictResolution) -> Result<Self, BackendError> {
        Self::prepare(dst, resolution, None)
    }

    pub(super) fn prepare(
        dst: &Path,
        resolution: &ConflictResolution,
        copy: Option<(&mut File, bool)>,
    ) -> Result<Self, BackendError> {
        let identity = if matches!(resolution, ConflictResolution::Overwrite) {
            match std::fs::symlink_metadata(dst) {
                Ok(meta) if meta.is_file() => Some(capture_regular_identity(dst)?),
                Ok(meta) if meta.is_symlink() => return Err(conflict_for(&dst.to_string_lossy())),
                Ok(_) => return Err(internal(io::Error::other("not a regular file"))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(internal(error)),
            }
        } else {
            None
        };
        let target = Self::reserve(dst, identity)?;
        #[cfg(unix)]
        let target = {
            let mut target = target;
            target
                .stage
                .initialize(copy, target.overwrite_identity.is_some())?;
            target
        };
        #[cfg(windows)]
        if let Some((source, _)) = copy {
            let mut file = target.writer()?;
            io::copy(source, &mut file).map_err(internal)?;
            file.sync_all().map_err(internal)?;
        }
        Ok(target)
    }

    #[cfg(test)]
    pub(super) fn new_staged(dst: &Path) -> Result<Self, BackendError> {
        Self::new(dst, &ConflictResolution::Fail)
    }

    fn reserve(dst: &Path, overwrite_identity: Option<StableId>) -> Result<Self, BackendError> {
        let parent = dst.parent().ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::other("destination has no parent")))
        })?;
        // Ensure the destination parent exists before capturing its identity
        // so valid writes to a missing parent do not fail closed here.
        std::fs::create_dir_all(parent).map_err(|e| BackendError::Internal(Box::new(e)))?;
        #[cfg(windows)]
        let expected_parent = crate::localfs::stable_id::get_stable_id(parent)
            .map_err(|e| {
                std::io::Error::other(format!("staging parent identity unavailable: {e:?}"))
            })
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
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

                                    overwrite_identity,
                                    stage_identity: staged_id,
                                    parent_identity: expected_parent,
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
                            stage: unix::Stage::open(&dir)?,

                            overwrite_identity,
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(BackendError::Internal(Box::new(e))),
            }
        }
    }

    pub(super) fn writer(&self) -> Result<File, BackendError> {
        #[cfg(unix)]
        {
            self.stage.writer().map_err(internal)
        }
        #[cfg(windows)]
        {
            open_verified_staged_writer(&self.path, &self.stage_identity)
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The transport checked its server handle before close. Refresh the
    /// mounted view too: a cached zero length must never drive an overwrite.
    pub(super) fn refresh_upload(&mut self, length: u64) -> Result<(), BackendError> {
        #[cfg(unix)]
        let file = self.stage.refresh().map_err(internal)?;
        #[cfg(windows)]
        let file =
            open_verified_stage(&self.path, &self.stage_identity, File::options().read(true))?;
        #[cfg(windows)]
        let file = &file;
        let complete = fresh_stage_size(file).map_err(internal)? == length;
        if !complete {
            return Err(internal(io::Error::other("mounted stage length changed")));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn verification_file(&self) -> io::Result<&File> {
        self.stage.data()
    }

    /// Bind Copy Undo to the staged file, never to a later occupant of the public path.
    pub(super) fn install_id(&self, resolution: &ConflictResolution) -> Option<StableId> {
        if matches!(resolution, ConflictResolution::Overwrite) {
            return None;
        }
        #[cfg(windows)]
        {
            Some(self.stage_identity.clone())
        }
        #[cfg(not(windows))]
        {
            stable_id_from_opened_target(&self.path, self.stage.data().ok()?).ok()
        }
    }

    pub(super) fn install(
        self,
        dst: &Path,
        resolution: &ConflictResolution,
    ) -> Result<PathBuf, BackendError> {
        self.install_stream(dst, resolution, false)
    }

    pub(super) fn install_stream(
        &self,
        dst: &Path,
        resolution: &ConflictResolution,
        network_mount: bool,
    ) -> Result<PathBuf, BackendError> {
        #[cfg(unix)]
        self.stage
            .verify(
                self.path
                    .parent()
                    .ok_or_else(|| internal(io::Error::other("missing stage directory")))?,
            )
            .map_err(internal)?;
        // NFS LINK creates a name without replacement (RFC 1813 §3.3.15,
        // RFC 7530 §13.1.4.3). Never retry an uncertain result under a
        // different name or with RENAME, even for a previously absent overwrite.
        #[cfg(unix)]
        if network_mount && self.overwrite_identity.is_none() {
            return install_with_conflict_using(
                &self.path,
                dst,
                &ConflictResolution::Fail,
                |_, candidate| self.stage.link(candidate),
            );
        }
        #[cfg(windows)]
        let _ = network_mount;
        if matches!(resolution, ConflictResolution::Overwrite) {
            commit_staged_overwrite(self, dst)?;
            return Ok(dst.to_path_buf());
        }
        #[cfg(unix)]
        {
            install_with_conflict_using(&self.path, dst, resolution, |_, candidate| {
                self.stage.publish(candidate)
            })
        }
        #[cfg(windows)]
        {
            install_staged_with_conflict(
                &self.path,
                dst,
                resolution,
                &self.stage_identity,
                &self.parent_identity,
            )
        }
    }
}

pub(super) fn fresh_stage_size(file: &File) -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{statx, AtFlags, StatxFlags};
        let stat = statx(
            file,
            "",
            AtFlags::EMPTY_PATH | AtFlags::STATX_FORCE_SYNC,
            StatxFlags::SIZE,
        )?;
        if stat.stx_mask & StatxFlags::SIZE.bits() == 0 {
            return Err(io::Error::other("missing mounted stage size"));
        }
        Ok(stat.stx_size)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(file.metadata()?.len())
}

#[cfg(windows)]
pub(super) fn open_verified_staged_writer(
    path: &Path,
    expected: &StableId,
) -> Result<std::fs::File, BackendError> {
    open_verified_stage(path, expected, File::options().write(true))
}

#[cfg(windows)]
fn open_verified_stage(
    path: &Path,
    expected: &StableId,
    options: &mut std::fs::OpenOptions,
) -> Result<File, BackendError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    // Generic read and write both include READ_CONTROL. Keep Rust's default
    // delete sharing so cancellation can clean up an open stream.
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(internal)?;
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
    verify_private_file(&file).map_err(internal)?;
    Ok(file)
}

#[cfg(windows)]
fn verify_private_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsHandle;
    crate::common::windows_security_operation(
        crate::common::WindowsSecurityOperation::VerifyStagedWriterDacl {
            handle: file.as_handle(),
        },
    )
}

impl Drop for WriteDestination {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent() {
            #[cfg(unix)]
            self.stage.cleanup(dir);
            #[cfg(windows)]
            {
                let _ = std::fs::remove_file(&self.path);
                let _ = std::fs::remove_dir(dir);
            }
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
fn commit_staged_overwrite(target: &WriteDestination, dst: &Path) -> Result<(), BackendError> {
    let expected = target.overwrite_identity.as_ref();
    if expected.is_none() {
        match std::fs::symlink_metadata(dst) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                #[cfg(windows)]
                let install = crate::common::finalize_staged_absent(
                    &target.path,
                    dst,
                    &target.stage_identity.to_string(),
                    &target.parent_identity.to_string(),
                );
                #[cfg(unix)]
                let install = target.stage.publish(dst);
                match install {
                    Ok(()) => return Ok(()),
                    Err(error)
                        if error.kind() == io::ErrorKind::AlreadyExists || is_occupied(dst) => {}
                    Err(error) => return Err(internal(error)),
                }
            }
            Err(error) => return Err(internal(error)),
        }
    }
    #[cfg(windows)]
    let staged = open_verified_stage(
        &target.path,
        &target.stage_identity,
        File::options().read(true),
    )?;
    #[cfg(unix)]
    let staged = target.stage.reader().map_err(internal)?;
    copy_staged_into_place(staged, target, dst, expected)
}

#[cfg(windows)]
fn install_staged_with_conflict(
    src: &Path,
    dst: &Path,
    resolution: &ConflictResolution,
    expected_stage: &StableId,
    expected_parent: &StableId,
) -> Result<PathBuf, BackendError> {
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

fn copy_staged_into_place(
    mut staged: File,
    owner: &WriteDestination,
    dst: &Path,
    expected: Option<&StableId>,
) -> Result<(), BackendError> {
    let mut target =
        iris_platform_integration::copy::open_for_replacement(dst).map_err(internal)?;
    if let Some(id) = expected {
        if stable_id_from_opened_target(dst, &target)? != *id {
            return Err(internal(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged overwrite destination identity changed",
            )));
        }
    }
    // Serialize cooperating writers across the entire backup and commit.
    target.try_lock().map_err(|e| internal(e.into()))?;
    let size = staged.metadata().map_err(internal)?.len();
    replace_contents(&mut target, owner, |file| {
        write_exact_contents(&mut staged, file, size)
    })
}

fn internal(error: io::Error) -> BackendError {
    match error.kind() {
        io::ErrorKind::StorageFull => BackendError::StorageFull,
        _ => BackendError::Internal(Box::new(error)),
    }
}

fn write_exact_contents(input: &mut File, output: &mut File, size: u64) -> io::Result<()> {
    output.rewind()?;
    if io::copy(input, output)? != size {
        return Err(io::Error::other("file size changed during replacement"));
    }
    output.set_len(size)?;
    output.sync_all()
}

/// The backup is inside the private staging directory. Never rename over the
/// destination: its identity, ACLs and other file-object metadata must survive.
fn replace_contents(
    target: &mut File,
    owner: &WriteDestination,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), BackendError> {
    let meta = target.metadata().map_err(internal)?;
    let backup_path = &owner.path.with_file_name("original");
    #[cfg(unix)]
    let mut original = owner.stage.backup()?;
    #[cfg(windows)]
    let mut original = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(backup_path)
        .map_err(internal)?;
    #[cfg(windows)]
    if let Err(error) = verify_private_file(&original) {
        drop(original);
        let _ = std::fs::remove_file(backup_path);
        return Err(internal(error));
    }
    let result = match write_exact_contents(target, &mut original, meta.len()) {
        Err(error) => Err(internal(error)),
        Ok(()) => match write(target) {
            Ok(()) => Ok(()),
            Err(error) => {
                if original
                    .rewind()
                    .and_then(|_| write_exact_contents(&mut original, target, meta.len()))
                    .is_err()
                {
                    // Drop only removes the staged payload and an empty directory.
                    return Err(backup_remaining(backup_path));
                }
                if let Ok(time) = meta.modified() {
                    let _ = target.set_modified(time);
                }
                Err(internal(error))
            }
        },
    };
    drop(original);
    #[cfg(windows)]
    let removal = std::fs::remove_file(backup_path);
    #[cfg(unix)]
    let removal = owner.stage.remove_backup();
    removal.map_err(|_| backup_remaining(backup_path))?;
    result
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

#[derive(Debug)]
pub enum StagingError {
    NotPrivate,
    BackupRemaining(String),
}

impl std::fmt::Display for StagingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPrivate => {
                f.write_str("Cannot create an owner-only staging folder at the destination")
            }
            Self::BackupRemaining(path) => write!(
                f,
                "Check destination and recovery file in its folder: {path}"
            ),
        }
    }
}
impl std::error::Error for StagingError {}

fn backup_remaining(path: &Path) -> BackendError {
    let relative = path
        .ancestors()
        .nth(2)
        .and_then(|base| path.strip_prefix(base).ok())
        .unwrap_or(path);
    BackendError::Internal(Box::new(StagingError::BackupRemaining(
        relative.display().to_string(),
    )))
}

#[test]
fn failed_commit_restores_the_original_after_partial_progress() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live");
    let stage = WriteDestination::new_staged(&path).unwrap();
    let backup = stage.path().with_file_name("original");
    std::fs::write(&path, b"old").unwrap();
    let mut file = File::options().read(true).write(true).open(&path).unwrap();
    let result = replace_contents(&mut file, &stage, |file| {
        file.rewind()?;
        file.write_all(b"longer but incomplete")?;
        Err(io::ErrorKind::StorageFull.into())
    });
    assert!(matches!(result, Err(BackendError::StorageFull)));
    assert_eq!(std::fs::read(path).unwrap(), b"old");
    assert!(!backup.exists());
}

#[cfg(all(test, unix))]
#[test]
fn displaced_stage_cannot_supply_or_lose_files() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let dst = root.path().join("destination");
    let mode = ConflictResolution::Overwrite;
    std::fs::write(&dst, b"old").unwrap();
    let target = WriteDestination::new(&dst, &mode).unwrap();
    let data = target.path().to_owned();
    let dir = data.parent().unwrap();
    let moved = root.path().join("moved");
    std::fs::rename(dir, &moved).unwrap();
    std::fs::create_dir(dir).unwrap();
    std::fs::write(&data, b"other").unwrap();
    target.writer().unwrap().write_all(b"ours").unwrap();
    assert!(target.install(&dst, &mode).is_err());
    assert_eq!(std::fs::read(dst).unwrap(), b"old");
    assert_eq!(std::fs::read(data).unwrap(), b"other");
    assert!(!moved.join("data").exists());
}

#[cfg(all(test, unix))]
#[test]
fn readable_staging_allows_new_files_but_not_overwrite_recovery() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dst = root.path().join("photo");
    let reserve = |mode| {
        let dir = root.path().join("stage");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        WriteDestination {
            path: dir.join("data"),
            stage: unix::Stage::open(&dir).unwrap(),
            overwrite_identity: None,
        }
    };
    let mut fresh = reserve(0o755);
    fresh.stage.initialize(None, false).unwrap();
    fresh.writer().unwrap().write_all(b"photo").unwrap();
    fresh.install(&dst, &ConflictResolution::Overwrite).unwrap();
    let mut raced = reserve(0o755);
    raced.stage.initialize(None, false).unwrap();
    assert!(raced.install(&dst, &ConflictResolution::Overwrite).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), b"photo");
    assert!(reserve(0o777).stage.initialize(None, false).is_err());
}
