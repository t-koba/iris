use super::{read_standard_batch, BulkAttrs, RawEntryType, RawListEntry};
use crate::common::windows_path_to_wide;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    ERROR_NO_MORE_FILES, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    GetDriveTypeW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

pub(super) enum DirectoryReader {
    Standard(std::fs::ReadDir),
    LargeFetch(LargeFetchReader),
}

impl DirectoryReader {
    pub(super) fn read_batch(
        &mut self,
        want: usize,
        raw: &mut Vec<RawListEntry>,
    ) -> Option<io::Error> {
        match self {
            Self::Standard(read_dir) => read_standard_batch(read_dir, want, raw),
            Self::LargeFetch(read_dir) => read_dir.read_batch(want, raw),
        }
    }
}

pub(super) fn open(path: PathBuf) -> io::Result<DirectoryReader> {
    // Keep local and unrecognized roots on the standard reader. Directory
    // reads run on a worker, and larger batches avoid remote round trips.
    if !is_network_path(&path) {
        return std::fs::read_dir(path).map(DirectoryReader::Standard);
    }

    let pattern = path.join("*");
    let Ok(pattern) = windows_path_to_wide(&pattern) else {
        return std::fs::read_dir(path).map(DirectoryReader::Standard);
    };

    match LargeFetchReader::open(path.clone(), &pattern) {
        Ok(read_dir) => Ok(DirectoryReader::LargeFetch(read_dir)),
        Err(error) if should_fall_back(&error) => {
            std::fs::read_dir(path).map(DirectoryReader::Standard)
        }
        Err(error) => Err(error),
    }
}

fn is_network_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
            // SAFETY: `root` is a NUL-terminated UTF-16 drive root.
            unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
        }
        _ => false,
    }
}

fn should_fall_back(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code)
            if code == ERROR_FILE_NOT_FOUND as i32
                || code == ERROR_INVALID_FUNCTION as i32
                || code == ERROR_INVALID_PARAMETER as i32
                || code == ERROR_NOT_SUPPORTED as i32
    )
}

struct FindHandle(HANDLE);

// SAFETY: the handle is exclusively owned, may move to the blocking reader, and is never shared.
unsafe impl Send for FindHandle {}

impl Drop for FindHandle {
    fn drop(&mut self) {
        // SAFETY: this is the unique handle returned by a successful FindFirstFileExW.
        unsafe { FindClose(self.0) };
    }
}

pub(super) struct LargeFetchReader {
    root: PathBuf,
    handle: FindHandle,
    first: Option<WIN32_FIND_DATAW>,
}

impl LargeFetchReader {
    fn open(root: PathBuf, pattern: &[u16]) -> io::Result<Self> {
        // SAFETY: WIN32_FIND_DATAW is a C record whose fields accept any bit pattern.
        let mut first = unsafe { std::mem::zeroed() };
        // SAFETY: `pattern` is NUL-terminated and `first` is writable for the call.
        let handle = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (&mut first as *mut WIN32_FIND_DATAW).cast(),
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            root,
            handle: FindHandle(handle),
            first: Some(first),
        })
    }

    fn next_entry(&mut self) -> io::Result<Option<WIN32_FIND_DATAW>> {
        loop {
            let entry = if let Some(first) = self.first.take() {
                first
            } else {
                // SAFETY: WIN32_FIND_DATAW is a C record whose fields accept any bit pattern.
                let mut entry = unsafe { std::mem::zeroed() };
                // SAFETY: the reader owns the valid search handle and `entry` is writable.
                if unsafe { FindNextFileW(self.handle.0, &mut entry) } == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                        return Ok(None);
                    }
                    return Err(error);
                }
                entry
            };
            let name = file_name(&entry);
            if name != OsStr::new(".") && name != OsStr::new("..") {
                return Ok(Some(entry));
            }
        }
    }

    fn read_batch(&mut self, want: usize, raw: &mut Vec<RawListEntry>) -> Option<io::Error> {
        for _ in 0..want {
            match self.next_entry() {
                Ok(Some(entry)) => raw.push(self.raw_entry(entry)),
                Ok(None) => break,
                Err(error) => return Some(error),
            }
        }
        None
    }

    fn raw_entry(&self, entry: WIN32_FIND_DATAW) -> RawListEntry {
        let file_name = file_name(&entry);
        let attributes = entry.dwFileAttributes;
        let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let is_symlink =
            attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && entry.dwReserved0 & 0x2000_0000 != 0;
        let size = (!is_dir && !is_symlink)
            .then_some(((entry.nFileSizeHigh as u64) << 32) | entry.nFileSizeLow as u64);
        let bulk_attrs = filetime_to_system_time(entry.ftLastWriteTime).map(|mtime| BulkAttrs {
            size,
            mtime,
            ctime: filetime_to_system_time(entry.ftCreationTime),
        });
        RawListEntry {
            path: self.root.join(&file_name),
            name: file_name.to_string_lossy().into_owned(),
            entry_type: RawEntryType::Known { is_dir, is_symlink },
            bulk_attrs,
        }
    }
}

fn file_name(entry: &WIN32_FIND_DATAW) -> OsString {
    let end = entry
        .cFileName
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(entry.cFileName.len());
    OsString::from_wide(&entry.cFileName[..end])
}

fn filetime_to_system_time(filetime: FILETIME) -> Option<SystemTime> {
    const TICKS_PER_SECOND: u64 = 10_000_000;
    // FILETIME counts 100 ns units from 1601-01-01 UTC.
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let ticks = ((filetime.dwHighDateTime as u64) << 32) | filetime.dwLowDateTime as u64;
    let (ticks, after_epoch) = if ticks >= UNIX_EPOCH_TICKS {
        (ticks - UNIX_EPOCH_TICKS, true)
    } else {
        (UNIX_EPOCH_TICKS - ticks, false)
    };
    let duration = Duration::new(
        ticks / TICKS_PER_SECOND,
        ((ticks % TICKS_PER_SECOND) * 100) as u32,
    );
    if after_epoch {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_unc_network_roots_without_resolving_them() {
        assert!(is_network_path(Path::new(r"\\server\share\folder")));
        assert!(is_network_path(Path::new(r"\\?\UNC\server\share\folder")));
        assert!(!is_network_path(Path::new(r"relative\folder")));
    }

    #[test]
    fn large_fetch_batches_keep_unicode_entries_and_metadata() {
        use std::collections::HashSet;
        use std::fs;

        let root = tempfile::tempdir().expect("temporary directory");
        let mut expected = HashSet::new();
        for index in 0..205 {
            let name = format!("entry-{index:03}.txt");
            fs::write(root.path().join(&name), name.as_bytes()).expect("create entry");
            expected.insert(name);
        }
        let unicode_name = "café-🖼.txt";
        fs::write(root.path().join(unicode_name), b"unicode").expect("create Unicode entry");
        expected.insert(unicode_name.to_owned());

        let pattern =
            windows_path_to_wide(&root.path().join("*")).expect("encode directory search pattern");
        let mut reader = LargeFetchReader::open(root.path().to_path_buf(), &pattern)
            .expect("open large-fetch reader");
        let mut observed = HashSet::new();
        let mut raw = Vec::new();
        loop {
            assert!(reader.read_batch(17, &mut raw).is_none());
            if raw.is_empty() {
                break;
            }
            for entry in raw.drain(..) {
                assert!(matches!(
                    entry.entry_type,
                    RawEntryType::Known {
                        is_dir: false,
                        is_symlink: false
                    }
                ));
                if entry.name == "entry-000.txt" {
                    let expected_meta = fs::metadata(root.path().join(&entry.name))
                        .expect("read standard metadata");
                    let bulk = entry.bulk_attrs.expect("large-fetch metadata");
                    assert_eq!(bulk.size, Some(expected_meta.len()));
                    assert_eq!(Some(bulk.mtime), expected_meta.modified().ok());
                    assert_eq!(bulk.ctime, expected_meta.created().ok());
                }
                observed.insert(entry.name);
            }
        }
        assert_eq!(observed, expected);
    }
}
