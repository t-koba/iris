use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::{
    fs::{symlink_dir, OpenOptionsExt},
    io::{AsHandle, AsRawHandle},
};
use std::path::{Component, Path};
use std::ptr;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED,
    ERROR_PRIVILEGE_NOT_HELD, ERROR_SHARING_VIOLATION,
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

// Keep LocalFS sibling modules available to nested tests via `super::...`.
use super::{adapter, move_pin, stable_id};

use super::move_pin::windows as prod;
use super::move_pin::{is_ntfs_filesystem_name, validate_relative_components};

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

// ---------------------------------------------------------------------------
// Test wrappers over the production move-pin operations. Every handle probe
// below exercises the same production code as `LocalFsAdapter::pin_move_source`
// (open, attribute, volume, disposition), not a parallel test-only copy.
// ---------------------------------------------------------------------------

fn pin(path: &Path) -> io::Result<File> {
    prod::pin_file(path)
}

fn open_for_disposition(path: &Path, sharing: FILE_SHARE_MODE) -> io::Result<File> {
    prod::open_for_disposition(path, sharing)
}

fn link_count(pin: &File) -> u32 {
    prod::file_link_count(pin).expect("FileStandardInfo")
}

fn attribute_tag(pin: &File) -> FILE_ATTRIBUTE_TAG_INFO {
    prod::file_attribute_tag(pin).expect("FileAttributeTagInfo")
}

fn require_single_link(links: u32) -> io::Result<()> {
    prod::require_single_link(links)
}

fn mark_for_deletion(pin: &File) -> io::Result<()> {
    prod::mark_for_deletion(pin)
}

fn mark_for_posix_deletion(pin: &File) -> io::Result<()> {
    prod::mark_for_posix_deletion(pin)
}

fn mark_file_for_deletion(pin: &File) -> io::Result<()> {
    prod::mark_file_for_deletion(pin)
}

fn volume_filesystem_name(handle: &File) -> io::Result<String> {
    prod::volume_filesystem_name(handle)
}

pub(super) fn require_temp_volume_is_ntfs(temp: &tempfile::TempDir) {
    let probe = pin(temp.path()).expect("open temp fixture for volume query");
    let name = volume_filesystem_name(&probe).expect("query temp fixture filesystem");
    println!("temp fixture filesystem: {name}");
    assert!(
        is_ntfs_filesystem_name(&name),
        "handle probes require NTFS; temp fixture must reside on NTFS"
    );
}

fn create_junction(temp: &tempfile::TempDir, link: &str, target: &str) -> io::Result<()> {
    // `link` and `target` are fixed fixture names, not caller paths; setting
    // the working directory avoids interpolating the temp path into cmd.exe.
    let output = std::process::Command::new("cmd.exe")
        .current_dir(temp.path())
        .args(["/d", "/c", "mklink", "/J", link, target])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "synthetic junction creation failed with status {}",
            output.status
        )))
    }
}

fn pin_directory_chain(root: &Path, relative: &Path) -> io::Result<Vec<File>> {
    // Synthetic directory chain that mirrors the production component-wise
    // pin: each component is opened with production `pin_file` and validated
    // with production `require_plain_directory`, then retained to block its
    // own rename for the probe lifetime.
    let mut current = root.to_path_buf();
    let mut pins = Vec::new();
    let root_handle = pin(&current)?;
    prod::require_plain_directory(&root_handle)?;
    pins.push(root_handle);

    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory walk accepts only normal relative components",
            ));
        };
        current.push(name);
        let handle = pin(&current)?;
        prod::require_plain_directory(&handle)?;
        pins.push(handle);
    }
    Ok(pins)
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

mod adapter_lifecycle;
mod destination_recovery;
mod production_pin;
mod raw_handles;
