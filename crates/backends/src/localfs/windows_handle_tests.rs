use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::{
    fs::{symlink_dir, OpenOptionsExt},
    io::{AsRawHandle, FromRawHandle},
};
use std::path::Path;
use std::ptr;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED,
    ERROR_PRIVILEGE_NOT_HELD, ERROR_SHARING_VIOLATION, GENERIC_READ,
};

use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileDispositionInfo, FileDispositionInfoEx, FileStandardInfo,
    GetFileInformationByHandleEx, GetVolumeInformationByHandleW, SetFileInformationByHandle,
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_INFO_BY_HANDLE_CLASS, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};

const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_WRITE: u32 = 0x0002;

// Keep the mapping probe test-only without enabling extra dependency features.
#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "CreateFileMappingW"]
    fn create_file_mapping_w(
        file: *mut c_void,
        attributes: *const c_void,
        protect: u32,
        max_size_high: u32,
        max_size_low: u32,
        name: *const u16,
    ) -> *mut c_void;
    #[link_name = "MapViewOfFile"]
    fn map_view_of_file(
        mapping: *mut c_void,
        desired_access: u32,
        offset_high: u32,
        offset_low: u32,
        bytes_to_map: usize,
    ) -> *mut c_void;
    #[link_name = "FlushViewOfFile"]
    fn flush_view_of_file(base_address: *const c_void, bytes_to_flush: usize) -> i32;
    #[link_name = "UnmapViewOfFile"]
    fn unmap_view_of_file(base_address: *const c_void) -> i32;
}

struct WritableMapping {
    mapping: *mut c_void,
    view: *mut c_void,
    length: usize,
}

impl WritableMapping {
    fn new(file: &File, length: usize) -> io::Result<Self> {
        // SAFETY: `file` owns a valid handle; a null security descriptor and name
        // request an unnamed read/write mapping over the existing file.
        let mapping = unsafe {
            create_file_mapping_w(
                file.as_raw_handle(),
                ptr::null(),
                PAGE_READWRITE,
                0,
                0,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` is a valid mapping handle owned by this constructor
        // and `length` is bounded by the non-empty test file; on failure the same
        // valid `mapping` is closed and the MapView error captured before
        // `CloseHandle` can clobber it is returned.
        let (view, map_error) = unsafe {
            let view = map_view_of_file(mapping, FILE_MAP_WRITE, 0, 0, length);
            if view.is_null() {
                let error = io::Error::last_os_error();
                CloseHandle(mapping);
                (view, Some(error))
            } else {
                (view, None)
            }
        };
        if let Some(error) = map_error {
            return Err(error);
        }
        Ok(Self {
            mapping,
            view,
            length,
        })
    }

    fn overwrite(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > self.length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mapped write exceeds the view",
            ));
        }
        // SAFETY: the view is writable for `self.length` bytes, `bytes.len()` is
        // bounded by it, and the mapping stays live for the flush below.
        let flushed = unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.view.cast::<u8>(), bytes.len());
            flush_view_of_file(self.view, self.length)
        };
        if flushed == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for WritableMapping {
    fn drop(&mut self) {
        // SAFETY: both handles were created by this value and have not been released.
        unsafe {
            let _ = unmap_view_of_file(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

fn pin(path: &Path) -> io::Result<File> {
    open_for_disposition(path, FILE_SHARE_READ)
}

fn open_for_disposition(path: &Path, sharing: FILE_SHARE_MODE) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn link_count(pin: &File) -> u32 {
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: the File owns a live handle, and FileStandardInfo matches the writable buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            pin.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    assert_ne!(ok, 0, "FileStandardInfo: {}", io::Error::last_os_error());
    info.NumberOfLinks
}

fn attribute_tag(pin: &File) -> FILE_ATTRIBUTE_TAG_INFO {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the File owns a live handle, and FileAttributeTagInfo matches the writable buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            pin.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    assert_ne!(
        ok,
        0,
        "FileAttributeTagInfo: {}",
        io::Error::last_os_error()
    );
    info
}

fn require_single_link(links: u32) -> io::Result<()> {
    if links != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("refusing a file with {links} links"),
        ));
    }
    Ok(())
}

enum FileDisposition<'a> {
    Legacy(&'a FILE_DISPOSITION_INFO),
    Posix(&'a FILE_DISPOSITION_INFO_EX),
}

impl FileDisposition<'_> {
    fn parts(&self) -> (FILE_INFO_BY_HANDLE_CLASS, *const c_void, u32) {
        match self {
            Self::Legacy(info) => (
                FileDispositionInfo,
                (&raw const **info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            ),
            Self::Posix(info) => (
                FileDispositionInfoEx,
                (&raw const **info).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            ),
        }
    }
}

fn set_file_disposition(pin: &File, disposition: FileDisposition<'_>) -> io::Result<()> {
    let (class, info, info_size) = disposition.parts();
    // SAFETY: `pin` owns a live handle, and the private typed variants pair each
    // information class with a pointer and size for its matching disposition struct.
    let ok = unsafe { SetFileInformationByHandle(pin.as_raw_handle(), class, info, info_size) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mark_for_deletion(pin: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    set_file_disposition(pin, FileDisposition::Legacy(&info))
}

fn mark_for_posix_deletion(pin: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    set_file_disposition(pin, FileDisposition::Posix(&info))
}

fn mark_file_for_deletion(pin: &File) -> io::Result<()> {
    require_single_link(link_count(pin))?;
    mark_for_deletion(pin)
}

fn volume_filesystem_name(handle: &File) -> io::Result<String> {
    const FS_NAME_CAP: u32 = 64;
    let mut fs_name = [0u16; 64];
    // SAFETY: `handle` owns a live handle, the filesystem-name buffer and its
    // length match, and the remaining volume outputs are intentionally ignored.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            FS_NAME_CAP,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    Ok(String::from_utf16_lossy(&fs_name[..len]))
}

fn require_temp_volume_is_ntfs(temp: &tempfile::TempDir) {
    let probe = pin(temp.path()).expect("open temp fixture for volume query");
    let name = volume_filesystem_name(&probe).expect("query temp fixture filesystem");
    println!("temp fixture filesystem: {name}");
    assert_eq!(
        name, "NTFS",
        "handle probes require NTFS; temp fixture must reside on NTFS"
    );
}

fn log_nonempty_disposition_attempt(context: &str, pin: &File) {
    match mark_for_deletion(pin) {
        Err(error) => println!("{context}: disposition of nonempty directory was denied: {error}"),
        Ok(()) => println!(
            "{context}: disposition of nonempty directory was accepted; \
             preservation after close is still required"
        ),
    }
}

fn assert_win32_error(error: io::Error, code: u32) {
    assert_eq!(error.raw_os_error(), Some(code as i32), "{error}");
}

fn assert_mutation_denied(operation: &str, error: io::Error) {
    assert!(
        matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_SHARING_VIOLATION) | Some(ERROR_ACCESS_DENIED)
        ),
        "{operation}: unexpected error: {error}"
    );
}

#[test]
fn temp_fixture_volume_is_ntfs() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
}

#[test]
fn writable_mapping_after_origin_handle_close_refuses_file_pin() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("mapped-source");
    let initial = b"original-content";
    fs::write(&path, initial).unwrap();

    let source = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    let mapping = WritableMapping::new(&source, initial.len()).unwrap();
    drop(source); // The writable view, not the originating file handle, remains live.

    let error = match pin(&path) {
        Err(error) => error,
        Ok(handle) => {
            drop(handle);
            panic!("a source pin must refuse while a writable mapping remains live");
        }
    };
    assert_mutation_denied("pin source with a live writable mapping", error);

    // Prove the mapping remains a real writer after the source handle closes and
    // after the pin attempt; no source removal is requested by this probe.
    mapping.overwrite(b"mapped---content").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"mapped---content");
    assert!(path.try_exists().unwrap());
}

#[test]
fn file_pin_excludes_writers_rename_and_unlink() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let renamed = temp.path().join("renamed");
    fs::write(&path, b"original").unwrap();

    // The writer grants all sharing, so the conflict is with the pin's FILE_SHARE_READ.
    let writer = || {
        OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)
    };
    let existing_writer = writer().unwrap();
    assert_win32_error(pin(&path).unwrap_err(), ERROR_SHARING_VIOLATION);
    drop(existing_writer);

    let held = pin(&path).unwrap();
    let tag = attribute_tag(&held);
    assert_eq!(
        tag.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY),
        0
    );
    assert_eq!(tag.ReparseTag, 0);
    assert_win32_error(writer().unwrap_err(), ERROR_SHARING_VIOLATION);
    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&path, &renamed).unwrap_err(),
    );
    assert!(!renamed.try_exists().unwrap());
    assert_mutation_denied("unlink pinned file", fs::remove_file(&path).unwrap_err());
    mark_file_for_deletion(&held).unwrap();
    drop(held); // FileDispositionInfo takes effect on close.
    assert!(!path.try_exists().unwrap());
}

#[test]
fn file_disposition_does_not_follow_a_reused_path() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let moved = temp.path().join("moved");
    fs::write(&path, b"original").unwrap();

    // Unlike the strict pin, this control handle shares DELETE so the original
    // can move and its old name can be reused before requesting disposition.
    let mut held = open_for_disposition(&path, FILE_SHARE_READ | FILE_SHARE_DELETE).unwrap();
    fs::rename(&path, &moved).unwrap();
    File::create_new(&path)
        .unwrap()
        .write_all(b"replacement")
        .unwrap();
    let mut bytes = Vec::new();
    held.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");

    mark_file_for_deletion(&held).unwrap();
    drop(held);
    assert!(!moved.try_exists().unwrap());
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[test]
fn existing_hard_links_are_visible_by_handle_and_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let alias = temp.path().join("alias");
    fs::write(&path, b"linked").unwrap();
    fs::hard_link(&path, &alias).unwrap();

    let held = pin(&path).unwrap();
    let links = link_count(&held);
    assert_eq!(links, 2);
    assert_eq!(
        require_single_link(links).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    drop(held); // Never request disposition on this fixture.
    assert_eq!(fs::read(&path).unwrap(), b"linked");
    assert_eq!(fs::read(&alias).unwrap(), b"linked");
}

#[test]
fn hard_link_creation_while_pinned_is_observable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let alias = temp.path().join("late-alias");
    fs::write(&path, b"linked").unwrap();

    let held = pin(&path).unwrap();
    require_single_link(link_count(&held)).unwrap();
    match fs::hard_link(&path, &alias) {
        Ok(()) => {
            println!("hard link creation while pinned was allowed");
            let links = link_count(&held);
            assert_eq!(links, 2);
            assert_eq!(
                require_single_link(links).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        Err(error) => {
            println!("hard link creation while pinned was denied: {error}");
            assert_mutation_denied("create hard link", error);
            assert!(!alias.try_exists().unwrap());
            require_single_link(link_count(&held)).unwrap();
            drop(held);
            fs::hard_link(&path, &alias).unwrap();
        }
    }
    assert_eq!(fs::read(&alias).unwrap(), b"linked");
}

#[test]
fn posix_disposition_removes_only_pinned_link_after_late_hard_link() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("original");
    let alias = temp.path().join("late-alias");
    fs::write(&path, b"linked").unwrap();

    let held = pin(&path).unwrap();
    require_single_link(link_count(&held)).unwrap();
    fs::hard_link(&path, &alias).unwrap();
    assert_eq!(link_count(&held), 2);

    mark_for_posix_deletion(&held).unwrap();
    drop(held);

    assert!(
        !path.try_exists().unwrap(),
        "the pinned link should be removed"
    );
    assert_eq!(
        fs::read(&alias).unwrap(),
        b"linked",
        "the concurrently created hard link must remain intact"
    );
}

#[test]
fn directory_pin_preserves_children_during_rename_and_disposition() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let nested = parent.join("nested");
    let child = nested.join("child");
    let renamed = nested.join("renamed");
    fs::create_dir_all(&nested).unwrap();
    fs::write(&child, b"child").unwrap();

    let parent_pin = pin(&parent).unwrap();
    let nested_pin = pin(&nested).unwrap();
    let tag = attribute_tag(&nested_pin);
    assert_eq!(
        tag.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT),
        FILE_ATTRIBUTE_DIRECTORY
    );
    assert_eq!(tag.ReparseTag, 0);

    // The pins grant only FILE_SHARE_READ, so the child rename may be blocked
    // on some builds and allowed on others. Either outcome must leave the
    // child intact; only its path may differ.
    match fs::rename(&child, &renamed) {
        Ok(()) => {
            println!("child rename while the directory was pinned was allowed");
            assert!(!child.try_exists().unwrap());
            assert_eq!(fs::read(&renamed).unwrap(), b"child");
            // Reusing the old child name must not give the directory handle a
            // path to delete replacement content.
            let replacement_live = match File::create_new(&child) {
                Ok(mut file) => {
                    println!("replacement creation after rename was allowed");
                    file.write_all(b"replacement").unwrap();
                    drop(file);
                    true
                }
                Err(error) => {
                    println!("replacement creation after rename was denied: {error}");
                    assert_mutation_denied("create replacement child", error);
                    assert!(!child.try_exists().unwrap());
                    false
                }
            };
            log_nonempty_disposition_attempt("renamed child", &nested_pin);
            drop(nested_pin);
            drop(parent_pin);
            assert_eq!(
                fs::read(&renamed).unwrap(),
                b"child",
                "handle disposition must not discard the moved child"
            );
            if replacement_live {
                assert_eq!(
                    fs::read(&child).unwrap(),
                    b"replacement",
                    "handle disposition must not discard replacement content"
                );
                fs::remove_file(&child).unwrap();
            }
            assert!(
                nested.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            assert!(parent.try_exists().unwrap());
            fs::remove_file(&renamed).unwrap();
        }
        Err(error) => {
            println!("child rename while the directory was pinned was denied: {error}");
            assert_mutation_denied("rename child while directory is pinned", error);
            assert!(!renamed.try_exists().unwrap());
            assert_eq!(fs::read(&child).unwrap(), b"child");
            log_nonempty_disposition_attempt("blocked rename", &nested_pin);
            drop(nested_pin);
            drop(parent_pin);
            assert_eq!(
                fs::read(&child).unwrap(),
                b"child",
                "blocked rename must leave child data in place"
            );
            assert!(
                nested.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            fs::remove_file(&child).unwrap();
        }
    }
    assert!(!child.try_exists().unwrap());
    assert!(!renamed.try_exists().unwrap());
}

#[test]
fn empty_directories_can_be_disposed_bottom_up_by_handle() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let nested = parent.join("nested");
    fs::create_dir_all(&nested).unwrap();

    let nested_pin = pin(&nested).unwrap();
    mark_for_deletion(&nested_pin).unwrap();
    drop(nested_pin);
    assert!(!nested.try_exists().unwrap());

    let parent_pin = pin(&parent).unwrap();
    mark_for_deletion(&parent_pin).unwrap();
    drop(parent_pin);
    assert!(!parent.try_exists().unwrap());
}

#[test]
fn late_child_creation_cannot_be_lost_to_directory_disposition() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("directory");
    let child = path.join("late-child");
    fs::create_dir(&path).unwrap();

    let held = pin(&path).unwrap();
    match File::create_new(&child) {
        Ok(mut file) => {
            println!("child creation while the directory was pinned was allowed");
            file.write_all(b"late child").unwrap();
            drop(file);
            log_nonempty_disposition_attempt("late child", &held);
            drop(held);
            assert_eq!(
                fs::read(&child).unwrap(),
                b"late child",
                "handle disposition must not discard a late child"
            );
            assert!(
                path.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            // Leave fixture cleanup to TempDir: a successful disposition may
            // have made the directory delete-pending until the child is gone.
        }
        Err(error) => {
            println!("child creation while the directory was pinned was denied: {error}");
            assert_mutation_denied("create child", error);
            assert!(!child.try_exists().unwrap());
            drop(held);
            assert!(path.try_exists().unwrap());
        }
    }
}

#[test]
fn directory_pin_opens_the_reparse_point_not_its_target() {
    // The symlink tag is declared in Win32_System_SystemServices, not enabled here.
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let link = temp.path().join("link");
    fs::create_dir(&target).unwrap();
    if let Err(error) = symlink_dir(&target, &link) {
        match error.raw_os_error().map(|code| code as u32) {
            Some(
                ERROR_PRIVILEGE_NOT_HELD
                | ERROR_ACCESS_DENIED
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_FUNCTION,
            ) => {
                println!("synthetic directory symlink unavailable: {error}");
                return;
            }
            _ => panic!("create synthetic directory symlink: {error}"),
        }
    }

    let held = pin(&link).unwrap();
    let tag = attribute_tag(&held);
    assert_ne!(tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
    assert_eq!(tag.ReparseTag, IO_REPARSE_TAG_SYMLINK);
}

#[test]
fn open_reparse_point_traverses_intermediate_directory_symlink() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("target");
    let expected = b"via-intermediate-symlink";
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), expected).unwrap();
    let link = root.join("link");
    if let Err(error) = symlink_dir(&target, &link) {
        match error.raw_os_error().map(|code| code as u32) {
            Some(
                ERROR_PRIVILEGE_NOT_HELD
                | ERROR_ACCESS_DENIED
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_FUNCTION,
            ) => {
                println!("synthetic directory symlink unavailable: {error}");
                return;
            }
            _ => panic!("create synthetic directory symlink: {error}"),
        }
    }

    // `pin` passes `FILE_FLAG_OPEN_REPARSE_POINT`, yet it must still open the
    // link itself here to report the reparse point.
    let held = pin(&link).unwrap();
    assert_ne!(
        attribute_tag(&held).FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT,
        0
    );
    drop(held);

    // The same flag applies only to the final component, so traversal through
    // the intermediate directory symlink must still reach the outside file.
    let mut through = pin(&link.join("child")).unwrap();
    assert_eq!(
        attribute_tag(&through).FileAttributes
            & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY),
        0
    );
    let mut bytes = Vec::new();
    through.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
}

// ---------------------------------------------------------------------------
// Test-only handle-relative, no-follow NT probe (synthetic tempfile only).
// Opens one child component relative to a retained directory HANDLE via
// `NtCreateFile` with `RootDirectory` + `FILE_OPEN_REPARSE_POINT`, so each
// component could be inspected before descending. No production capability,
// adapter, or dependency change; no Move-safety claim.
// ---------------------------------------------------------------------------
const NT_OBJ_CASE_INSENSITIVE: u32 = 0x40;
const NT_SYNC_NONALERT: u32 = 0x20;
const NT_OPEN_REPARSE: u32 = 0x20_0000;
const NT_DIR_FILE: u32 = 0x01;
const NT_OPEN: u32 = 0x01;
const NT_SHARE_ALL: u32 = 0x07;
const NT_SYNCHRONIZE: u32 = 0x10_0000;
const NT_ATTR_NORMAL: u32 = 0x80;

// NT `UNICODE_STRING` (byte lengths + wide buffer) and `OBJECT_ATTRIBUTES`
// (`repr(C)` keeps WDK order; padding follows pointer width). Consumed by the
// kernel through a raw pointer; Rust never reads them back.
#[allow(dead_code)]
#[repr(C)]
struct NtUnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}
#[allow(dead_code)]
#[repr(C)]
struct NtObjectAttributes {
    length: u32,
    root_directory: *mut c_void,
    object_name: *const NtUnicodeString,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}
// `IO_STATUS_BLOCK` is a status union plus pointer-sized `Information`; two
// `usize` slots preserve size/alignment on 32- and 64-bit. Kernel-written only.
#[allow(dead_code)]
#[repr(C)]
struct NtIoStatusBlock {
    _status: usize,
    _information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut *mut c_void,
        desired_access: u32,
        object_attributes: *const NtObjectAttributes,
        io_status_block: *mut NtIoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> i32;
}

// Open one single-component child relative to `parent` without following a
// trailing reparse point. Rejects empty, `.`, `..`, separators, drive-colon,
// NUL, and overlong names before any FFI call; `want_directory` adds
// `FILE_DIRECTORY_FILE` for directory components.
fn nt_open_child_component(
    parent: &File,
    component: &str,
    want_directory: bool,
) -> io::Result<File> {
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.contains(['/', '\\', ':', '\0'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "child must be one named component",
        ));
    }
    let name_utf16: Vec<u16> = component.encode_utf16().collect();
    if name_utf16.is_empty() || name_utf16.len() > 16_383 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "child name has an unsupported length",
        ));
    }
    let name = NtUnicodeString {
        length: (name_utf16.len() * size_of::<u16>()) as u16,
        maximum_length: (name_utf16.len() * size_of::<u16>()) as u16,
        buffer: name_utf16.as_ptr(),
    };
    let attributes = NtObjectAttributes {
        length: size_of::<NtObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &raw const name,
        attributes: NT_OBJ_CASE_INSENSITIVE,
        security_descriptor: ptr::null(),
        security_quality_of_service: ptr::null(),
    };
    let mut io_status = NtIoStatusBlock {
        _status: 0,
        _information: 0,
    };
    let mut handle_out: *mut c_void = ptr::null_mut();
    let create_options =
        NT_SYNC_NONALERT | NT_OPEN_REPARSE | if want_directory { NT_DIR_FILE } else { 0 };
    // SAFETY: `parent` owns a live directory handle kept alive by the borrow and
    // read only during this synchronous call; `attributes`/`name`/`name_utf16`
    // stay alive and immutable with byte lengths fitting in `u16`;
    // `io_status`/`handle_out` are valid writable locals and null
    // allocation/EA selects the documented no-EA path. `ntdll` exports
    // `NtCreateFile` with this `system` signature. On error any non-null
    // `handle_out` is closed to avoid a leak; on success a null handle is an
    // error and ownership of a non-null handle moves once into the returned
    // `File` without duplication.
    return unsafe {
        let status = NtCreateFile(
            &raw mut handle_out,
            GENERIC_READ | NT_SYNCHRONIZE,
            &raw const attributes,
            &raw mut io_status,
            ptr::null(),
            NT_ATTR_NORMAL,
            NT_SHARE_ALL,
            NT_OPEN,
            create_options,
            ptr::null(),
            0,
        );
        if status < 0 {
            if !handle_out.is_null() {
                CloseHandle(handle_out);
            }
            Err(io::Error::new(
                io::ErrorKind::Other,
                format!("NtCreateFile({component}): NTSTATUS {status:#010x}"),
            ))
        } else if handle_out.is_null() {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "NtCreateFile reported success with a null handle",
            ))
        } else {
            Ok(File::from_raw_handle(handle_out))
        }
    };
}

#[test]
fn handle_relative_no_follow_descent_opens_nested_components() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // Fixture setup uses full paths before the root handle; the descent below
    // uses only HANDLE + one component per call.
    let root = temp.path().join("nt-root");
    let expected = b"nested-child-content";
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("nested").join("child"), expected).unwrap();
    let root_pin = pin(&root).unwrap();
    let nested_pin = nt_open_child_component(&root_pin, "nested", true).unwrap();
    let nested_tag = attribute_tag(&nested_pin);
    assert_eq!(
        nested_tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_DIRECTORY
    );
    assert_eq!(nested_tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
    assert_eq!(nested_tag.ReparseTag, 0);
    let mut child_pin = nt_open_child_component(&nested_pin, "child", false).unwrap();
    assert_eq!(
        attribute_tag(&child_pin).FileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT),
        0
    );
    let mut bytes = Vec::new();
    child_pin.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
    assert_eq!(
        nt_open_child_component(&root_pin, "nested/child", false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        nt_open_child_component(&root_pin, "nested\\child", false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn handle_relative_no_follow_descent_stops_at_directory_symlink() {
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // Fixture setup (including this sentinel read) uses full paths before the
    // root handle exists; it is setup, not the tested handle-relative descent.
    let outside = temp.path().join("nt-outside");
    let root = temp.path().join("nt-root-link");
    let sentinel = b"outside-sentinel-v1";
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(outside.join("child"), sentinel).unwrap();
    assert_eq!(fs::read(outside.join("child")).unwrap(), sentinel);
    if let Err(error) = symlink_dir(&outside, &root.join("link")) {
        match error.raw_os_error().map(|code| code as u32) {
            Some(
                ERROR_PRIVILEGE_NOT_HELD
                | ERROR_ACCESS_DENIED
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_FUNCTION,
            ) => {
                println!("synthetic directory symlink unavailable: {error}");
                return;
            }
            _ => panic!("create synthetic directory symlink: {error}"),
        }
    }
    let root_pin = pin(&root).unwrap();
    // Either outcome is acceptable: the reparse object itself (checked below)
    // or a fail-closed NTSTATUS. The probe never opens `child` through the
    // link, so the outside target is never descended into here.
    match nt_open_child_component(&root_pin, "link", true) {
        Ok(link_pin) => {
            let tag = attribute_tag(&link_pin);
            assert_ne!(tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
            assert_eq!(tag.ReparseTag, IO_REPARSE_TAG_SYMLINK);
        }
        Err(error) => println!("symlink no-follow open failed closed: {error}"),
    }
    assert_eq!(
        nt_open_child_component(&root_pin, "link/child", false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    drop(root_pin);
    // Post-descent assertions only; no traversal of the link happened above.
    assert_eq!(fs::read(outside.join("child")).unwrap(), sentinel);
    assert!(fs::symlink_metadata(root.join("link"))
        .unwrap()
        .file_type()
        .is_symlink());
}
