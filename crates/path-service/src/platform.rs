#[cfg(windows)]
use crate::normalize::normalize_local_path;
use std::path::Path;
#[cfg(windows)]
use std::path::{Component, PathBuf};

#[cfg(windows)]
fn drive_root(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };

    let disk = match prefix.kind() {
        std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
            format!("{}:\\", char::from(letter))
        }
        _ => return None,
    };

    Some(PathBuf::from(disk))
}

#[cfg(windows)]
pub fn is_boot_volume_path(path: &Path) -> bool {
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let system_root = if system_drive.ends_with('\\') {
        PathBuf::from(system_drive)
    } else {
        PathBuf::from(format!("{}\\", system_drive))
    };

    match (drive_root(path), drive_root(&system_root)) {
        (Some(path_root), Some(system_root)) => normalize_local_path(&path_root)
            .eq_ignore_ascii_case(&normalize_local_path(&system_root)),
        _ => false,
    }
}

#[cfg(not(windows))]
pub fn is_boot_volume_path(path: &Path) -> bool {
    same_filesystem(path, Path::new("/"))
}

#[cfg(unix)]
pub fn same_filesystem(src: &Path, dst: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(source) = src.metadata() else {
        return false;
    };
    // A new name belongs to its parent. Other errors (including a failed
    // mount lookup) are not evidence that the parent is the destination.
    let target = match dst.metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            dst.parent().and_then(|parent| parent.metadata().ok())
        }
        result => result.ok(),
    };
    target.is_some_and(|meta| meta.dev() == source.dev())
}

#[cfg(all(test, unix))]
#[test]
fn invalid_paths_do_not_inherit_the_parent_device_or_match_each_other() {
    let file = std::env::current_exe().unwrap();
    let invalid = file.join("child");
    assert!(!same_filesystem(&file, &invalid));
    assert!(!same_filesystem(&invalid, &invalid.join("other")));
}

#[cfg(not(unix))]
pub fn same_filesystem(src: &Path, dst: &Path) -> bool {
    src.components().next() == dst.components().next()
}
