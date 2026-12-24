//! Bulk directory enumeration for macOS.
//!
//! `std::fs::ReadDir` on macOS returns names and types only, so size and
//! date sorting stat every entry the user scrolls to. `getattrlistbulk(2)`
//! returns a batch of entries with caller-requested attributes in one call:
//! the name, the object type, creation and modification times, and for
//! regular files the logical size. Entries already carrying those facts
//! reach the listing at level L1 and hydration never stats them.
//!
//! Bulk attributes describe the directory entry itself. Hydration stats
//! with `fs::metadata`, which follows symlinks, so a symlink keeps its
//! pending level and the existing stat fallback still resolves it: nothing
//! here opens a listed file, and symlinks are never reported with the
//! link's own size or times.
//!
//! A filesystem that refuses the bulk call (some network volumes) falls
//! back to `std::fs::read_dir` for that listing, which reports the same
//! entry facts without attributes. The bulk fd and the fallback iterator
//! never read the same directory at once.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The stable `<sys/attr.h>` ABI values, repeated so the buffer parser is
/// testable without a macOS target.
const CMN_NAME: u32 = 0x0000_0001;
const CMN_OBJTYPE: u32 = 0x0000_0008;
const CMN_CRTIME: u32 = 0x0000_0200;
const CMN_MODTIME: u32 = 0x0000_0400;
const CMN_ERROR: u32 = 0x2000_0000;
const CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const FILE_DATALENGTH: u32 = 0x0000_0200;

/// Every common attribute this listing asks for, returned-attrs and the
/// per-entry error slot included.
const REQUESTED_COMMON: u32 =
    CMN_RETURNED_ATTRS | CMN_ERROR | CMN_NAME | CMN_OBJTYPE | CMN_CRTIME | CMN_MODTIME;

/// `fsobj_type_t` values (`<sys/vnode.h>`) the entry type depends on.
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

/// One parsed directory record. The name has its trailing NUL removed.
struct ParsedEntry<'a> {
    name: &'a [u8],
    /// Per-entry error (`ATTR_CMN_ERROR`); the other attributes may be
    /// missing when it is not zero.
    error: u32,
    obj_type: Option<u32>,
    crtime: Option<SystemTime>,
    modtime: Option<SystemTime>,
    data_length: Option<u64>,
}

/// A kernel `timespec` as a `SystemTime`. The all-zero time means "no
/// value" in an attribute answer, so it does not become a listed time.
fn system_time(sec: i64, nsec: i64) -> Option<SystemTime> {
    if !(0..1_000_000_000).contains(&nsec) || (sec == 0 && nsec == 0) {
        return None;
    }
    let nanos = i128::from(sec).checked_mul(1_000_000_000)? + i128::from(nsec);
    let duration = Duration::from_nanos(u64::try_from(nanos.unsigned_abs()).ok()?);
    if nanos >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

/// Reads fixed-size fields one after another within one entry.
struct Fields<'a> {
    entry: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    fn take<const N: usize>(&mut self) -> Option<(&'a [u8], usize)> {
        let start = self.at;
        let bytes = self.entry.get(start..start.checked_add(N)?)?;
        self.at = start + N;
        Some((bytes, start))
    }

    fn u32(&mut self) -> Option<u32> {
        let (bytes, _) = self.take::<4>()?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    fn i64(&mut self) -> Option<i64> {
        let (bytes, _) = self.take::<8>()?;
        Some(i64::from_le_bytes(bytes.try_into().ok()?))
    }

    /// The data an `attrreference_t` points to, within this entry.
    fn reference(&mut self) -> Option<&'a [u8]> {
        let (bytes, at) = self.take::<8>()?;
        let offset = i32::from_le_bytes(bytes[..4].try_into().ok()?);
        let length = u32::from_le_bytes(bytes[4..].try_into().ok()?) as usize;
        let start = at.checked_add_signed(isize::try_from(offset).ok()?)?;
        self.entry.get(start..start.checked_add(length)?)
    }
}

/// Parses one entry (`entry` is exactly its bytes).
///
/// Fixed attributes are packed at four-byte alignment in bit order, so the
/// sequential reads stay aligned for every attribute requested here. An
/// attribute the listing did not ask for would shift everything after it,
/// so an unexpected bit makes the entry unreadable instead of misaligned.
fn parse_entry(entry: &[u8]) -> Option<ParsedEntry<'_>> {
    let mut fields = Fields { entry, at: 4 };
    let common = fields.u32()?;
    let (volume, dir, file, fork) = (fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?);
    if common & !REQUESTED_COMMON != 0 || file & !FILE_DATALENGTH != 0 || (volume | dir | fork) != 0
    {
        return None;
    }
    let error = if common & CMN_ERROR != 0 {
        fields.u32()?
    } else {
        0
    };
    if common & CMN_NAME == 0 {
        return None;
    }
    let name_with_nul = fields.reference()?;
    // A name is non-empty and ends with its only NUL.
    if name_with_nul.last() != Some(&0) {
        return None;
    }
    let name = &name_with_nul[..name_with_nul.len() - 1];
    if name.is_empty() || name.contains(&0) {
        return None;
    }
    let obj_type = if common & CMN_OBJTYPE != 0 {
        Some(fields.u32()?)
    } else {
        None
    };
    let crtime = if common & CMN_CRTIME != 0 {
        system_time(fields.i64()?, fields.i64()?)
    } else {
        None
    };
    let modtime = if common & CMN_MODTIME != 0 {
        system_time(fields.i64()?, fields.i64()?)
    } else {
        None
    };
    let data_length = if file & FILE_DATALENGTH != 0 {
        u64::try_from(fields.i64()?).ok()
    } else {
        None
    };
    Some(ParsedEntry {
        name,
        error,
        obj_type,
        crtime,
        modtime,
        data_length,
    })
}

/// Splits the first `count` entries of a filled buffer. A malformed entry
/// ends the walk instead of inventing entries: everything parsed before
/// it stays.
fn parse_entries(buffer: &[u8], count: usize) -> Vec<ParsedEntry<'_>> {
    let mut entries = Vec::new();
    let mut at = 0usize;
    for _ in 0..count {
        let Some(length_end) = at.checked_add(4) else {
            break;
        };
        let Some(length) = buffer
            .get(at..length_end)
            .and_then(|bytes| bytes.try_into().ok().map(u32::from_le_bytes))
            .filter(|&length| length >= 24)
            .and_then(|length| usize::try_from(length).ok())
        else {
            break;
        };
        let Some(entry_end) = at.checked_add(length) else {
            break;
        };
        let Some(entry) = buffer.get(at..entry_end) else {
            break;
        };
        let Some(parsed) = parse_entry(entry) else {
            break;
        };
        entries.push(parsed);
        at += length;
    }
    entries
}

/// The directory-entry facts the bulk answer carries for one record.
fn entry_type(obj_type: Option<u32>) -> super::RawEntryType {
    use super::RawEntryType;
    match obj_type {
        Some(VDIR) => RawEntryType::Known {
            is_dir: true,
            is_symlink: false,
        },
        Some(VLNK) => RawEntryType::Known {
            is_dir: false,
            is_symlink: true,
        },
        Some(0) | None => RawEntryType::Unknown,
        Some(_) => RawEntryType::Known {
            is_dir: false,
            is_symlink: false,
        },
    }
}

/// The level-L1 facts one record may carry into the listing: only a
/// complete, error-free, non-symlink answer qualifies, because hydration
/// would otherwise report the symlink target's facts under the link.
fn bulk_attrs(entry: &ParsedEntry<'_>) -> Option<super::BulkAttrs> {
    if entry.error != 0 {
        return None;
    }
    let obj_type = entry.obj_type?;
    if obj_type == VLNK {
        return None;
    }
    // A regular file without its logical size still needs the stat
    // fallback; every other kind reports no size there either.
    if obj_type == VREG && entry.data_length.is_none() {
        return None;
    }
    Some(super::BulkAttrs {
        size: (obj_type == VREG).then_some(entry.data_length).flatten(),
        mtime: entry.modtime?,
        ctime: entry.crtime,
    })
}

#[cfg(target_os = "macos")]
use super::RawListEntry;
#[cfg(target_os = "macos")]
use std::{
    collections::VecDeque,
    ffi::{c_int, c_void, OsString},
    os::fd::{AsFd, AsRawFd},
    os::unix::ffi::OsStringExt,
    path::PathBuf,
};

/// The request handed to every bulk call: names, types, both timestamps,
/// the per-entry error slot, and regular-file sizes.
#[cfg(target_os = "macos")]
#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

#[cfg(target_os = "macos")]
const ATTRLIST: AttrList = AttrList {
    bitmapcount: 5,
    reserved: 0,
    commonattr: REQUESTED_COMMON,
    volattr: 0,
    dirattr: 0,
    fileattr: FILE_DATALENGTH,
    forkattr: 0,
};

#[cfg(target_os = "macos")]
extern "C" {
    fn getattrlistbulk(
        dirfd: c_int,
        alist: *const AttrList,
        buffer: *mut c_void,
        buffer_size: usize,
        options: u64,
    ) -> c_int;
}

/// One buffer holds hundreds of records; a record with a long name is at
/// most about 600 bytes.
#[cfg(target_os = "macos")]
const BUFFER_BYTES: usize = 64 * 1024;

/// A directory read in bulk batches.
#[cfg(target_os = "macos")]
pub(super) struct BulkDir {
    dir: PathBuf,
    file: std::fs::File,
    /// `u64` words keep the records' alignment.
    buffer: Vec<u64>,
    pending: VecDeque<RawListEntry>,
    done: bool,
    bulk_tried: bool,
    /// Set when the filesystem refuses the bulk call; enumeration then
    /// continues through `std::fs::read_dir` for this directory.
    std_fallback: Option<std::fs::ReadDir>,
}

#[cfg(target_os = "macos")]
impl BulkDir {
    pub(super) fn open(dir: PathBuf) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).open(&dir)?;
        Ok(Self {
            dir,
            file,
            buffer: vec![0; BUFFER_BYTES / std::mem::size_of::<u64>()],
            pending: VecDeque::new(),
            done: false,
            bulk_tried: false,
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
        let buffer_bytes = self.buffer.len() * std::mem::size_of::<u64>();
        let count = unsafe {
            getattrlistbulk(
                self.file.as_fd().as_raw_fd(),
                &ATTRLIST,
                self.buffer.as_mut_ptr().cast(),
                buffer_bytes,
                0,
            )
        };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if !self.bulk_tried {
                // This filesystem refuses the bulk call before answering
                // anything. std's per-entry enumeration reports the same
                // entry facts without attributes, so it is the fallback
                // rather than an error or a silently empty listing.
                self.bulk_tried = true;
                self.std_fallback = Some(std::fs::read_dir(&self.dir)?);
                return self.fill_std();
            }
            return Err(error);
        }
        self.bulk_tried = true;
        if count == 0 {
            self.done = true;
            return Ok(());
        }
        let buffer =
            unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), buffer_bytes) };
        let parsed = parse_entries(buffer, count as usize);
        if parsed.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "getattrlistbulk returned an unreadable batch",
            ));
        }
        for entry in parsed {
            if entry.name == b"." || entry.name == b".." {
                continue;
            }
            let name = OsString::from_vec(entry.name.to_vec());
            self.pending.push_back(RawListEntry {
                path: self.dir.join(&name),
                name: name.to_string_lossy().into_owned(),
                entry_type: entry_type(entry.obj_type),
                bulk_attrs: bulk_attrs(&entry),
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
    use std::time::Duration;

    /// What one test entry holds.
    #[derive(Default)]
    struct Spec {
        name: &'static str,
        error: Option<u32>,
        obj_type: Option<u32>,
        crtime: Option<(i64, i64)>,
        modtime: Option<(i64, i64)>,
        data_length: Option<u64>,
    }

    /// Packs one entry the way the kernel does: fixed fields, then the
    /// name, padded to a four-byte boundary.
    fn entry(spec: &Spec) -> Vec<u8> {
        let mut common = CMN_RETURNED_ATTRS | CMN_NAME;
        let mut file = 0;
        let mut fixed = Vec::new();
        if let Some(error) = spec.error {
            common |= CMN_ERROR;
            fixed.extend_from_slice(&error.to_le_bytes());
        }
        let reference_at = 24 + fixed.len();
        fixed.extend_from_slice(&[0; 8]); // The name's reference, filled in below.
        if let Some(obj_type) = spec.obj_type {
            common |= CMN_OBJTYPE;
            fixed.extend_from_slice(&obj_type.to_le_bytes());
        }
        for (value, bit) in [(spec.crtime, CMN_CRTIME), (spec.modtime, CMN_MODTIME)] {
            if let Some((sec, nsec)) = value {
                common |= bit;
                fixed.extend_from_slice(&sec.to_le_bytes());
                fixed.extend_from_slice(&nsec.to_le_bytes());
            }
        }
        if let Some(size) = spec.data_length {
            file |= FILE_DATALENGTH;
            fixed.extend_from_slice(&size.to_le_bytes());
        }
        let mut out = vec![0u8; 4];
        for word in [common, 0, 0, file, 0] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.extend_from_slice(&fixed);
        let name_at = out.len();
        out.extend_from_slice(spec.name.as_bytes());
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        let offset = i32::try_from(name_at - reference_at).expect("name offset fits");
        out[reference_at..reference_at + 4].copy_from_slice(&offset.to_le_bytes());
        out[reference_at + 4..reference_at + 8].copy_from_slice(
            &u32::try_from(spec.name.len() + 1)
                .expect("name length fits")
                .to_le_bytes(),
        );
        let total = u32::try_from(out.len()).expect("entry length fits");
        out[..4].copy_from_slice(&total.to_le_bytes());
        out
    }

    fn file(name: &'static str) -> Spec {
        Spec {
            name,
            error: Some(0),
            obj_type: Some(VREG),
            crtime: Some((1_700_000_000, 250_000_000)),
            modtime: Some((1_700_100_000, 0)),
            data_length: Some(4096),
        }
    }

    #[test]
    fn parses_chained_entries_and_their_attributes() {
        let mut buffer = entry(&file("plain.txt"));
        buffer.extend(entry(&Spec {
            name: "folder",
            error: Some(0),
            obj_type: Some(VDIR),
            modtime: Some((1_699_000_000, 125_000_000)),
            ..Spec::default()
        }));
        buffer.extend(entry(&Spec {
            name: "link",
            obj_type: Some(VLNK),
            data_length: Some(9),
            ..Spec::default()
        }));
        let parsed = parse_entries(&buffer, 3);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, b"plain.txt");
        assert_eq!(parsed[0].obj_type, Some(VREG));
        assert_eq!(parsed[0].data_length, Some(4096));
        assert_eq!(
            parsed[0].modtime,
            Some(UNIX_EPOCH + Duration::from_secs(1_700_100_000))
        );
        assert_eq!(
            parsed[0].crtime,
            Some(UNIX_EPOCH + Duration::new(1_700_000_000, 250_000_000))
        );
        assert_eq!(parsed[1].obj_type, Some(VDIR));
        assert_eq!(parsed[1].data_length, None);
        assert_eq!(parsed[2].obj_type, Some(VLNK));
    }

    #[test]
    fn error_entries_stay_unattributed() {
        let buffer = entry(&Spec {
            error: Some(13),
            ..file("locked")
        });
        let parsed = parse_entries(&buffer, 1);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].error, 13);
        assert!(bulk_attrs(&parsed[0]).is_none());
    }

    #[test]
    fn only_complete_non_symlink_answers_carry_bulk_attrs() {
        let buffer = entry(&file("plain.txt"));
        let parsed = parse_entries(&buffer, 1);
        let attrs = bulk_attrs(&parsed[0]).expect("complete file answer");
        assert_eq!(attrs.size, Some(4096));
        assert_eq!(attrs.mtime, UNIX_EPOCH + Duration::from_secs(1_700_100_000));
        assert!(attrs.ctime.is_some());

        let dir_buffer = entry(&Spec {
            name: "folder",
            error: Some(0),
            obj_type: Some(VDIR),
            modtime: Some((1_699_000_000, 0)),
            ..Spec::default()
        });
        let parsed = parse_entries(&dir_buffer, 1);
        let attrs = bulk_attrs(&parsed[0]).expect("directory answer");
        assert_eq!(
            attrs.size, None,
            "directories report no size, like hydration"
        );

        let link_buffer = entry(&Spec {
            name: "link",
            obj_type: Some(VLNK),
            modtime: Some((1_699_000_000, 0)),
            data_length: Some(9),
            ..Spec::default()
        });
        let parsed = parse_entries(&link_buffer, 1);
        assert!(
            bulk_attrs(&parsed[0]).is_none(),
            "symlinks stay for the stat fallback"
        );

        let bare_buffer = entry(&Spec {
            data_length: None,
            ..file("bare")
        });
        let parsed = parse_entries(&bare_buffer, 1);
        assert!(
            bulk_attrs(&parsed[0]).is_none(),
            "a regular file without its size still needs the stat fallback"
        );
    }

    #[test]
    fn stops_before_a_truncated_tail() {
        let buffer = entry(&file("plain.txt"));
        for cut in [0, 3, 20, 40, buffer.len() - 1] {
            assert_eq!(
                parse_entries(&buffer[..cut.min(buffer.len())], 1).len(),
                0,
                "cut at {cut}"
            );
        }
        assert_eq!(parse_entries(&buffer, 1).len(), 1);
        assert_eq!(parse_entries(&buffer, 0).len(), 0);
    }

    #[test]
    fn rejects_unasked_attributes_and_broken_names() {
        // An attribute that was not asked for shifts every later field.
        let mut odd = entry(&file("plain.txt"));
        odd[4..8].copy_from_slice(&(REQUESTED_COMMON | 0x2).to_le_bytes());
        assert_eq!(parse_entries(&odd, 1).len(), 0);

        // A name reference pointing outside the entry.
        let mut far = entry(&file("plain.txt"));
        far[28..32].copy_from_slice(&1000i32.to_le_bytes());
        assert_eq!(parse_entries(&far, 1).len(), 0);

        // A name without its terminating NUL.
        let mut unterminated = entry(&file("plain.txt"));
        let tail = unterminated.len() - 3;
        unterminated[tail..].fill(b'x');
        assert_eq!(parse_entries(&unterminated, 1).len(), 0);
    }

    #[test]
    fn timespec_conversion_covers_fractions_and_the_epoch() {
        assert_eq!(
            system_time(1_700_000_000, 1),
            Some(UNIX_EPOCH + Duration::new(1_700_000_000, 1))
        );
        assert_eq!(system_time(0, 0), None, "the zero time carries no value");
        assert_eq!(
            system_time(-1, 500_000_000),
            Some(UNIX_EPOCH - Duration::new(0, 500_000_000))
        );
        assert_eq!(system_time(5, 1_000_000_000), None, "unnormalized fraction");
        assert_eq!(system_time(5, -1), None);
    }

    #[test]
    fn maps_object_types_like_std_file_types() {
        use super::super::RawEntryType;
        let known = |obj_type| match entry_type(obj_type) {
            RawEntryType::Known { is_dir, is_symlink } => (is_dir, is_symlink),
            RawEntryType::Unknown => panic!("expected a known type"),
        };
        assert_eq!(known(Some(VREG)), (false, false));
        assert_eq!(known(Some(VDIR)), (true, false));
        assert_eq!(known(Some(VLNK)), (false, true));
        assert_eq!(
            known(Some(7)),
            (false, false),
            "a FIFO is neither dir nor link"
        );
        assert!(matches!(entry_type(None), RawEntryType::Unknown));
        assert!(matches!(entry_type(Some(0)), RawEntryType::Unknown));
    }
}
