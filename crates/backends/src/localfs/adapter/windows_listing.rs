//! Batched Windows directory enumeration for LocalFS.
//!
//! `FileIdExtdDirectoryInfo` returns names, types, sizes and timestamps for
//! many entries per call. If a filesystem does not support that information
//! class or cannot open the directory handle, the listing starts through
//! `std::fs::read_dir`. It never switches after returning native entries, so
//! it cannot duplicate or omit entries across readers.

use std::{
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const NEXT_ENTRY_OFFSET: usize = 0;
const CREATION_TIME: usize = 8;
const LAST_WRITE_TIME: usize = 24;
const END_OF_FILE: usize = 40;
const FILE_ATTRIBUTES: usize = 56;
const FILE_NAME_LENGTH: usize = 60;
const REPARSE_POINT_TAG: usize = 68;
const FILE_NAME: usize = 88;
// IO_REPARSE_TAG_NAME_SURROGATE marks path redirection tags (symlinks and junctions).
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;
#[cfg(windows)]
const BUFFER_BYTES: usize = 64 * 1024;
const WINDOWS_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

#[derive(Clone, Copy)]
struct ParsedEntry<'a> {
    name: &'a [u8],
    creation_time: i64,
    last_write_time: i64,
    end_of_file: i64,
    attributes: u32,
    reparse_point_tag: u32,
}

fn is_symlink_reparse_point(is_reparse_point: bool, reparse_tag: u32) -> bool {
    is_reparse_point && reparse_tag & REPARSE_TAG_NAME_SURROGATE != 0
}

fn invalid_data() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed Windows directory enumeration buffer",
    )
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn i64_at(bytes: &[u8], offset: usize) -> Option<i64> {
    Some(i64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// Parses the linked records returned by `GetFileInformationByHandleEx`.
/// Each non-final record starts the next on an eight-byte boundary.
fn parse_buffer(buffer: &[u8]) -> io::Result<Vec<ParsedEntry<'_>>> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < buffer.len() {
        let record = buffer.get(at..).ok_or_else(invalid_data)?;
        if record.len() < FILE_NAME {
            return Err(invalid_data());
        }
        let next = usize::try_from(u32_at(record, NEXT_ENTRY_OFFSET).ok_or_else(invalid_data)?)
            .map_err(|_| invalid_data())?;
        let name_len = usize::try_from(u32_at(record, FILE_NAME_LENGTH).ok_or_else(invalid_data)?)
            .map_err(|_| invalid_data())?;
        if name_len == 0 || name_len % 2 != 0 {
            return Err(invalid_data());
        }
        let name_end = FILE_NAME.checked_add(name_len).ok_or_else(invalid_data)?;
        let name = record.get(FILE_NAME..name_end).ok_or_else(invalid_data)?;
        if name.as_chunks::<2>().0.contains(&[0, 0]) {
            return Err(invalid_data());
        }
        entries.push(ParsedEntry {
            name,
            creation_time: i64_at(record, CREATION_TIME).ok_or_else(invalid_data)?,
            last_write_time: i64_at(record, LAST_WRITE_TIME).ok_or_else(invalid_data)?,
            end_of_file: i64_at(record, END_OF_FILE).ok_or_else(invalid_data)?,
            attributes: u32_at(record, FILE_ATTRIBUTES).ok_or_else(invalid_data)?,
            reparse_point_tag: u32_at(record, REPARSE_POINT_TAG).ok_or_else(invalid_data)?,
        });
        if next == 0 {
            break;
        }
        if next % 8 != 0 || next < name_end || next >= record.len() {
            return Err(invalid_data());
        }
        at = at.checked_add(next).ok_or_else(invalid_data)?;
    }
    Ok(entries)
}

fn windows_time(filetime: i64) -> Option<SystemTime> {
    if filetime == 0 {
        return None;
    }
    let nanoseconds = (i128::from(filetime) - WINDOWS_EPOCH_TICKS).checked_mul(100)?;
    let magnitude = nanoseconds.unsigned_abs();
    let seconds = u64::try_from(magnitude / 1_000_000_000).ok()?;
    let subsecond = u32::try_from(magnitude % 1_000_000_000).ok()?;
    let duration = Duration::new(seconds, subsecond);
    if nanoseconds >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        collections::VecDeque,
        ffi::OsString,
        fs::{File, OpenOptions, ReadDir},
        os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
        path::{Path, PathBuf},
    };
    use windows_sys::Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo, GetFileInformationByHandleEx,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_ID_EXTD_DIR_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    };

    const _: () = {
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, CreationTime) == CREATION_TIME);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, LastWriteTime) == LAST_WRITE_TIME);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, EndOfFile) == END_OF_FILE);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileAttributes) == FILE_ATTRIBUTES);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength) == FILE_NAME_LENGTH);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, ReparsePointTag) == REPARSE_POINT_TAG);
        assert!(std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName) == FILE_NAME);
    };

    #[repr(align(8))]
    struct AlignedBuffer([u8; BUFFER_BYTES]);

    pub(in crate::localfs::adapter) struct BulkDir {
        dir: PathBuf,
        file: Option<File>,
        buffer: Box<AlignedBuffer>,
        pending: VecDeque<super::super::RawListEntry>,
        fallback: Option<ReadDir>,
        first: bool,
        done: bool,
    }

    impl BulkDir {
        pub(in crate::localfs::adapter) fn open(dir: PathBuf) -> io::Result<Self> {
            let file = open_handle(&dir).ok();
            let fallback = if file.is_some() {
                None
            } else {
                Some(std::fs::read_dir(&dir)?)
            };
            Ok(Self {
                dir,
                file,
                buffer: Box::new(AlignedBuffer([0; BUFFER_BYTES])),
                pending: VecDeque::new(),
                fallback,
                first: true,
                done: false,
            })
        }

        #[cfg(test)]
        pub(in crate::localfs::adapter) fn used_fallback(&self) -> bool {
            self.fallback.is_some()
        }

        pub(in crate::localfs::adapter) fn read_batch(
            &mut self,
            want: usize,
            raw: &mut Vec<super::super::RawListEntry>,
        ) -> Option<io::Error> {
            while raw.len() < want {
                if let Some(entry) = self.pending.pop_front() {
                    raw.push(entry);
                } else if self.done {
                    break;
                } else if let Some(read_dir) = self.fallback.as_mut() {
                    match read_dir.next() {
                        Some(Ok(entry)) => raw.push(raw_from_std(entry)),
                        Some(Err(error)) => return Some(error),
                        None => self.done = true,
                    }
                } else if let Err(error) = self.fill() {
                    return Some(error);
                }
            }
            None
        }

        fn fill(&mut self) -> io::Result<()> {
            let first = self.first;
            let handle = self
                .file
                .as_ref()
                .ok_or_else(|| io::Error::other("Windows directory handle is unavailable"))?
                .as_raw_handle();
            let information_class: FILE_INFO_BY_HANDLE_CLASS = if first {
                FileIdExtdDirectoryRestartInfo
            } else {
                FileIdExtdDirectoryInfo
            };
            // SAFETY: the handle is an opened directory, the aligned buffer
            // has the documented size, and the information class selects the
            // matching FILE_ID_EXTD_DIR_INFO record layout.
            let success = unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    information_class,
                    self.buffer.0.as_mut_ptr().cast(),
                    BUFFER_BYTES as u32,
                )
            };
            self.first = false;
            if success == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    self.done = true;
                    return Ok(());
                }
                if first {
                    self.file.take();
                    self.fallback = Some(std::fs::read_dir(&self.dir)?);
                    return Ok(());
                }
                return Err(error);
            }

            let entries = parse_buffer(&self.buffer.0)?;
            if entries.is_empty() {
                self.done = true;
                return Ok(());
            }
            for entry in entries {
                if let Some(raw) = raw_from_native(&self.dir, entry) {
                    self.pending.push_back(raw);
                }
            }
            Ok(())
        }
    }

    fn open_handle(dir: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(dir)
    }

    fn raw_from_std(entry: std::fs::DirEntry) -> super::super::RawListEntry {
        super::super::RawListEntry {
            path: entry.path(),
            name: entry.file_name().to_string_lossy().into_owned(),
            entry_type: entry.file_type().into(),
            bulk_attrs: None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn junction_entries_keep_type_and_defer_target_metadata() {
            let raw = raw_from_native(
                Path::new("root"),
                ParsedEntry {
                    name: &[b'l', 0, b'i', 0, b'n', 0, b'k', 0],
                    creation_time: 132_537_600_000_000_000,
                    last_write_time: 132_537_600_000_000_010,
                    end_of_file: 4,
                    attributes: FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
                    reparse_point_tag: 0xA000_0003, // IO_REPARSE_TAG_MOUNT_POINT
                },
            )
            .unwrap();
            assert!(matches!(
                raw.entry_type,
                super::super::super::RawEntryType::Known {
                    is_dir: true,
                    is_symlink: true,
                }
            ));
            assert!(raw.bulk_attrs.is_none());
        }

        #[test]
        fn cloud_reparse_entries_keep_bulk_metadata() {
            let raw = raw_from_native(
                Path::new("root"),
                ParsedEntry {
                    name: &[b'c', 0, b'l', 0, b'o', 0, b'u', 0, b'd', 0],
                    creation_time: 132_537_600_000_000_000,
                    last_write_time: 132_537_600_000_000_010,
                    end_of_file: 4,
                    attributes: FILE_ATTRIBUTE_REPARSE_POINT,
                    reparse_point_tag: 0x9000_001A, // IO_REPARSE_TAG_CLOUD
                },
            )
            .unwrap();
            assert!(matches!(
                raw.entry_type,
                super::super::super::RawEntryType::Known {
                    is_dir: false,
                    is_symlink: false,
                }
            ));
            let attrs = raw
                .bulk_attrs
                .expect("cloud placeholders retain enumerated metadata");
            assert_eq!(attrs.size, Some(4));
        }
    }

    fn raw_from_native(dir: &Path, entry: ParsedEntry<'_>) -> Option<super::super::RawListEntry> {
        let wide: Vec<u16> = entry
            .name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        if wide == [b'.' as u16] || wide == [b'.' as u16, b'.' as u16] {
            return None;
        }
        let os_name = OsString::from_wide(&wide);
        let name = String::from_utf16_lossy(&wide);
        let path = dir.join(&os_name);
        let is_dir = entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let is_reparse_point = entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        let is_symlink = is_symlink_reparse_point(is_reparse_point, entry.reparse_point_tag);
        let entry_type = if entry.attributes == 0 {
            super::super::RawEntryType::Unknown
        } else {
            super::super::RawEntryType::Known { is_dir, is_symlink }
        };
        let bulk_attrs = if entry.attributes == 0 || is_symlink {
            None
        } else {
            windows_time(entry.last_write_time).and_then(|mtime| {
                let size = if is_dir {
                    None
                } else {
                    Some(u64::try_from(entry.end_of_file).ok()?)
                };
                Some(super::super::BulkAttrs {
                    size,
                    mtime,
                    ctime: windows_time(entry.creation_time),
                })
            })
        };
        Some(super::super::RawListEntry {
            path,
            name,
            entry_type,
            bulk_attrs,
        })
    }
}

#[cfg(windows)]
pub(super) use native::BulkDir;

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_i64(bytes: &mut [u8], at: usize, value: i64) {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn record(
        name: &str,
        attributes: u32,
        reparse_point_tag: u32,
        size: i64,
        creation: i64,
        modified: i64,
    ) -> Vec<u8> {
        let name: Vec<u16> = name.encode_utf16().collect();
        let mut bytes = vec![0; FILE_NAME + name.len() * 2];
        write_i64(&mut bytes, CREATION_TIME, creation);
        write_i64(&mut bytes, LAST_WRITE_TIME, modified);
        write_i64(&mut bytes, END_OF_FILE, size);
        write_u32(&mut bytes, FILE_ATTRIBUTES, attributes);
        write_u32(&mut bytes, REPARSE_POINT_TAG, reparse_point_tag);
        write_u32(&mut bytes, FILE_NAME_LENGTH, (name.len() * 2) as u32);
        for (index, unit) in name.into_iter().enumerate() {
            let at = FILE_NAME + index * 2;
            bytes[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    fn name(entry: ParsedEntry<'_>) -> String {
        let wide: Vec<u16> = entry
            .name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        String::from_utf16_lossy(&wide)
    }

    #[test]
    fn parses_a_batch_with_utf16_names_and_entry_attributes() {
        let mut first = record(
            "plain.txt",
            0x80,
            0,
            7,
            132_537_600_000_000_000,
            132_537_600_000_000_010,
        );
        let first_offset = (first.len() + 7) & !7;
        first.resize(first_offset, 0);
        write_u32(&mut first, NEXT_ENTRY_OFFSET, first_offset as u32);
        first.extend(record(
            "隠し.txt",
            0x402,
            0x9000_001A,
            0,
            0,
            132_537_600_000_000_020,
        ));

        let parsed = parse_buffer(&first).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(name(parsed[0]), "plain.txt");
        assert_eq!(parsed[0].attributes, 0x80);
        assert_eq!(parsed[0].reparse_point_tag, 0);
        assert_eq!(parsed[0].end_of_file, 7);
        assert_eq!(parsed[0].creation_time, 132_537_600_000_000_000);
        assert_eq!(parsed[0].last_write_time, 132_537_600_000_000_010);
        assert_eq!(name(parsed[1]), "隠し.txt");
        assert_eq!(parsed[1].attributes, 0x402);
        assert_eq!(parsed[1].reparse_point_tag, 0x9000_001A);
    }

    #[test]
    fn rejects_truncated_and_misaligned_records() {
        let valid = record("name", 0x80, 0, 1, 1, 1);
        assert!(parse_buffer(&valid[..FILE_NAME - 1]).is_err());

        let mut odd_name = valid.clone();
        write_u32(&mut odd_name, FILE_NAME_LENGTH, 1);
        assert!(parse_buffer(&odd_name).is_err());

        let mut bad_next = valid.clone();
        write_u32(&mut bad_next, NEXT_ENTRY_OFFSET, 8);
        assert!(parse_buffer(&bad_next).is_err());

        let mut missing_next = valid;
        let remaining = missing_next.len() as u32;
        write_u32(&mut missing_next, NEXT_ENTRY_OFFSET, remaining);
        assert!(parse_buffer(&missing_next).is_err());
    }

    #[test]
    fn only_name_surrogate_reparse_points_are_symlinks() {
        const SYMLINK_TAG: u32 = 0xA000_000C;
        const MOUNT_POINT_TAG: u32 = 0xA000_0003;
        const CLOUD_TAG: u32 = 0x9000_001A;

        assert!(is_symlink_reparse_point(true, SYMLINK_TAG));
        assert!(is_symlink_reparse_point(true, MOUNT_POINT_TAG));
        assert!(!is_symlink_reparse_point(true, CLOUD_TAG));
        assert!(!is_symlink_reparse_point(false, SYMLINK_TAG));
    }

    #[test]
    fn converts_windows_times_without_losing_subseconds() {
        assert_eq!(windows_time(0), None);
        assert_eq!(windows_time(WINDOWS_EPOCH_TICKS as i64), Some(UNIX_EPOCH));
        assert_eq!(
            windows_time(WINDOWS_EPOCH_TICKS as i64 + 1),
            UNIX_EPOCH.checked_add(Duration::from_nanos(100))
        );
        assert_eq!(
            windows_time(WINDOWS_EPOCH_TICKS as i64 - 1),
            UNIX_EPOCH.checked_sub(Duration::from_nanos(100))
        );
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::native::BulkDir;
    use super::*;
    use std::{ffi::OsString, os::windows::ffi::OsStrExt, time::Instant};
    use tempfile::TempDir;
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

    #[test]
    fn bulk_listing_matches_read_dir_including_hidden_files_and_reports_timing() {
        let temp = TempDir::new().unwrap();
        for index in 0..1024 {
            std::fs::write(temp.path().join(format!("entry-{index:04}.txt")), b"x").unwrap();
        }
        std::fs::create_dir(temp.path().join("subdirectory")).unwrap();
        let hidden = temp.path().join("hidden.txt");
        std::fs::write(&hidden, b"hidden").unwrap();
        let hidden_wide: Vec<u16> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: the path is NUL-terminated UTF-16 and names an existing
        // temporary file owned by this test.
        assert_ne!(
            unsafe { SetFileAttributesW(hidden_wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) },
            0
        );

        let standard_started = Instant::now();
        let standard: Vec<super::super::RawListEntry> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                super::super::RawListEntry {
                    path: entry.path(),
                    name: entry.file_name().to_string_lossy().into_owned(),
                    entry_type: entry.file_type().into(),
                    bulk_attrs: None,
                }
            })
            .collect();
        let standard_elapsed = standard_started.elapsed();

        let bulk_started = Instant::now();
        let mut bulk = BulkDir::open(temp.path().to_path_buf()).unwrap();
        let mut actual = Vec::new();
        loop {
            let mut batch = Vec::new();
            if let Some(error) = bulk.read_batch(256, &mut batch) {
                panic!("bulk directory listing failed: {error}");
            }
            if batch.is_empty() {
                break;
            }
            actual.extend(batch);
        }
        let bulk_elapsed = bulk_started.elapsed();
        assert!(
            !bulk.used_fallback(),
            "NTFS bulk enumeration fell back to ReadDir"
        );

        let mut expected: Vec<_> = standard
            .into_iter()
            .map(|entry| {
                let name = entry
                    .path
                    .file_name()
                    .unwrap_or_else(|| panic!("baseline path has no filename"))
                    .to_os_string();
                assert_eq!(entry.name, name.to_string_lossy().into_owned());
                let (is_dir, is_symlink) = match entry.entry_type {
                    super::super::RawEntryType::Known { is_dir, is_symlink } => {
                        (is_dir, is_symlink)
                    }
                    super::super::RawEntryType::Unknown => {
                        panic!("ReadDir baseline returned an unknown entry type")
                    }
                };
                (name, is_dir, is_symlink)
            })
            .collect();
        let mut observed: Vec<_> = actual
            .iter()
            .map(|entry| {
                let name = entry
                    .path
                    .file_name()
                    .unwrap_or_else(|| panic!("listed path has no filename"))
                    .to_os_string();
                let (is_dir, is_symlink) = match entry.entry_type {
                    super::super::RawEntryType::Known { is_dir, is_symlink } => {
                        (is_dir, is_symlink)
                    }
                    super::super::RawEntryType::Unknown => {
                        panic!("bulk listing returned an unknown entry type")
                    }
                };
                (name, is_dir, is_symlink)
            })
            .collect();
        expected.sort_by(|left, right| left.0.cmp(&right.0));
        observed.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(observed, expected);
        assert!(observed
            .iter()
            .any(|(name, _, _)| name == &OsString::from("hidden.txt")));
        for entry in &actual {
            let metadata = std::fs::metadata(&entry.path).unwrap();
            let attrs = entry
                .bulk_attrs
                .as_ref()
                .expect("native enumeration should return file metadata");
            assert_eq!(attrs.size, metadata.is_file().then_some(metadata.len()));
            assert_eq!(attrs.mtime, metadata.modified().unwrap());
            if let Ok(created) = metadata.created() {
                assert_eq!(attrs.ctime, Some(created));
            }
        }
        println!(
            "Windows LocalFS listing: {} entries, std::fs::ReadDir={standard_elapsed:?}, bulk={bulk_elapsed:?}",
            actual.len()
        );
    }
}
