//! Bulk directory enumeration for Windows.
//!
//! `std::fs::ReadDir` on Windows is `FindFirstFileExW` followed by one
//! `FindNextFileW` per entry. `NtQueryDirectoryFile` returns as many
//! directory records as fit in one buffer per call, so a large directory
//! costs a few calls instead of one per entry. Records carry metadata only:
//! nothing here opens a listed file, so cloud placeholders are never
//! hydrated.
//!
//! The query class is `FileIdExtdDirectoryInformation`: it is the directory
//! record that carries the reparse-point tag `std::fs::DirEntry` reports
//! link-ness from (`FileFullDirectoryInformation` has no tag field at all).
//! A filesystem that does not answer the class falls back to
//! `std::fs::read_dir`, which reports the same entry facts.

/// The stable Win32 ABI values, repeated so the buffer parser is testable
/// without a Windows target.
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const IO_REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

/// Offsets inside one `FILE_ID_EXTD_DIR_INFORMATION` record.
const NEXT_ENTRY_OFFSET: usize = 0;
const FILE_ATTRIBUTES_OFFSET: usize = 56;
const FILE_NAME_LENGTH_OFFSET: usize = 60;
const REPARSE_TAG_OFFSET: usize = 68;
const FILE_NAME_OFFSET: usize = 88;

/// One directory record read from a buffer.
struct Record {
    /// The file name as UTF-16 units, exactly as the directory stores it.
    name: Vec<u16>,
    attributes: u32,
    reparse_tag: u32,
}

impl Record {
    /// The directory-entry facts `std::fs::DirEntry` reports for this record.
    fn entry_type(&self) -> (bool, bool) {
        let is_symlink = self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && self.reparse_tag & IO_REPARSE_TAG_NAME_SURROGATE != 0;
        // std's DirEntry::file_type describes the entry itself, never its
        // target: a junction or symlink to a directory carries a symlink
        // type (and the directory attribute), but is not reported as a dir.
        let is_dir = self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 && !is_symlink;
        (is_dir, is_symlink)
    }
}

fn read_u32(record: &[u8], offset: usize) -> Option<u32> {
    let bytes = record.get(offset..offset + 4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

/// Splits the first `written` bytes of a directory buffer into records.
///
/// The "." and ".." entries every directory contains are skipped, as
/// `std::fs::read_dir` does. A malformed tail ends the walk instead of
/// inventing entries: everything parsed before it stays.
fn parse_records(buffer: &[u8], written: usize) -> Vec<Record> {
    let mut records = Vec::new();
    let mut offset = 0;
    while let Some(record) = buffer.get(offset..written) {
        if record.len() < FILE_NAME_OFFSET {
            break;
        }
        let (Some(next), Some(attributes), Some(name_length), Some(reparse_tag)) = (
            read_u32(record, NEXT_ENTRY_OFFSET),
            read_u32(record, FILE_ATTRIBUTES_OFFSET),
            read_u32(record, FILE_NAME_LENGTH_OFFSET),
            read_u32(record, REPARSE_TAG_OFFSET),
        ) else {
            break;
        };
        let name_length = name_length as usize;
        if !name_length.is_multiple_of(2) {
            break;
        }
        let Some(name_end) = FILE_NAME_OFFSET.checked_add(name_length) else {
            break;
        };
        let Some(name_bytes) = record.get(FILE_NAME_OFFSET..name_end) else {
            break;
        };
        let mut name = Vec::with_capacity(name_length / 2);
        for pair in name_bytes.as_chunks::<2>().0 {
            name.push(u16::from_ne_bytes(*pair));
        }
        let is_dot = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
        if !is_dot && !name.is_empty() {
            records.push(Record {
                name,
                attributes,
                reparse_tag,
            });
        }
        if next == 0 {
            break;
        }
        let next = next as usize;
        if next < name_end {
            break;
        }
        let Some(next_offset) = offset.checked_add(next) else {
            break;
        };
        offset = next_offset;
    }
    records
}

#[cfg(windows)]
use std::{
    collections::VecDeque,
    ffi::OsString,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::PathBuf,
};
#[cfg(windows)]
use windows_sys::{
    Wdk::Storage::FileSystem::{FileIdExtdDirectoryInformation, NtQueryDirectoryFile},
    Win32::{
        Foundation::{
            RtlNtStatusToDosError, ERROR_FILE_NOT_FOUND, STATUS_BUFFER_OVERFLOW,
            STATUS_INVALID_INFO_CLASS, STATUS_NOT_SUPPORTED, STATUS_NO_MORE_FILES, STATUS_SUCCESS,
        },
        Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
        System::IO::IO_STATUS_BLOCK,
    },
};

#[cfg(windows)]
use super::{RawEntryType, RawListEntry};

/// One buffer holds hundreds of records; a record is at most about 600 bytes.
#[cfg(windows)]
const BUFFER_BYTES: usize = 64 * 1024;

/// A directory handle read in bulk.
#[cfg(windows)]
pub(super) struct BulkDir {
    dir: PathBuf,
    handle: std::fs::File,
    /// `u64` words keep the records' 8-byte alignment.
    buffer: Vec<u64>,
    pending: VecDeque<RawListEntry>,
    done: bool,
    restart: bool,
    /// Set when the filesystem rejects the bulk query class; enumeration
    /// then continues through `std::fs::read_dir` for this directory.
    std_fallback: Option<std::fs::ReadDir>,
}

#[cfg(windows)]
impl BulkDir {
    pub(super) fn open(dir: PathBuf) -> std::io::Result<Self> {
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dir)?;
        Ok(Self {
            dir,
            handle,
            buffer: vec![0; BUFFER_BYTES / std::mem::size_of::<u64>()],
            pending: VecDeque::new(),
            done: false,
            restart: true,
            std_fallback: None,
        })
    }

    /// Reads up to `want` entries into `raw`.
    pub(super) fn read_batch(
        &mut self,
        want: usize,
        raw: &mut Vec<RawListEntry>,
    ) -> Option<std::io::Error> {
        while raw.len() < want {
            if let Some(entry) = self.pending.pop_front() {
                raw.push(entry);
            } else if self.done {
                break;
            } else if let Err(error) = self.fill() {
                return Some(error);
            }
        }
        None
    }

    fn fill(&mut self) -> std::io::Result<()> {
        if self.std_fallback.is_some() {
            return self.fill_std();
        }
        let mut io_status = unsafe { std::mem::zeroed::<IO_STATUS_BLOCK>() };
        let status = unsafe {
            NtQueryDirectoryFile(
                self.handle.as_raw_handle(),
                std::ptr::null_mut(),
                None,
                std::ptr::null(),
                &mut io_status,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * std::mem::size_of::<u64>()) as u32,
                FileIdExtdDirectoryInformation,
                false,
                std::ptr::null(),
                self.restart,
            )
        };
        self.restart = false;
        if status == STATUS_INVALID_INFO_CLASS || status == STATUS_NOT_SUPPORTED {
            // This filesystem does not answer the FileIdExtd query class.
            // std's per-entry enumeration reports the same entry facts, so
            // it is the fallback rather than an error or a wrong record.
            self.std_fallback = Some(std::fs::read_dir(&self.dir)?);
            return self.fill_std();
        }
        if status == STATUS_NO_MORE_FILES {
            self.done = true;
            return Ok(());
        }
        if status != STATUS_SUCCESS && status != STATUS_BUFFER_OVERFLOW {
            let dos = unsafe { RtlNtStatusToDosError(status) };
            // An opened directory can still report that it holds no entries,
            // which std::fs::read_dir also turns into an empty listing.
            if dos == ERROR_FILE_NOT_FOUND {
                self.done = true;
                return Ok(());
            }
            return Err(std::io::Error::from_raw_os_error(dos as i32));
        }
        let buffer_bytes = self.buffer.len() * std::mem::size_of::<u64>();
        let written = io_status.Information.min(buffer_bytes);
        if written == 0 {
            if status == STATUS_BUFFER_OVERFLOW {
                return Err(std::io::Error::other(
                    "directory listing buffer is too small",
                ));
            }
            self.done = true;
            return Ok(());
        }
        let buffer =
            unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), written) };
        for record in parse_records(buffer, written) {
            let name = OsString::from_wide(&record.name);
            let path = self.dir.join(&name);
            let (is_dir, is_symlink) = record.entry_type();
            self.pending.push_back(RawListEntry {
                path,
                name: name.to_string_lossy().into_owned(),
                entry_type: RawEntryType::Known { is_dir, is_symlink },
                bulk_attrs: None,
            });
        }
        Ok(())
    }

    /// Drains one bounded batch from the std fallback iterator.
    fn fill_std(&mut self) -> std::io::Result<()> {
        let Some(read_dir) = self.std_fallback.as_mut() else {
            return Ok(());
        };
        loop {
            match read_dir.next() {
                Some(Ok(entry)) => {
                    let name = entry.file_name();
                    self.pending.push_back(RawListEntry {
                        path: entry.path(),
                        name: name.to_string_lossy().into_owned(),
                        entry_type: entry.file_type().into(),
                        bulk_attrs: None,
                    });
                    if self.pending.len() >= 256 {
                        break;
                    }
                }
                Some(Err(error)) => return Err(error),
                None => {
                    self.done = true;
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `FILE_ID_EXTD_DIR_INFORMATION` image with `name` as its file name.
    fn record(name: &[u16], attributes: u32, reparse_tag: u32) -> Vec<u8> {
        let mut record = vec![0u8; FILE_NAME_OFFSET + name.len() * 2];
        for (index, unit) in name.iter().enumerate() {
            let start = FILE_NAME_OFFSET + index * 2;
            record[start..start + 2].copy_from_slice(&unit.to_ne_bytes());
        }
        record[FILE_ATTRIBUTES_OFFSET..][..4].copy_from_slice(&attributes.to_ne_bytes());
        record[FILE_NAME_LENGTH_OFFSET..][..4]
            .copy_from_slice(&((name.len() * 2) as u32).to_ne_bytes());
        record[REPARSE_TAG_OFFSET..][..4].copy_from_slice(&reparse_tag.to_ne_bytes());
        record
    }

    /// Records linked the way the OS returns them.
    fn chain(records: Vec<Vec<u8>>) -> Vec<u8> {
        let mut buffer = Vec::new();
        let count = records.len();
        for (index, mut record) in records.into_iter().enumerate() {
            let next = if index + 1 == count {
                0
            } else {
                record.len() as u32
            };
            record[NEXT_ENTRY_OFFSET..][..4].copy_from_slice(&next.to_ne_bytes());
            buffer.extend_from_slice(&record);
        }
        buffer
    }

    #[test]
    fn parses_chained_records_and_keeps_their_names() {
        let buffer = chain(vec![
            record(&[b'a' as u16, b'1' as u16], FILE_ATTRIBUTE_DIRECTORY, 0),
            record(&[0x4e2d, 0x6587], 0, 0),
        ]);
        let records = parse_records(&buffer, buffer.len());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].name, [b'a' as u16, b'1' as u16]);
        assert_eq!(records[0].entry_type(), (true, false));
        assert_eq!(records[1].name, [0x4e2d, 0x6587]);
        assert_eq!(records[1].entry_type(), (false, false));
    }

    #[test]
    fn skips_dot_entries_like_std_read_dir() {
        let buffer = chain(vec![
            record(&[b'.' as u16], FILE_ATTRIBUTE_DIRECTORY, 0),
            record(&[b'.' as u16, b'.' as u16], FILE_ATTRIBUTE_DIRECTORY, 0),
            record(&[b'x' as u16], 0, 0),
        ]);
        let names: Vec<Vec<u16>> = parse_records(&buffer, buffer.len())
            .into_iter()
            .map(|record| record.name)
            .collect();
        assert_eq!(names, vec![vec![b'x' as u16]]);
        // A zero-length terminator record is not an entry.
        let buffer = chain(vec![record(&[], 0, 0), record(&[b'y' as u16], 0, 0)]);
        let names: Vec<Vec<u16>> = parse_records(&buffer, buffer.len())
            .into_iter()
            .map(|record| record.name)
            .collect();
        assert_eq!(names, vec![vec![b'y' as u16]]);
    }

    #[test]
    fn stops_before_a_truncated_tail() {
        let buffer = chain(vec![
            record(&[b'a' as u16], 0, 0),
            record(&[b'b' as u16], 0, 0),
        ]);
        let second = FILE_NAME_OFFSET + 2;
        assert_eq!(parse_records(&buffer, buffer.len()).len(), 2);
        assert_eq!(parse_records(&buffer, second + 4).len(), 1);
        assert_eq!(
            parse_records(&buffer, second + FILE_NAME_OFFSET + 1).len(),
            1
        );
        assert_eq!(parse_records(&buffer, 0).len(), 0);
    }

    #[test]
    fn stops_before_an_overlapping_record() {
        // The invalid offset lands in the first name; the next record's
        // unused bytes would otherwise look like a second name, "x".
        let mut second = record(&[], 0x0002_0000, 0);
        second[FILE_NAME_OFFSET - 2..FILE_NAME_OFFSET].copy_from_slice(&[b'x', 0]);
        let mut buffer = chain(vec![record(&[b'a' as u16], 0, 0), second]);
        buffer[NEXT_ENTRY_OFFSET..NEXT_ENTRY_OFFSET + 4]
            .copy_from_slice(&(FILE_NAME_OFFSET as u32).to_ne_bytes());

        let names: Vec<Vec<u16>> = parse_records(&buffer, buffer.len())
            .into_iter()
            .map(|record| record.name)
            .collect();
        assert_eq!(names, vec![vec![b'a' as u16]]);
    }

    #[test]
    fn maps_reparse_points_like_std() {
        let record = |attributes, reparse_tag| Record {
            name: Vec::new(),
            attributes,
            reparse_tag,
        };
        assert_eq!(
            record(FILE_ATTRIBUTE_DIRECTORY, 0).entry_type(),
            (true, false)
        );
        assert_eq!(
            record(
                FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
                0xa000_0003
            )
            .entry_type(),
            (false, true)
        );
        assert_eq!(
            record(FILE_ATTRIBUTE_REPARSE_POINT, 0xa000_000c).entry_type(),
            (false, true)
        );
        // The name-surrogate flag, not a closed list of known tags, defines
        // symlink semantics in std's Windows FileType.
        assert_eq!(
            record(
                FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
                0xa000_1234
            )
            .entry_type(),
            (false, true)
        );
        // Another reparse tag is not a symlink for std.
        assert_eq!(
            record(
                FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
                0x9000_001a
            )
            .entry_type(),
            (true, false)
        );
    }

    #[cfg(windows)]
    #[test]
    fn record_offsets_match_the_windows_abi() {
        use std::mem::offset_of;
        use windows_sys::Wdk::Storage::FileSystem::FILE_ID_EXTD_DIR_INFORMATION as Info;
        assert_eq!(NEXT_ENTRY_OFFSET, offset_of!(Info, NextEntryOffset));
        assert_eq!(FILE_ATTRIBUTES_OFFSET, offset_of!(Info, FileAttributes));
        assert_eq!(FILE_NAME_LENGTH_OFFSET, offset_of!(Info, FileNameLength));
        assert_eq!(REPARSE_TAG_OFFSET, offset_of!(Info, ReparsePointTag));
        assert_eq!(FILE_NAME_OFFSET, offset_of!(Info, FileName));
    }
}
