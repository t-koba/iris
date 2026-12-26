//! Modification times of files and directories that a copy had to create.
//!
//! Copies never touch metadata that the operation leaves alone (renames, clones that keep the
//! source's metadata). Creating a file or directory, however, always stamps the current time, so
//! that one value is set back to the source's, and only when it actually differs.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// Gives `path` the modification time `mtime` unless it already has it.
///
/// Checks the final component, not ancestors or identity with an earlier install.
/// Returns whether the time had to be changed.
pub fn preserve_modified_time(path: &Path, mtime: SystemTime) -> io::Result<bool> {
    // A trailing slash would make Unix resolve a directory link before O_NOFOLLOW.
    #[cfg(unix)]
    let (path, directory_required) = {
        let entry = path.components().as_path();
        (entry, entry.as_os_str() != path.as_os_str())
    };
    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    if directory_required && !metadata.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    validate_destination(&metadata)?;
    if metadata.modified().ok() == Some(mtime) {
        return Ok(false);
    }
    preserve_modified_time_of(&open_for_times(path)?, mtime)
}

fn validate_destination(metadata: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination is a reparse point",
            ));
        }
    }
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file or directory",
        ));
    }
    Ok(())
}

/// Gives the open file `file` the modification time `mtime` unless it already has it.
///
/// Used by writers right before they close the file, so no separate open is needed.
pub fn preserve_modified_time_of(file: &File, mtime: SystemTime) -> io::Result<bool> {
    let metadata = file.metadata()?;
    validate_destination(&metadata)?;
    if metadata.modified().ok() == Some(mtime) {
        return Ok(false);
    }
    file.set_modified(mtime)?;
    Ok(true)
}

/// Open without following the final link for use with `preserve_modified_time_of`.
/// `futimens` only needs ownership, not write access, so a read-only descriptor works for files
/// (including read-only ones) and directories alike.
#[cfg(unix)]
pub fn open_for_times(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};

    // A FIFO could replace the checked entry before open.
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    Ok(open(path, flags, Mode::empty())?.into())
}

#[cfg(windows)]
pub fn open_for_times(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_WRITE_ATTRIBUTES,
    };

    File::options()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(not(any(unix, windows)))]
pub fn open_for_times(_: &Path) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn mtime(path: &Path) -> SystemTime {
        std::fs::metadata(path)
            .expect("metadata")
            .modified()
            .expect("mtime")
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn refuses_directory_links() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let before = mtime(&target);
        let link = temp.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .current_dir(temp.path())
            .args(["/d", "/c", "mklink", "/J", "link", "target"])
            .status()
            .unwrap()
            .success());

        let wanted = SystemTime::UNIX_EPOCH;
        assert!(preserve_modified_time(&link, wanted).is_err());
        #[cfg(unix)]
        assert!(preserve_modified_time(&link.join(""), wanted).is_err());

        // Simulate a link substituted after the initial metadata check.
        #[cfg(unix)]
        assert!(open_for_times(&link).is_err());
        #[cfg(windows)]
        {
            if let Ok(file) = open_for_times(&link) {
                assert!(preserve_modified_time_of(&file, wanted).is_err());
            }
            std::fs::remove_dir(&link).unwrap();
        }
        assert_eq!(mtime(&target), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_fifo_before_and_after_open() {
        use rustix::fs::{mkfifoat, Mode, CWD};
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        mkfifoat(CWD, &fifo, Mode::RWXU).unwrap();
        let before = mtime(&fifo);
        assert!(preserve_modified_time(&fifo, SystemTime::UNIX_EPOCH).is_err());
        let file = open_for_times(&fifo).unwrap();
        assert!(preserve_modified_time_of(&file, SystemTime::UNIX_EPOCH).is_err());
        assert_eq!(mtime(&fifo), before);
    }

    #[test]
    fn preserve_sets_file_time_only_when_it_differs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file.bin");
        std::fs::write(&path, b"data").expect("write");
        let wanted = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);

        assert!(preserve_modified_time(&path, wanted).expect("first preserve"));
        assert_eq!(mtime(&path), wanted);
        assert!(!preserve_modified_time(&path, wanted).expect("second preserve"));
    }

    #[test]
    fn preserve_sets_directory_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("dir");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(dir.join("child"), b"x").expect("write child");
        let wanted = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);

        assert!(preserve_modified_time(&dir, wanted).expect("preserve dir"));
        assert_eq!(mtime(&dir), wanted);
    }

    #[cfg(unix)]
    #[test]
    fn preserve_works_on_read_only_files() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("read-only.bin");
        std::fs::write(&path, b"data").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("chmod");
        let wanted = SystemTime::UNIX_EPOCH + Duration::from_secs(1_400_000_000);

        preserve_modified_time(&path, wanted).expect("preserve read-only");
        assert_eq!(mtime(&path), wanted);
    }

    #[test]
    fn preserve_open_file_skips_matching_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("open.bin");
        let file = File::create(&path).expect("create");
        let wanted = SystemTime::UNIX_EPOCH + Duration::from_secs(1_300_000_000);

        assert!(preserve_modified_time_of(&file, wanted).expect("first"));
        assert!(!preserve_modified_time_of(&file, wanted).expect("second"));
        drop(file);
        assert_eq!(mtime(&path), wanted);
    }
}
