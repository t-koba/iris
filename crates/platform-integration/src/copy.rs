use crate::file_times::preserve_modified_time_of;
use std::{io, path::Path};

/// Coalesce progressive stage writeback hints over this many contiguous bytes.
pub const WRITEBACK_HINT_INTERVAL_BYTES: u64 = 8 * 1024 * 1024;

/// Start local-stage writeback before the final sync tail builds up.
#[cfg(target_os = "linux")]
const STREAM_WRITEBACK_HINT_BYTES: u64 = 1024 * 1024;

/// Result of attempting a best-effort stage writeback hint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritebackHint {
    Ranged,
    FullSync,
    Unavailable,
}

/// Batch file writes even when the network reader repeatedly goes pending.
/// Unlike a duplex stream, a stage need not flush to unblock its reader.
/// Request Linux writeback only for whole local Moves starting at offset zero;
/// the caller still verifies and syncs the file before publication. For a
/// fresh private stage, `preserve_sparse` leaves all-zero buffers unwritten.
pub async fn stream_to_stage(
    mut input: impl tokio::io::AsyncRead + Unpin,
    output: &mut tokio::fs::File,
    capacity: usize,
    local_move: bool,
    preserve_sparse: bool,
    mut observe: impl FnMut(&[u8]),
) -> io::Result<u64> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
    #[cfg(target_os = "linux")]
    let mut pending: Option<tokio::task::JoinHandle<io::Result<()>>> = None;
    #[cfg(target_os = "linux")]
    let mut scheduled = 0_u64;
    #[cfg(not(target_os = "linux"))]
    let _ = local_move;
    let mut buffer = Vec::with_capacity(capacity.max(1));
    let mut copied = 0_u64;
    let mut write_cursor = 0_u64;
    #[cfg(target_os = "linux")]
    let mut written_end = 0_u64;
    let mut eof = false;
    loop {
        buffer.clear();
        while !eof && buffer.len() < buffer.capacity() {
            if input.read_buf(&mut buffer).await? == 0 {
                eof = true;
            }
        }
        #[cfg(target_os = "linux")]
        // Tokio can write the previous buffer while we fill this one. Coalesce
        // hints until an interval is complete, and issue any short tail at EOF.
        // Keep one outstanding hint so a slow filesystem does not stall the
        // network reader at every buffer boundary.
        if local_move
            && written_end > scheduled
            && (buffer.is_empty()
                || written_end.saturating_sub(scheduled) >= STREAM_WRITEBACK_HINT_BYTES)
            && (buffer.is_empty() || pending.as_ref().is_none_or(|task| task.is_finished()))
        {
            use std::os::fd::AsFd;
            output.flush().await?;
            if let Some(task) = pending.take() {
                task.await??;
            }
            let fd = output.as_fd().try_clone_to_owned()?;
            let start = std::mem::replace(&mut scheduled, written_end);
            pending = Some(tokio::task::spawn_blocking(move || {
                start_writeback(fd, start, written_end)
            }));
        }
        if buffer.is_empty() {
            break;
        }
        observe(&buffer);
        let count = buffer.len() as u64;
        if preserve_sparse && buffer.iter().all(|byte| *byte == 0) {
            copied += count;
            continue;
        }
        if preserve_sparse && write_cursor != copied {
            output.seek(io::SeekFrom::Start(copied)).await?;
        }
        output.write_all(&buffer).await?;
        copied += count;
        write_cursor = copied;
        #[cfg(target_os = "linux")]
        {
            written_end = copied;
        }
    }
    output.flush().await?;
    #[cfg(target_os = "linux")]
    if let Some(task) = pending {
        task.await??;
    }
    if preserve_sparse && write_cursor < copied {
        // The caller supplies a fresh private stage. Extending it creates zero
        // bytes for skipped tail blocks, just like an ordinary file write.
        output.set_len(copied).await?;
    }
    Ok(copied)
}

#[cfg(target_os = "linux")]
fn sync_file_range_write(fd: std::os::fd::RawFd, start: u64, end: u64) -> io::Result<()> {
    // SAFETY: the caller owns the descriptor, and both offsets are bounded
    // by bytes already placed in the regular file. No cursor movement.
    if unsafe {
        libc::sync_file_range(
            fd,
            start as _,
            (end - start) as _,
            libc::SYNC_FILE_RANGE_WRITE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn start_writeback(file: std::os::fd::OwnedFd, start: u64, end: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    match sync_file_range_write(file.as_raw_fd(), start, end) {
        Ok(()) => Ok(()),
        Err(error) => match error.raw_os_error() {
            // Unavailable on some filesystems and in restricted sandboxes.
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL | libc::EPERM) => Ok(()),
            _ => Err(error),
        },
    }
}

/// Best-effort writeback for a range another writer has already placed in the
/// held file. Linux initiates range writeback without waiting for completion
/// (falling back to a data sync where range hints are unsupported); other
/// platforms sync file data. The result lets callers coalesce only full-sync
/// attempts; callers still verify and sync before publishing.
pub async fn hint_writeback(file: &tokio::fs::File, start: u64, end: u64) -> WritebackHint {
    if start >= end {
        return WritebackHint::Unavailable;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let Ok(fd) = file.as_fd().try_clone_to_owned() else {
            return WritebackHint::Unavailable;
        };
        let std_file = std::fs::File::from(fd);
        tokio::task::spawn_blocking(move || {
            use std::os::fd::AsRawFd;
            match sync_file_range_write(std_file.as_raw_fd(), start, end) {
                Ok(()) => WritebackHint::Ranged,
                Err(error) => match error.raw_os_error() {
                    Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL | libc::EPERM) => {
                        let _ = std_file.sync_data();
                        WritebackHint::FullSync
                    }
                    _ => WritebackHint::Unavailable,
                },
            }
        })
        .await
        .unwrap_or(WritebackHint::Unavailable)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (start, end);
        let _ = file.sync_data().await;
        WritebackHint::FullSync
    }
}

/// Route large macOS and Windows copies through the existing streaming fallback.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const PLATFORM_COPY_SIZE_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PlatformCopyError {
    #[error("platform copy intentionally skipped: {0}")]
    Unsupported(&'static str),

    #[error("platform copy I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl PlatformCopyError {
    pub fn should_fallback_to_streaming(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

fn same_file_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "source and destination refer to the same file",
    )
}

/// Reject copies whose existing destination resolves to the source file, including
/// hard links and symlinks. Identity lookup errors other than a missing destination
/// fail closed; return whether a distinct destination existed. Copy paths also compare
/// the actual opened handles before truncation.
pub fn ensure_distinct_files(src: &Path, dst: &Path) -> io::Result<bool> {
    let destination = match file_identity(dst) {
        Ok(identity) => identity,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if file_identity(src)? == destination {
        return Err(same_file_error());
    }
    Ok(true)
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn windows_file_identity(file: std::fs::File) -> io::Result<(u64, u64)> {
    let handle = winapi_util::Handle::from_file(file);
    let information = winapi_util::file::information(&handle)?;
    Ok((information.volume_serial_number(), information.file_index()))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    // Query identity without requiring read access to the destination's contents.
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    windows_file_identity(file)
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_path: &Path) -> io::Result<(u64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "filesystem identity is unavailable on this platform",
    ))
}

#[cfg(unix)]
pub(crate) fn handle_identity(file: &std::fs::File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
pub(crate) fn handle_identity(file: &std::fs::File) -> io::Result<(u64, u64)> {
    windows_file_identity(file.try_clone()?)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn handle_identity(_file: &std::fs::File) -> io::Result<(u64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "filesystem identity is unavailable on this platform",
    ))
}

/// Copy a file using handle-checked `std::io::copy` on a blocking worker.
///
/// The opened destination is compared with the opened source before truncation;
/// this also applies to mounted SMB/NFS paths. On Unix, new destinations are
/// created with at most mode 0600; source permissions are applied
/// after copying succeeds.
pub async fn platform_copy(
    src: impl AsRef<Path>,
    dst: impl AsRef<Path>,
) -> Result<u64, PlatformCopyError> {
    let src = src.as_ref().to_path_buf();
    let dst = dst.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || platform_copy_blocking(&src, &dst))
        .await
        .map_err(|error| std::io::Error::other(format!("platform copy task failed: {error}")))?
}

/// Copy a regular file through `std::io::copy(File, File)` on the blocking pool.
///
/// This fallback preserves permissions of existing destinations. On Unix, new
/// destinations are created with at most mode 0600 and receive
/// their default creation permissions (filtered by umask) after a successful copy.
pub async fn stream_file_copy(
    src: impl AsRef<Path>,
    dst: impl AsRef<Path>,
) -> Result<u64, PlatformCopyError> {
    let src = src.as_ref().to_path_buf();
    let dst = dst.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || stream_file_copy_blocking(&src, &dst))
        .await
        .map_err(|error| std::io::Error::other(format!("stream copy task failed: {error}")))?
}

fn copy_open_handles(
    src: &Path,
    dst: &Path,
    copy_permissions: bool,
) -> Result<u64, PlatformCopyError> {
    let metadata = std::fs::metadata(src)?;
    if !metadata.is_file() {
        return Err(PlatformCopyError::Unsupported(
            "source is not a regular file",
        ));
    }
    ensure_distinct_files(src, dst)?;
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }

    copy_open_handles_after_preflight(src, dst, copy_permissions, std::io::copy)
}

/// Copy using handles after the path preflight and parent creation have succeeded.
fn copy_open_handles_after_preflight(
    src: &Path,
    dst: &Path,
    copy_permissions: bool,
    copy: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> io::Result<u64>,
) -> Result<u64, PlatformCopyError> {
    let mut src_file = std::fs::File::open(src)?;
    let src_metadata = src_file.metadata()?;
    if !src_metadata.is_file() {
        return Err(PlatformCopyError::Unsupported(
            "source is not a regular file",
        ));
    }
    let (mut dst_file, creation_permissions) = open_destination(dst, !copy_permissions)?;

    // The handles, not the earlier paths, are authoritative. Truncation and
    // copying use this exact destination handle, so later path replacement
    // cannot redirect writes into the source.
    if handle_identity(&src_file)? == handle_identity(&dst_file)? {
        return Err(PlatformCopyError::Io(same_file_error()));
    }
    dst_file.set_len(0)?;
    let copied = copy(&mut src_file, &mut dst_file)?;
    if let Ok(mtime) = src_metadata.modified() {
        preserve_modified_time_of(&dst_file, mtime)?;
    }
    // Publish permissions last: any earlier failure leaves new destinations private.
    if copy_permissions {
        dst_file.set_permissions(src_metadata.permissions())?;
    } else if let Some(permissions) = creation_permissions {
        dst_file.set_permissions(permissions)?;
    }
    Ok(copied)
}

/// Open an existing file for same-handle backup and replacement.
pub fn open_for_replacement(dst: &Path) -> io::Result<std::fs::File> {
    open_regular(dst, std::fs::OpenOptions::new().read(true).write(true))
}

fn open_regular(dst: &Path, options: &mut std::fs::OpenOptions) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    if !cfg!(any(unix, windows)) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let file = options.open(dst)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn open_destination(
    dst: &Path,
    preserve_creation_permissions: bool,
) -> io::Result<(std::fs::File, Option<std::fs::Permissions>)> {
    open_destination_using(
        dst,
        preserve_creation_permissions,
        &mut default_creation_permissions,
    )
}

fn open_destination_using(
    dst: &Path,
    preserve_creation_permissions: bool,
    sample_default_permissions: &mut impl FnMut(&Path) -> io::Result<std::fs::Permissions>,
) -> io::Result<(std::fs::File, Option<std::fs::Permissions>)> {
    #[cfg(not(unix))]
    let _ = sample_default_permissions;

    let open_existing = || open_regular(dst, std::fs::OpenOptions::new().write(true));
    match open_existing() {
        Ok(file) => return Ok((file, None)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Sample and remove the disposable probe before creating the destination.
    // A copy then needs at most one inode at a time, and probe failures cannot
    // leave an empty destination behind.
    #[cfg(unix)]
    let creation_permissions = if preserve_creation_permissions {
        Some(sample_default_permissions(dst)?)
    } else {
        None
    };
    #[cfg(not(unix))]
    let creation_permissions = None;

    match options.open(dst) {
        Ok(file) => Ok((file, creation_permissions)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            open_existing().map(|file| (file, None))
        }
        Err(error) => Err(error),
    }
}

/// Measure the kernel's default file mode without changing the process umask.
/// The disposable probe never holds source data and is never used as a destination.
#[cfg(unix)]
fn default_creation_permissions(dst: &Path) -> io::Result<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;

    let parent = dst.parent().filter(|path| !path.as_os_str().is_empty());
    let probe = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(parent.unwrap_or_else(|| Path::new(".")))?;
    let permissions = probe.as_file().metadata()?.permissions();
    probe.close()?;
    Ok(permissions)
}

#[cfg(not(unix))]
fn default_creation_permissions(_dst: &Path) -> io::Result<std::fs::Permissions> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "default creation permissions are unavailable on this platform",
    ))
}

/// Blocking form of [`platform_copy`]; callers must use a blocking worker.
pub fn platform_copy_blocking(src: &Path, dst: &Path) -> Result<u64, PlatformCopyError> {
    let metadata = std::fs::metadata(src)?;
    if !metadata.is_file() {
        return Err(PlatformCopyError::Unsupported(
            "source is not a regular file",
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if metadata.len() > PLATFORM_COPY_SIZE_LIMIT {
        return Err(PlatformCopyError::Unsupported(
            "large copy uses the streaming fallback",
        ));
    }

    copy_open_handles(src, dst, true)
}

/// Blocking form of [`stream_file_copy`]; callers must use a blocking worker.
pub fn stream_file_copy_blocking(src: &Path, dst: &Path) -> Result<u64, PlatformCopyError> {
    copy_open_handles(src, dst, false)
}

#[cfg(test)]
mod tests;
