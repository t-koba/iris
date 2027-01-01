use iris_core_domain::types::error::BackendError;
use std::fs::OpenOptions;
use std::path::Path;
use std::pin::Pin;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};

pub(crate) fn rfc2822_time(value: &str) -> Option<std::time::SystemTime> {
    system_time(chrono::DateTime::parse_from_rfc2822(value).ok()?)
}

pub(crate) fn rfc3339_time(value: &str) -> Option<std::time::SystemTime> {
    system_time(chrono::DateTime::parse_from_rfc3339(value).ok()?)
}

fn system_time(date: chrono::DateTime<chrono::FixedOffset>) -> Option<std::time::SystemTime> {
    use std::time::{Duration, UNIX_EPOCH};
    let seconds = date.timestamp();
    let delta = Duration::from_secs(seconds.unsigned_abs());
    let whole = if seconds < 0 {
        UNIX_EPOCH.checked_sub(delta)
    } else {
        UNIX_EPOCH.checked_add(delta)
    }?;
    whole.checked_add(Duration::from_nanos(date.timestamp_subsec_nanos().into()))
}

pub fn open_file_for_read(path: &Path, sequential: bool) -> std::io::Result<fs::File> {
    let std_file = open_std_file_for_read(path, sequential)?;
    apply_platform_read_hints(&std_file, sequential);
    Ok(fs::File::from_std(std_file))
}

/// The session sizes the stage once. Never repair a truncated stage with zeroes.
pub(crate) fn checked_range_len(
    range: &iris_core_domain::types::progress::ByteRange,
    final_size: u64,
) -> std::io::Result<u64> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "range exceeds staged file",
        )
    };
    let remaining = final_size.checked_sub(range.offset).ok_or_else(invalid)?;
    let length = range.length.unwrap_or(remaining);
    if length > remaining {
        return Err(invalid());
    }
    Ok(length)
}

pub(crate) async fn write_range_to_file(
    std_file: std::fs::File,
    reader: Pin<Box<dyn AsyncRead + Send>>,
    range: iris_core_domain::types::progress::ByteRange,
    final_size: u64,
) -> Result<(), BackendError> {
    let internal = |e| BackendError::Internal(Box::new(e));
    let expected_len = checked_range_len(&range, final_size).map_err(internal)?;
    let mut file = fs::File::from_std(std_file);
    if file.metadata().await.map_err(internal)?.len() != final_size {
        return Err(internal(std::io::Error::other(
            "range stage length changed",
        )));
    }
    file.seek(std::io::SeekFrom::Start(range.offset))
        .await
        .map_err(internal)?;

    copy_to_stage(file, reader.take(expected_len), Some(expected_len), false).await
}

/// Whole streams must reach EOF at the declared size. Probe one byte past
/// it rather than draining a growing source into the private stage.
pub(crate) async fn write_stream_to_open_file(
    file: std::fs::File,
    reader: Pin<Box<dyn AsyncRead + Send>>,
    length: Option<u64>,
    local_move: bool,
) -> Result<(), BackendError> {
    let limit = length.unwrap_or(u64::MAX).saturating_add(1);
    copy_to_stage(
        fs::File::from_std(file),
        reader.take(limit),
        length,
        local_move,
    )
    .await
}

async fn copy_to_stage(
    mut file: fs::File,
    reader: impl AsyncRead + Unpin,
    length: Option<u64>,
    local_move: bool,
) -> Result<(), BackendError> {
    let capacity = iris_core_domain::types::read_handle::file_buffer_capacity(length);
    let copied = iris_platform_integration::copy::stream_to_stage(
        reader,
        &mut file,
        capacity,
        local_move && length.is_some_and(|len| len > capacity as u64),
        local_move,
        |_| {},
    )
    .await
    .map_err(|e| BackendError::Internal(Box::new(e)))?;
    if let Some(expected) = length {
        if copied != expected {
            let kind = if copied < expected {
                std::io::ErrorKind::UnexpectedEof
            } else {
                std::io::ErrorKind::InvalidData
            };
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                kind,
                format!("stream write copied {copied} bytes for expected {expected}"),
            ))));
        }
    }
    Ok(())
}

fn open_std_file_for_read(path: &Path, sequential: bool) -> Result<std::fs::File, std::io::Error> {
    let mut options = OpenOptions::new();
    options.read(true);

    #[cfg(not(windows))]
    let _ = sequential;

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        if sequential {
            options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
        }
    }

    options.open(path)
}

/// Rename without replacing any destination entry, including dangling symlinks.
///
/// Maps to the operating system no-replace primitive where available (Linux
/// renameat2 with NOREPLACE, macOS renamex with EXCL, Windows MoveFileEx
/// without REPLACE). The final install is the authority: callers must never
/// check existence and then rename.
///
/// All occupied destinations (regular files, directories and dangling links)
/// fail with [`std::io::ErrorKind::AlreadyExists`]. Unsupported filesystems
/// or platforms fail closed with an error instead of replacing. Mounted
/// filesystems must implement the primitive correctly; this is not a
/// guarantee of atomicity or crash recovery on arbitrary NFS servers.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    match rustix::fs::renameat_with(
        rustix::fs::CWD,
        src,
        rustix::fs::CWD,
        dst,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(err) => Err(occupied_error(dst, std::io::Error::from(err))),
    }
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::rename_no_replace;
#[cfg(windows)]
pub(crate) use windows::windows_path_to_wide;
#[cfg(all(windows, test))]
pub(crate) use windows::windows_staging_audit;
#[cfg(windows)]
pub(crate) use windows::{
    create_private_staging_dir, create_recovery_directory, finalize_staged_absent,
    windows_security_operation, WindowsRenameTarget, WindowsSecurityOperation,
};

pub(crate) fn is_nt_component(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    !matches!(bytes, b"" | b"." | b"..")
        && !bytes
            .iter()
            .any(|byte| matches!(byte, 0 | b'/' | b':' | b'\\'))
}

/// One literal leaf fitting the UNICODE_STRING byte count. No traversal or streams.
#[cfg(any(windows, test))]
fn nt_relative_name(name: &str) -> std::io::Result<Vec<u16>> {
    const MAX_UNITS: usize = u16::MAX as usize / 2;
    let wide: Vec<_> = name.encode_utf16().take(MAX_UNITS + 1).collect();
    if wide.len() > MAX_UNITS || !is_nt_component(name.as_ref()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid relative name",
        ));
    }
    Ok(wide)
}

/// Rename without replacing any destination entry, including dangling symlinks.
///
/// Maps to the operating system no-replace primitive where available (Linux
/// renameat2 with NOREPLACE, macOS renamex with EXCL, Windows MoveFileEx
/// without REPLACE). The final install is the authority: callers must never
/// check existence and then rename.
///
/// All occupied destinations (regular files, directories and dangling links)
/// fail with [`std::io::ErrorKind::AlreadyExists`]. Unsupported filesystems
/// or platforms fail closed with an error instead of replacing. Mounted
/// filesystems must implement the primitive correctly; this is not a
/// guarantee of atomicity or crash recovery on arbitrary NFS servers.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn rename_no_replace(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no-replace rename is not supported on this platform",
    ))
}

fn occupied_error(dst: &Path, err: std::io::Error) -> std::io::Error {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        return err;
    }
    if std::fs::symlink_metadata(dst).is_ok() {
        return std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("destination exists: {}", dst.display()),
        );
    }
    err
}

fn apply_platform_read_hints(_file: &std::fs::File, sequential: bool) {
    if !sequential {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        const F_RDAHEAD: i32 = 45;
        const F_NOCACHE: i32 = 48;

        let _ = apply_macos_fcntl_hint(_file, F_RDAHEAD, 1);
        let _ = apply_macos_fcntl_hint(_file, F_NOCACHE, 1);
    }

    #[cfg(target_os = "linux")]
    {
        let _ = apply_linux_fadvise(_file, rustix::fs::Advice::Sequential);
        let _ = apply_linux_fadvise(_file, rustix::fs::Advice::WillNeed);
    }
}

pub(crate) fn apply_platform_write_hints(_file: &std::fs::File) {
    #[cfg(target_os = "macos")]
    {
        const F_NOCACHE: i32 = 48;
        let _ = apply_macos_fcntl_hint(_file, F_NOCACHE, 1);
    }

    #[cfg(target_os = "linux")]
    {
        let _ = apply_linux_fadvise(_file, rustix::fs::Advice::Sequential);
    }
}

#[cfg(target_os = "macos")]
fn apply_macos_fcntl_hint(
    file: &std::fs::File,
    cmd: i32,
    value: i32,
) -> Result<(), std::io::Error> {
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn fcntl(fd: std::os::raw::c_int, cmd: std::os::raw::c_int, ...) -> std::os::raw::c_int;
    }

    let result = unsafe { fcntl(file.as_raw_fd(), cmd, value) };
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn apply_linux_fadvise(
    file: &std::fs::File,
    advice: rustix::fs::Advice,
) -> Result<(), std::io::Error> {
    rustix::fs::fadvise(file, 0, None, advice).map_err(std::io::Error::from)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::windows::windows_path_to_wide;
    use super::*;
    use tokio::io::AsyncRead;

    #[tokio::test]
    async fn write_range_to_file_writes_at_offset_and_preserves_final_size() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst.bin");
        let reader: Pin<Box<dyn AsyncRead + Send>> =
            Box::pin(std::io::Cursor::new(b"range".to_vec()));

        let stage = std::fs::File::create(&dst).unwrap();
        stage.set_len(12).unwrap();
        write_range_to_file(
            stage,
            reader,
            iris_core_domain::types::progress::ByteRange {
                offset: 4,
                length: Some(5),
            },
            12,
        )
        .await
        .expect("range write should succeed");

        let readback = std::fs::read(&dst).expect("read dst");
        assert_eq!(readback.len(), 12);
        assert_eq!(&readback[..4], &[0, 0, 0, 0]);
        assert_eq!(&readback[4..9], b"range");
        assert_eq!(&readback[9..], &[0, 0, 0]);
    }

    #[tokio::test]
    async fn write_range_to_file_rejects_range_beyond_final_size() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst.bin");
        let reader: Pin<Box<dyn AsyncRead + Send>> =
            Box::pin(std::io::Cursor::new(b"overflow".to_vec()));

        let stage = std::fs::File::create(&dst).unwrap();
        stage.set_len(12).unwrap();
        let result = write_range_to_file(
            stage,
            reader,
            iris_core_domain::types::progress::ByteRange {
                offset: 8,
                length: Some(8),
            },
            12,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), [0; 12]);
    }

    #[test]
    fn no_replace_preserves_occupied_entries_and_moves_to_absent_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::write(&src, b"source").expect("source");
        std::fs::write(&dst, b"destination").expect("destination");
        assert_eq!(
            rename_no_replace(&src, &dst).expect_err("occupied").kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&dst).expect("destination"), b"destination");
        std::fs::remove_file(&dst).expect("remove destination");
        std::fs::create_dir(&dst).expect("directory");
        assert_eq!(
            rename_no_replace(&src, &dst)
                .expect_err("directory occupied")
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(dst.is_dir());
        std::fs::remove_dir(&dst).expect("remove directory");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", &dst).expect("dangling");
            assert_eq!(
                rename_no_replace(&src, &dst)
                    .expect_err("dangling occupied")
                    .kind(),
                std::io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                std::fs::read_link(&dst).expect("link"),
                Path::new("missing")
            );
            std::fs::remove_file(&dst).expect("remove link");

            // A live symlink destination is also an occupied name. The primitive must
            // refuse it without touching either the link or its existing target.
            let live_target = temp.path().join("live-target");
            std::fs::write(&live_target, b"target").expect("live target");
            std::os::unix::fs::symlink(&live_target, &dst).expect("live symlink");
            assert_eq!(
                rename_no_replace(&src, &dst)
                    .expect_err("live symlink occupied")
                    .kind(),
                std::io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                std::fs::read_link(&dst).expect("live link intact"),
                live_target
            );
            assert_eq!(
                std::fs::read(&live_target).expect("live target intact"),
                b"target"
            );
            assert_eq!(std::fs::read(&src).expect("source intact"), b"source");
            std::fs::remove_file(&dst).expect("remove live link");
            std::fs::remove_file(&live_target).expect("remove live target");
        }
        rename_no_replace(&src, &dst).expect("absent destination");
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).expect("installed"), b"source");
    }

    #[cfg(windows)]
    #[test]
    fn no_replace_rejects_embedded_nul_before_mutating_a_truncated_path() {
        use std::os::windows::ffi::OsStringExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("source");
        let truncated_dst = temp.path().join("dst");
        std::fs::write(&src, b"source").expect("source");
        let mut invalid_name: Vec<u16> = "dst".encode_utf16().collect();
        invalid_name.push(0);
        invalid_name.extend("suffix".encode_utf16());
        let invalid_dst = temp
            .path()
            .join(std::ffi::OsString::from_wide(&invalid_name));

        let error = rename_no_replace(&src, &invalid_dst).expect_err("NUL path must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(src.exists());
        assert!(!truncated_dst.exists());
    }

    #[cfg(windows)]
    #[test]
    fn long_absolute_disk_and_unc_paths_get_verbatim_prefixes() {
        let long_disk = std::path::PathBuf::from("C:/")
            .join("a".repeat(180))
            .join("b".repeat(100));
        let disk = windows_path_to_wide(&long_disk).expect("long disk path");
        let disk_path = String::from_utf16(&disk[..disk.len() - 1]).expect("disk UTF-16");
        assert!(disk_path.starts_with(r"\\?\C:\"));
        assert!(!disk_path.contains('/'));
        assert_eq!(disk.last(), Some(&0));

        let long_unc = std::path::PathBuf::from("//server/share")
            .join("a".repeat(180))
            .join("b".repeat(100));
        let unc = windows_path_to_wide(&long_unc).expect("long UNC path");
        let unc_path = String::from_utf16(&unc[..unc.len() - 1]).expect("UNC UTF-16");
        assert!(unc_path.starts_with(r"\\?\UNC\server\share\"));
        assert!(!unc_path.contains('/'));
        assert_eq!(unc.last(), Some(&0));

        let long_dot_segment =
            std::path::PathBuf::from(format!("C:/{}/../{}", "a".repeat(180), "b".repeat(100)));
        assert_eq!(
            windows_path_to_wide(&long_dot_segment)
                .expect_err("long dot segments must fail closed")
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn relative_creation_requires_one_counted_leaf() {
        for name in [
            ".iris-sentinel-1-18446744073709551615",
            "保存",
            &"a".repeat(32767),
        ] {
            assert!(nt_relative_name(name).is_ok());
        }
        for name in [
            "",
            ".",
            "..",
            "a\0b",
            "a/b",
            r"a\b",
            "a:b",
            &"a".repeat(32768),
        ] {
            assert!(nt_relative_name(name).is_err());
        }
    }
}
