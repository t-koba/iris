use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::StableId;
use std::fs::Metadata;
use std::path::Path;

/// Unix: inode + device id. Windows: volume serial number + file index.
#[cfg(unix)]
pub fn get_stable_id(path: &Path) -> Result<StableId, BackendError> {
    let metadata = std::fs::metadata(path).map_err(|e| BackendError::Internal(Box::new(e)))?;
    get_stable_id_from_metadata(path, &metadata)
}

#[cfg(unix)]
pub fn get_stable_id_from_metadata(
    _path: &Path,
    metadata: &Metadata,
) -> Result<StableId, BackendError> {
    use std::os::unix::fs::MetadataExt;

    let dev = metadata.dev();
    let ino = metadata.ino();
    Ok(StableId(format!("{}:{}", dev, ino)))
}

#[cfg(windows)]
pub fn get_stable_id(path: &Path) -> Result<StableId, BackendError> {
    let metadata = std::fs::metadata(path).map_err(|e| BackendError::Internal(Box::new(e)))?;
    get_stable_id_from_metadata(path, &metadata)
}

#[cfg(windows)]
pub fn get_stable_id_from_metadata(
    path: &Path,
    _metadata: &Metadata,
) -> Result<StableId, BackendError> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|error| BackendError::Internal(Box::new(error)))?;
    get_stable_id_from_handle(file.as_handle())
}

#[cfg(windows)]
pub(super) fn get_stable_id_from_handle_io(
    handle: std::os::windows::io::BorrowedHandle<'_>,
) -> std::io::Result<StableId> {
    use std::os::windows::io::AsRawHandle;
    // The BorrowedHandle keeps the file handle valid throughout the query.
    let handle = unsafe { winapi_util::HandleRef::from_raw_handle(handle.as_raw_handle()) };
    let information = winapi_util::file::information(&handle)?;
    Ok(windows_file_id(
        information.volume_serial_number(),
        information.file_index(),
    ))
}

pub fn windows_file_id(volume: u64, index: u64) -> StableId {
    StableId(format!("{volume}:{index}"))
}

#[cfg(windows)]
pub fn get_stable_id_from_handle(
    handle: std::os::windows::io::BorrowedHandle<'_>,
) -> Result<StableId, BackendError> {
    get_stable_id_from_handle_io(handle).map_err(|error| BackendError::Internal(Box::new(error)))
}

#[cfg(not(any(unix, windows)))]
pub fn get_stable_id(path: &Path) -> Result<StableId, BackendError> {
    let metadata = std::fs::metadata(path).map_err(|e| BackendError::Internal(Box::new(e)))?;
    get_stable_id_from_metadata(path, &metadata)
}

#[cfg(not(any(unix, windows)))]
pub fn get_stable_id_from_metadata(
    path: &Path,
    _metadata: &Metadata,
) -> Result<StableId, BackendError> {
    // Fallback: hash of the path.
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let canonical = path
        .canonicalize()
        .map_err(|e| BackendError::Internal(Box::new(e)))?;

    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    Ok(StableId(format!("path:{}", hasher.finish())))
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::get_stable_id;
    use std::fs;

    #[test]
    fn stable_id_survives_rename_and_distinguishes_files() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let renamed = dir.path().join("renamed");
        let other = dir.path().join("other");
        fs::write(&original, b"same content").unwrap();
        fs::write(&other, b"same content").unwrap();
        let id = get_stable_id(&original).unwrap();
        assert_ne!(id, get_stable_id(&other).unwrap());
        fs::rename(&original, &renamed).unwrap();
        assert_eq!(id, get_stable_id(&renamed).unwrap());
    }
}
