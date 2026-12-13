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

#[test]
fn temp_fixture_volume_is_ntfs() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
}

#[tokio::test]
async fn writable_mapping_after_origin_handle_close_refuses_file_pin() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::error::BackendError;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let assert_denied = |operation: &str, result: Result<ObjectRef, BackendError>| {
        let error = match result {
            Err(BackendError::Internal(error)) => error.downcast::<io::Error>().unwrap(),
            Err(error) => panic!("{operation}: unexpected error: {error}"),
            Ok(_) => panic!("{operation}: pin unexpectedly succeeded"),
        };
        assert_mutation_denied(operation, *error);
    };

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("mapped-source");
    let initial = b"original-content";
    fs::write(&path, initial).unwrap();

    let backend_id = BackendId("mapped-source".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(
            super::stable_id::get_stable_id(&path).unwrap(),
        )),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id,
            stable_id: StableId(iris_platform_integration::staging::encode_path(&path)),
        },
        parent_stable_id: None,
        display_path: "mapped-source".into(),
    };
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    assert_denied(
        "pin source with a share-all writer",
        adapter.pin_move_source(&source).await,
    );

    let mapping = WritableMapping::new(&writer, initial.len()).unwrap();
    drop(writer);
    assert_denied(
        "pin source with only a live writable mapping",
        adapter.pin_move_source(&source).await,
    );

    // Prove the mapping remains a real writer after the source handle closes and
    // after the pin attempt; no source removal is requested by this probe.
    mapping.overwrite(b"mapped---content").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"mapped---content");
    drop(mapping);

    let pinned = adapter
        .pin_move_source(&source)
        .await
        .expect("pin after unmap");
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert!(super::move_pin::local_move_pin(&pinned)
        .unwrap()
        .is_fully_released());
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
fn pinned_directory_chain_blocks_renaming_its_path_components() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let nested = root.join("nested");
    let moved_root = temp.path().join("moved-root");
    let moved_nested = root.join("moved-nested");
    fs::create_dir_all(&nested).unwrap();

    let expected_root = super::stable_id::get_stable_id(&root).unwrap();
    let expected_nested = super::stable_id::get_stable_id(&nested).unwrap();
    let pins = pin_directory_chain(&root, Path::new("nested")).unwrap();
    assert_eq!(
        super::stable_id::get_stable_id_from_handle(pins[0].as_handle()).unwrap(),
        expected_root
    );
    assert_eq!(
        super::stable_id::get_stable_id_from_handle(pins[1].as_handle()).unwrap(),
        expected_nested
    );
    assert_mutation_denied(
        "rename pinned root directory",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned nested directory",
        fs::rename(&nested, &moved_nested).unwrap_err(),
    );
    assert!(root.try_exists().unwrap());
    assert!(nested.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!moved_nested.try_exists().unwrap());

    drop(pins);
    fs::rename(&nested, &moved_nested).unwrap();
    fs::rename(&root, &moved_root).unwrap();
    assert!(moved_root.join("moved-nested").try_exists().unwrap());
}

#[test]
fn component_walk_rejects_intermediate_symlink_and_releases_parent_pins() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("outside");
    let moved_root = temp.path().join("moved-root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), b"outside root").unwrap();
    if let Err(error) = symlink_dir(&target, root.join("link")) {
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

    let error = pin_directory_chain(&root, Path::new("link/child")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        fs::read(root.join("link").join("child")).unwrap(),
        b"outside root"
    );

    // Returning the reparse-point error drops every acquired ancestor handle.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("link").join("child")).unwrap(),
        b"outside root"
    );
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

// ---------------------------------------------------------------------------
// Production NTFS move-source pin: open-then-validate by handle.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn production_pin(root: &Path, relative: &str) -> (Vec<File>, Vec<File>, File) {
    let relative_path = Path::new(relative);
    let full = relative_path
        .components()
        .fold(root.to_path_buf(), |mut acc, c| {
            if let Component::Normal(name) = c {
                acc.push(name);
            }
            acc
        });
    let expected = super::stable_id::get_stable_id(&full).expect("stable id of fixture");
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    prod::pin_ntfs_regular_file(root, relative_path, &expected, Some(&trusted_root))
        .expect("production pin")
}

#[allow(dead_code)]
fn production_pin_with_root(
    root: &Path,
    relative: &Path,
    expected: &iris_core_domain::types::object::StableId,
    expected_root: Option<&iris_core_domain::types::object::StableId>,
) -> (Vec<File>, Vec<File>, File) {
    prod::pin_ntfs_regular_file(root, relative, expected, expected_root).expect("production pin")
}

#[test]
fn production_pin_binds_identity_and_serves_handle_reads() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let relative = "sub/file.txt";
    let full = root.join("sub").join("file.txt");
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(&full, b"pinned-content").unwrap();

    let expected = super::stable_id::get_stable_id(&full).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(root, Path::new(relative), &expected, Some(&trusted_root))
            .expect("production pin must succeed");
    assert!(!chain.is_empty(), "component chain retains root");
    // Identity is bound at pin time.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    // Handle reads serve the pinned revision.
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"pinned-content");
    // Final-path containment holds inside the validated root.
    let root_final = prod::final_path_by_handle(&chain[0]).unwrap();
    let volume = prod::final_path_by_handle(&ancestors[0]).unwrap();
    assert!(volume.starts_with(r"\\?\Volume{") && volume.ends_with(r"}\"));
    assert!(root_final.starts_with(&volume));
    let file_final = prod::final_path_by_handle(&file_pin).unwrap();
    let remainder = super::move_pin::final_path_remainder(&root_final, &file_final)
        .expect("pinned file inside root");
    assert!(super::move_pin::remainder_matches_relative(
        remainder,
        Path::new(relative)
    ));
    drop((file_pin, chain, ancestors));
    assert_eq!(fs::read(&full).unwrap(), b"pinned-content");
}

#[test]
fn production_pin_renames_verified_file_without_replacing_either_name() {
    use super::stable_id::get_stable_id;
    use crate::common::WindowsRenameTarget;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    let source = root.join("source");
    let destination = target.join("x");
    fs::write(&source, b"original").unwrap();
    fs::write(&destination, b"occupied").unwrap();
    let expected = get_stable_id(&source).unwrap();
    let target_id = get_stable_id(&target).unwrap();
    let leaf = Path::new("x");
    let retain = |path: &Path| {
        OpenOptions::new()
            .access_mode(FILE_ADD_FILE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    };
    let parent = retain(root);
    let target_handle = retain(&target);
    let physical = prod::final_path_by_handle(&target_handle).unwrap();
    let physical = Path::new(&physical);
    let recover = || prod::hold_recovery_file(physical, leaf, &target_id, &expected);
    let (_ancestors, _chain, pin) = production_pin(root, "source");
    let mut verified = Vec::new();
    (&pin).read_to_end(&mut verified).unwrap();
    assert_eq!(verified, b"original");

    let rename = |dir: &File, path: &Path| {
        WindowsRenameTarget::new(path.file_name().unwrap())
            .unwrap()
            .rename_no_replace(pin.as_handle(), dir.as_handle())
    };
    assert_eq!(
        rename(&target_handle, &destination).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&source).unwrap(), verified);
    assert_eq!(fs::read(&destination).unwrap(), b"occupied");
    fs::remove_file(&destination).unwrap();

    // Joining "x:extra" would discard the directory as X: is a drive prefix.
    let stream = |file: &Path| {
        let mut path = file.as_os_str().to_owned();
        path.push(":extra");
        path
    };
    let late = fs::write(stream(&source), b"late");
    rename(&target_handle, &destination).unwrap();
    assert!(!source.try_exists().unwrap());
    assert_eq!(get_stable_id(&destination).unwrap(), expected);
    fs::write(&source, b"replacement").unwrap();
    assert_eq!(
        rename(&parent, &source).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(recover().is_err(), "live owner must exclude recovery");
    // Simulate restart: no original file or directory reservations survive.
    drop((pin, _chain, _ancestors, parent, target_handle));
    assert_eq!(fs::read(&source).unwrap(), b"replacement");
    assert_eq!(fs::read(&destination).unwrap(), verified);
    if let Err(error) = late {
        assert_mutation_denied("create named stream", error);
        fs::write(stream(&destination), b"late").unwrap();
    }
    assert_eq!(fs::read(stream(&destination)).unwrap(), b"late");
    assert!(prod::pin_ntfs_regular_file(&target, leaf, &expected, Some(&target_id)).is_err());
    let wrong_parent = get_stable_id(root).unwrap();
    assert!(prod::hold_recovery_file(physical, leaf, &wrong_parent, &expected).is_err());
    assert!(prod::hold_recovery_file(&target, leaf, &target_id, &expected).is_err());
    let alias = physical.with_file_name("TARGET");
    assert!(prod::hold_recovery_file(&alias, leaf, &target_id, &expected).is_err());
    for invalid in ["X", "x/.", r".\x", "../target/x", "x:extra", "x::$DATA"] {
        assert!(
            prod::hold_recovery_file(physical, Path::new(invalid), &target_id, &expected).is_err()
        );
    }
    let proof = recover().unwrap();
    assert!(recover().is_err());
    drop(proof);
    let preserved = target.join("preserved");
    fs::rename(&destination, &preserved).unwrap();
    fs::write(&destination, &verified).unwrap();
    assert!(recover().is_err(), "same bytes but different identity");
    assert_eq!(fs::read(stream(&preserved)).unwrap(), b"late");
}

#[test]
fn production_pin_rejects_traversal_absolute_and_reparse() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), b"outside").unwrap();
    fs::write(root.join("file"), b"inside").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let trusted_temp = super::stable_id::get_stable_id(temp.path()).unwrap();

    for spelling in [
        "../outside/secret",
        r"C:\outside\file",
        "",
        "file/",
        r"file\",
        "file/.",
        r"file\.",
        r"file/\.",
        r"dir\file./.",
        "file:stream",
        "dir:stream/file",
    ] {
        let path = Path::new(spelling);
        assert_eq!(
            validate_relative_components(path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(prod::pin_ntfs_regular_file(&root, path, &expected, Some(&trusted_root)).is_err());
    }
    assert!(validate_relative_components(Path::new(r"dir/./file.")).is_ok());

    // Symlink file and symlink component are rejected by handle reparse check
    // or by the final-path remainder mismatch.
    let target = temp.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), b"via-link").unwrap();
    let link = root.join("link");
    let file_link = root.join("file-link");
    let mut skipped = 0;
    match symlink_dir(&target, &link) {
        Ok(()) => {
            assert!(prod::pin_ntfs_regular_file(
                &root,
                Path::new("link/child"),
                &expected,
                Some(&trusted_root)
            )
            .is_err());
        }
        Err(error)
            if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(
                    ERROR_PRIVILEGE_NOT_HELD
                        | ERROR_ACCESS_DENIED
                        | ERROR_NOT_SUPPORTED
                        | ERROR_INVALID_FUNCTION
                )
            ) =>
        {
            println!("synthetic directory symlink unavailable: {error}");
            skipped += 1;
        }
        Err(error) => panic!("create synthetic directory symlink: {error}"),
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_file;
        match symlink_file(root.join("file"), &file_link) {
            Ok(()) => {
                assert!(prod::pin_ntfs_regular_file(
                    &root,
                    Path::new("file-link"),
                    &expected,
                    Some(&trusted_root)
                )
                .is_err());
            }
            Err(error)
                if matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(
                        ERROR_PRIVILEGE_NOT_HELD
                            | ERROR_ACCESS_DENIED
                            | ERROR_NOT_SUPPORTED
                            | ERROR_INVALID_FUNCTION
                    )
                ) =>
            {
                println!("synthetic file symlink unavailable: {error}");
                skipped += 1;
            }
            Err(error) => panic!("create synthetic file symlink: {error}"),
        }
    }
    // Directories are not regular-file sources.
    assert!(
        prod::pin_ntfs_regular_file(&root, Path::new("."), &expected, Some(&trusted_root)).is_err()
    );
    let dir_expected = super::stable_id::get_stable_id(&root).unwrap();
    assert!(prod::pin_ntfs_regular_file(
        temp.path(),
        Path::new("root"),
        &dir_expected,
        Some(&trusted_temp)
    )
    .is_err());
    println!("reparse skips: {skipped}");

    // Failed pins leak no handles: the live names remain usable.
    assert_eq!(fs::read(root.join("file")).unwrap(), b"inside");
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
}

#[test]
fn production_pin_rejects_identity_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    fs::write(root.join("a"), b"a").unwrap();
    fs::write(root.join("b"), b"b").unwrap();
    let wrong = super::stable_id::get_stable_id(&root.join("b")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    // Requesting `a` with `b`'s identity must fail closed.
    assert!(
        prod::pin_ntfs_regular_file(root, Path::new("a"), &wrong, Some(&trusted_root)).is_err()
    );
    assert_eq!(fs::read(root.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"b");
}

#[test]
fn production_pin_concurrent_component_replacement_is_safe() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&file).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();

    // Hold the production pin while another thread hammers the namespace.
    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("sub/file"), &expected, Some(&trusted_root))
            .unwrap();
    // Component-wise pin retains root + `sub`: intermediate renames are blocked.
    assert_eq!(chain.len(), 2, "root + one intermediate");
    // The retained intermediate handle blocks its own rename while held.
    assert!(
        fs::rename(&sub, root.join("sub-moved")).is_err(),
        "retained intermediate must block rename"
    );
    assert!(!root.join("sub-moved").try_exists().unwrap());
    let attacker = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Concurrent replacement attempts after the direct check: all must
            // either fail or leave the pinned revision intact.
            let _ = fs::rename(&sub, root.join("sub-moved"));
            let _ = fs::create_dir(root.join("sub"));
            let _ = fs::write(root.join("sub").join("file"), b"replacement");
            let _ = fs::hard_link(&file, root.join("late-alias"));
        });
        // Pinned reads stay immutable while the namespace churns.
        let dup = file_pin.try_clone().unwrap();
        let mut positional = super::move_pin::PinnedPositionalReader::new(
            dup,
            0,
            b"original".len() as u64,
            std::sync::Arc::new(std::sync::Mutex::new(())),
        );
        let mut bytes = Vec::new();
        {
            use std::io::Read;
            positional.read_to_end(&mut bytes).unwrap();
        }
        bytes
    });
    assert_eq!(attacker, b"original");
    // The pin still refers to the original revision by handle.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    drop((file_pin, chain, _ancestors));
    // No data was lost: at least the original bytes survive somewhere.
    let mut survivors = Vec::new();
    for candidate in [
        root.join("sub").join("file"),
        root.join("sub-moved").join("file"),
    ] {
        if let Ok(bytes) = fs::read(&candidate) {
            survivors.push(bytes);
        }
    }
    assert!(
        survivors.iter().any(|bytes| bytes == b"original"),
        "original content must survive concurrent replacement"
    );
}

#[test]
fn production_pin_ancestor_rename_is_blocked_during_seam() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let root = parent.join("root");
    let sub = root.join("sub");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&root).unwrap();
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&file).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let parent_moved = temp.path().join("parent-moved");

    // The seam runs after ancestors + root are retained but before any
    // descendant opens, while ancestor share reservations are held.
    // Attempting to rename a retained ancestor must be denied
    // deterministically: the vulnerable replacement window is closed.
    let seam_parent = parent.clone();
    let seam_moved = parent_moved.clone();
    let seam = || {
        let result = fs::rename(&seam_parent, &seam_moved);
        match result {
            Err(error) => assert_mutation_denied("rename retained ancestor in seam", error),
            Ok(()) => panic!("ancestor rename must be denied while pin retains it"),
        }
        assert!(!seam_moved.try_exists().unwrap());
        assert!(seam_parent.try_exists().unwrap());
    };

    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file_with_seam(
        &root,
        Path::new("sub/file"),
        &expected,
        Some(&trusted_root),
        Some(&seam as &dyn Fn()),
    )
    .unwrap();

    // Retained ancestry: at least the parent, chain: root + one intermediate.
    assert!(
        !ancestors.is_empty(),
        "ancestors above the root must be retained"
    );
    assert_eq!(chain.len(), 2, "root + one intermediate");
    // The ancestor rename remains blocked while the pin is active.
    assert_mutation_denied(
        "rename retained ancestor while pinned",
        fs::rename(&parent, &parent_moved).unwrap_err(),
    );
    assert!(!parent_moved.try_exists().unwrap());

    // Pinned-file behavior: the handle still serves the pinned revision.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");

    // The pin struct owns and releases ancestor handles: build it, verify the
    // retained counts, release, and prove the blocked rename proceeds only
    // after release while the pinned ref stays alive.
    let key = iris_core_domain::types::object::ObjectKey {
        backend_id: iris_core_domain::types::object::BackendId("seam-ancestor".to_string()),
        stable_id: iris_core_domain::types::object::StableId(
            iris_platform_integration::staging::encode_path(&file),
        ),
    };
    let pin = prod::create_pin(key, expected.clone(), ancestors, chain, file_pin);
    assert_eq!(pin.chain_len(), 2, "root + one intermediate are retained");
    assert!(
        pin.ancestor_len() > 0,
        "ancestors above the root must be retained"
    );
    assert!(!pin.is_ancestors_released());
    assert!(!pin.is_fully_released());
    pin.release_all();
    assert!(pin.is_fully_released());
    assert_eq!(pin.chain_len(), 0);
    assert_eq!(pin.ancestor_len(), 0);
    assert!(pin.is_ancestors_released());
    drop(pin);

    // Cleanup and release: the previously blocked ancestor rename now
    // proceeds, the pinned bytes survive the move, and the namespace is
    // restored for TempDir cleanup.
    fs::rename(&parent, &parent_moved).unwrap();
    assert_eq!(
        fs::read(parent_moved.join("root/sub/file")).unwrap(),
        b"original"
    );
    fs::rename(&parent_moved, &parent).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"original");
}

#[test]
fn production_pin_validates_retained_root_identity() {
    use iris_core_domain::types::object::StableId;
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    // Simulate the adapter-selected root identity: the native id at setup.
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let wrong_root = StableId("0:0".to_string());
    // Correct root identity passes and retains root + file.
    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1);
    drop(file_pin);
    drop(chain);
    // Wrong root identity fails closed without leaking handles.
    assert!(
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&wrong_root))
            .is_err()
    );
    // Failed validation releases every handle: the live names stay usable.
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
    assert_eq!(fs::read(root.join("file")).unwrap(), b"original");
}

#[test]
fn production_pin_uses_physical_ancestry_below_junction_and_rejects_retargeted_root() {
    use iris_core_domain::types::object::StableId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let physical_parent = temp.path().join("physical");
    let replacement_parent = temp.path().join("replacement");
    let physical_root = physical_parent.join("real-root");
    let replacement_root = replacement_parent.join("real-root");
    fs::create_dir_all(&physical_root).unwrap();
    fs::create_dir_all(&replacement_root).unwrap();
    fs::write(physical_root.join("source.bin"), b"original source").unwrap();
    fs::write(replacement_root.join("source.bin"), b"replacement source").unwrap();

    create_junction(&temp, "root-alias", "physical").expect("create synthetic NTFS junction");
    let configured_root = temp.path().join("root-alias").join("real-root");

    // Capture the adapter's setup identities and the expected physical parent
    // before pinning through the lexical junction path.
    let file_probe = pin(&physical_root.join("source.bin")).unwrap();
    let expected_file = StableId(prod::stable_id_string(&file_probe).unwrap());
    drop(file_probe);
    let root_probe = pin(&physical_root).unwrap();
    let trusted_root = StableId(prod::stable_id_string(&root_probe).unwrap());
    let physical_root_final = prod::final_path_by_handle(&root_probe).unwrap();
    drop(root_probe);
    let parent_probe = pin(&physical_parent).unwrap();
    let physical_parent_final = prod::final_path_by_handle(&parent_probe).unwrap();
    drop(parent_probe);

    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        &configured_root,
        Path::new("source.bin"),
        &expected_file,
        Some(&trusted_root),
    )
    .expect("production pin should follow a junction only to the validated root");
    assert_eq!(prod::stable_id_string(&file_pin).unwrap(), expected_file.0);
    let retained_root = chain.first().expect("retained root handle");
    assert_eq!(
        prod::stable_id_string(retained_root).unwrap(),
        trusted_root.0
    );
    assert!(
        prod::final_path_by_handle(retained_root)
            .unwrap()
            .eq_ignore_ascii_case(&physical_root_final),
        "retained root handle should be the physical configured root"
    );
    let retained_parent = ancestors.last().expect("retained physical parent");
    assert!(
        prod::final_path_by_handle(retained_parent)
            .unwrap()
            .eq_ignore_ascii_case(&physical_parent_final),
        "retained ancestry should follow the physical root, not the junction path"
    );
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original source");
    drop(file_pin);
    drop(chain);
    drop(ancestors);

    // Retarget the same configured lexical root to a different directory.
    // The old trusted root identity must fail before the replacement file is
    // accepted, and the failed probe must leave the junction removable.
    let replacement_probe = pin(&replacement_root).unwrap();
    let replacement_id = StableId(prod::stable_id_string(&replacement_probe).unwrap());
    drop(replacement_probe);
    assert_ne!(replacement_id, trusted_root);
    let junction = temp.path().join("root-alias");
    fs::remove_dir(&junction).unwrap();
    create_junction(&temp, "root-alias", "replacement").expect("retarget synthetic NTFS junction");
    let error = prod::pin_ntfs_regular_file(
        &configured_root,
        Path::new("source.bin"),
        &expected_file,
        Some(&trusted_root),
    )
    .expect_err("retargeted root identity must be rejected");
    let iris_core_domain::types::error::BackendError::Internal(source) = error else {
        panic!("changed root identity must be an internal validation error");
    };
    assert_eq!(source.to_string(), "move source root identity changed");
    fs::remove_dir(&junction).expect("failed pin should not retain the junction");
    assert_eq!(
        fs::read(physical_root.join("source.bin")).unwrap(),
        b"original source"
    );
    assert_eq!(
        fs::read(replacement_root.join("source.bin")).unwrap(),
        b"replacement source"
    );
}

#[test]
fn production_pin_rejects_missing_trusted_root_identity() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    // Missing trusted root fails closed even when the live root and file are valid.
    assert!(prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, None).is_err());
    // Failed pin leaks no handles: the live names stay usable.
    assert_eq!(fs::read(root.join("file")).unwrap(), b"original");
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
}

#[tokio::test]
async fn adapter_pin_rejects_missing_trusted_root_identity() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"data").unwrap();
    let file_id = super::stable_id::get_stable_id(&file).unwrap();
    let backend_id = BackendId("adapter-pin-missing-root".to_string());
    let missing = temp.path().join("missing-root");
    let adapter = LocalFsAdapter::new(missing.clone(), backend_id.clone());
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&missing.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "file".to_string(),
    };
    assert!(matches!(
        adapter.pin_move_source(&source).await,
        Err(iris_core_domain::types::error::BackendError::Unsupported {
            operation: "pin immutable move source without trusted root identity"
        })
    ));
}

#[tokio::test]
async fn adapter_pin_rejects_root_replacement_after_selection() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"selected-object").unwrap();
    let file_id = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let backend_id = BackendId("adapter-pin-root-replacement".to_string());
    // Adapter construction captures the root identity before replacement.
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    let moved_root = temp.path().join("original-root");
    fs::rename(&root, &moved_root).unwrap();
    fs::create_dir(&root).unwrap();
    // Keep the selected file's native identity intact while placing it under
    // a different root, isolating the root-identity check.
    fs::rename(moved_root.join("file"), root.join("file")).unwrap();
    assert_eq!(
        super::stable_id::get_stable_id(&root.join("file")).unwrap(),
        file_id
    );
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&root.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "file".to_string(),
    };
    assert!(adapter.pin_move_source(&source).await.is_err());
    assert_eq!(fs::read(root.join("file")).unwrap(), b"selected-object");
}

#[tokio::test]
async fn move_source_pin_captures_contextless_identity_through_lifecycle() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::{local_move_pin, native_file_context, native_file_id};
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use tokio::io::AsyncReadExt;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let contents: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
    let path = temp.path().join("file");
    fs::write(&path, &contents).unwrap();
    let expected_native = super::stable_id::get_stable_id(&path).unwrap();
    let backend_id = BackendId("pin-capture-lifecycle".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());

    // Capabilities stay disabled even though the pin lifecycle is exercised.
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    // Use the actual name-only listing ref: no native identity is present.
    let page = adapter
        .list_names(
            &ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId("root".into()),
                },
                parent_stable_id: None,
                display_path: String::new(),
            },
            None,
        )
        .await
        .expect("list source");
    let bare = page
        .entries
        .iter()
        .find(|entry| entry.name().name == "file")
        .expect("listed source")
        .name()
        .object_ref
        .clone();
    assert!(native_file_id(&bare).is_none());

    // Compare an explicit wrong identity before any successful pin is held, so
    // Windows share enforcement cannot mask the identity check.
    let bogus = ObjectRef {
        context: Some(native_file_context(StableId(format!(
            "wrong:{}",
            expected_native.0
        )))),
        ..bare.clone()
    };
    let mismatch = match adapter.pin_move_source(&bogus).await {
        Err(error) => error,
        Ok(_) => panic!("mismatched expected identity must fail closed"),
    };
    assert!(
        mismatch
            .to_string()
            .contains("move source identity changed"),
        "expected identity-specific refusal, got: {mismatch}"
    );

    let pinned = adapter
        .pin_move_source(&bare)
        .await
        .expect("contextless pin must capture the handle identity");
    let pin = local_move_pin(&pinned).expect("pinned context");
    assert_eq!(pin.stable_id, expected_native);
    assert_eq!(
        adapter
            .get_stable_id(&pinned)
            .await
            .expect("pinned stable id"),
        expected_native
    );

    // Stat and reads are served from the pinned handle.
    let metadata = adapter.stat(&pinned).await.expect("stat pinned");
    assert_eq!(metadata.size, Some(contents.len() as u64));
    let mut full = adapter.read(&pinned, None).await.expect("read pinned");
    let mut ranged = adapter
        .read(
            &pinned,
            Some(iris_core_domain::types::progress::ByteRange {
                offset: 123,
                length: Some(4096),
            }),
        )
        .await
        .expect("read pinned range");
    let mut bytes = Vec::new();
    let mut range_bytes = Vec::new();
    let (full_result, range_result) = tokio::join!(
        full.stream.read_to_end(&mut bytes),
        ranged.stream.read_to_end(&mut range_bytes),
    );
    full_result.expect("read pinned bytes");
    range_result.expect("read pinned range bytes");
    assert_eq!(bytes, contents);
    assert_eq!(range_bytes, contents[123..123 + 4096]);
    drop((full, ranged));

    // Delete removes only the pinned link by handle.
    adapter
        .delete_pinned_move_source(&pinned)
        .await
        .expect("delete pinned");
    assert!(
        fs::symlink_metadata(&path).is_err(),
        "pinned delete must remove the file"
    );
    // Release closes retained handles while the ref stays alive.
    adapter
        .release_move_source_pin(&pinned)
        .await
        .expect("release pinned");
    assert!(
        pin.is_fully_released(),
        "release must close file, chain and ancestors"
    );
}

#[tokio::test]
async fn adapter_pin_release_unblocks_rename_while_pin_alive() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::local_move_pin;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    require_temp_volume_is_ntfs(&tempfile::tempdir().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("file"), b"release-bytes").unwrap();
    let backend_id = BackendId("adapter-pin-release".to_string());
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    let file_id = super::stable_id::get_stable_id(&sub.join("file")).unwrap();
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id.clone())),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&sub.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "sub/file".to_string(),
    };
    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    let pin = local_move_pin(&pinned).expect("pin context").clone();
    // Reject stale selection metadata at pin time, before copy setup.
    let mut renamed = pinned.clone();
    renamed.display_path = "sub/other".into();
    assert!(adapter.pin_move_source(&renamed).await.is_err());
    let other_root = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id);
    assert!(other_root.pin_move_source(&pinned).await.is_err());
    let mut lossy = pinned.clone();
    lossy.local_path_is_lossy = true;
    assert!(adapter.pin_move_source(&lossy).await.is_err());
    let repinned = adapter.pin_move_source(&pinned).await.expect("re-pin");
    assert!(std::sync::Arc::ptr_eq(
        &pin,
        local_move_pin(&repinned).unwrap()
    ));
    assert!(!pin.is_fully_released());
    assert_eq!(pin.chain_len(), 2, "root + intermediate are retained");
    assert!(
        pin.ancestor_len() > 0,
        "ancestors above the configured root must be retained"
    );
    assert!(!pin.is_ancestors_released());
    assert!(fs::rename(&sub, root.join("sub-moved")).is_err());
    adapter.release_move_source_pin(&pinned).await.unwrap();
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert!(pin.is_fully_released());
    assert_eq!(pin.chain_len(), 0);
    assert_eq!(pin.ancestor_len(), 0);
    assert!(pin.is_ancestors_released());
    assert!(adapter.read(&pinned, None).await.is_err());
    // Both root and intermediate names can move after release while the
    // ObjectRef/Arc remains alive.
    let moved_root = temp.path().join("moved-root");
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("sub").join("file")).unwrap(),
        b"release-bytes"
    );
    fs::rename(&moved_root, &root).unwrap();
    fs::rename(&sub, root.join("sub-moved")).unwrap();
    assert_eq!(
        fs::read(root.join("sub-moved").join("file")).unwrap(),
        b"release-bytes"
    );
    fs::rename(root.join("sub-moved"), &sub).unwrap();
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"release-bytes");
    drop(pin);
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"release-bytes");
}

#[test]
fn production_pin_rejects_intermediate_symlink_and_releases_chain() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("outside");
    let moved_root = temp.path().join("moved-root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(root.join("file"), b"inside").unwrap();
    fs::write(target.join("child"), b"outside root").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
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
    // Production component-wise pin must reject traversal through the
    // intermediate symlink (final-path remainder mismatch or reparse check).
    assert!(prod::pin_ntfs_regular_file(
        &root,
        Path::new("link/child"),
        &expected,
        Some(&trusted_root)
    )
    .is_err());
    // Failure releases every retained handle, including the root: a root
    // rename succeeds after the failed pin.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("link").join("child")).unwrap(),
        b"outside root"
    );
    assert_eq!(fs::read(moved_root.join("file")).unwrap(), b"inside");
    fs::rename(&moved_root, &root).unwrap();
}

fn try_production_move_pin(
    path: &Path,
) -> Result<
    std::sync::Arc<super::move_pin::LocalMoveSourcePin>,
    iris_core_domain::types::error::BackendError,
> {
    let root = path.parent().unwrap();
    let expected = super::stable_id::get_stable_id(path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        root,
        Path::new(path.file_name().unwrap()),
        &expected,
        Some(&trusted_root),
    )?;
    // Build the production pin struct so deletion goes through the pinned path.
    // The key is the directory entry; the native identity is the pin's stable id.
    let key = iris_core_domain::types::object::ObjectKey {
        backend_id: iris_core_domain::types::object::BackendId("test".to_string()),
        stable_id: iris_core_domain::types::object::StableId(
            iris_platform_integration::staging::encode_path(path),
        ),
    };
    Ok(prod::create_pin(key, expected, ancestors, chain, file_pin))
}

#[test]
fn production_pin_refuses_named_streams_at_acquisition_and_deletion() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("source");
    let stream = temp.path().join("source:extra");
    fs::write(&path, b"primary").unwrap();
    fs::write(&stream, b"existing").unwrap();
    assert!(try_production_move_pin(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"primary");
    assert_eq!(fs::read(&stream).unwrap(), b"existing");

    fs::remove_file(&stream).unwrap();
    let pin = try_production_move_pin(&path).expect("retry after removing named stream");
    let late = fs::write(&stream, b"late");
    println!("named stream write while pinned: {late:?}");
    if late.is_ok() {
        assert!(prod::mark_pinned_for_deletion(&pin).is_err());
        assert!(!pin.is_released());
    }
    drop(pin);
    assert_eq!(fs::read(&path).unwrap(), b"primary");
    match late {
        Ok(()) => assert_eq!(fs::read(&stream).unwrap(), b"late"),
        Err(error) => assert_mutation_denied("create named stream", error),
    }
}

#[test]
fn production_pin_late_hardlink_preserved_by_posix_pinned_deletion() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("original");
    let alias = root.join("late-alias");
    fs::write(&path, b"linked").unwrap();
    let pin = try_production_move_pin(&path).unwrap();
    assert_eq!(pin.chain_len(), 1, "single-level chain");
    assert!(
        !pin.is_ancestors_released(),
        "ancestors above the root must be retained"
    );
    // Late hard link after pinning is allowed on some builds; POSIX deletion
    // must then remove only the pinned link.
    fs::hard_link(&path, &alias).unwrap();
    prod::mark_pinned_for_deletion(&pin).unwrap();
    assert!(
        !path.try_exists().unwrap(),
        "the pinned link should be removed"
    );
    assert_eq!(
        fs::read(&alias).unwrap(),
        b"linked",
        "the concurrently created hard link must remain intact"
    );
    // Pin is released and the chain still drops cleanly.
    assert!(pin.is_released());
    assert!(
        !pin.is_ancestors_released(),
        "ancestors stay retained until the pin drops"
    );
    assert!(!pin.is_fully_released());
    drop(pin);
    fs::remove_file(&alias).unwrap();
}

#[test]
fn production_pin_positional_reads_have_independent_offsets() {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::windows::fs::FileExt;
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("offsets.bin");
    let bytes: Vec<u8> = (0u8..=255).cycle().take(2048).collect();
    fs::write(&path, &bytes).unwrap();
    let expected = super::stable_id::get_stable_id(&path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (_ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        root,
        Path::new("offsets.bin"),
        &expected,
        Some(&trusted_root),
    )
    .unwrap();
    // Full read with exact bytes/length.
    let read_cursor_lock = std::sync::Arc::new(std::sync::Mutex::new(()));
    let dup = file_pin.try_clone().unwrap();
    let mut full = super::move_pin::PinnedPositionalReader::new(
        dup,
        0,
        bytes.len() as u64,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut full_bytes = Vec::new();
    full.read_to_end(&mut full_bytes).unwrap();
    assert_eq!(full_bytes, bytes);
    // Range read with exact bytes/length.
    let dup = file_pin.try_clone().unwrap();
    let mut ranged = super::move_pin::PinnedPositionalReader::new(
        dup,
        100,
        50,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut part = Vec::new();
    ranged.read_to_end(&mut part).unwrap();
    assert_eq!(part, bytes[100..150]);
    // Cloned handles share Windows' cursor; a shared lock preserves independent offsets.
    let a_clone = file_pin.try_clone().unwrap();
    let b_clone = file_pin.try_clone().unwrap();
    let mut a = super::move_pin::PinnedPositionalReader::new(
        a_clone,
        0,
        16,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut b = super::move_pin::PinnedPositionalReader::new(
        b_clone,
        16,
        16,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut a_bytes = Vec::new();
    let mut b_bytes = Vec::new();
    a.read_to_end(&mut a_bytes).unwrap();
    b.read_to_end(&mut b_bytes).unwrap();
    assert_eq!(a_bytes, bytes[..16]);
    assert_eq!(b_bytes, bytes[16..32]);
    // Interleaved reads advance independently.
    let c_clone = file_pin.try_clone().unwrap();
    let d_clone = file_pin.try_clone().unwrap();
    let mut c = super::move_pin::PinnedPositionalReader::new(
        c_clone,
        0,
        8,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut d = super::move_pin::PinnedPositionalReader::new(d_clone, 8, 8, read_cursor_lock);
    let mut buf_c = [0u8; 3];
    let mut buf_d = [0u8; 3];
    c.read_exact(&mut buf_c).unwrap();
    d.read_exact(&mut buf_d).unwrap();
    assert_eq!(&buf_c, &bytes[..3]);
    assert_eq!(&buf_d, &bytes[8..11]);
    // Windows seek_read moves the shared cursor visible through cloned handles.
    let mut cursor_probe = file_pin.try_clone().unwrap();
    cursor_probe.seek(SeekFrom::Start(10)).unwrap();
    let mut direct = [0u8; 4];
    file_pin.seek_read(&mut direct, 2).unwrap();
    assert_eq!(&direct, &bytes[2..6]);
    let mut cursor_buf = [0u8; 1];
    cursor_probe.read_exact(&mut cursor_buf).unwrap();
    assert_eq!(&cursor_buf, &bytes[6..7]);
    drop(file_pin);
    drop(chain);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn production_pin_root_replacement_is_blocked_while_held() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let moved_root = temp.path().join("moved-root");

    let (ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1, "file directly under root retains only root");
    // The retained root handle blocks its own rename for the pin lifetime.
    assert_mutation_denied(
        "rename pinned root",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");
    drop(file_pin);
    drop(chain);
    drop(ancestors);
    // After cleanup the namespace is usable again.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(fs::read(moved_root.join("file")).unwrap(), b"original");
    fs::rename(&moved_root, &root).unwrap();
}

#[test]
fn production_pin_same_handle_deletion_preserves_path_replacement() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("original");
    fs::write(&path, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();

    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(root, Path::new("original"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1);
    // Writers, rename and unlink are blocked while pinned.
    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&path, root.join("moved")).unwrap_err(),
    );
    assert_mutation_denied("unlink pinned file", fs::remove_file(&path).unwrap_err());
    // Simulate a verified copy, then delete only the pinned revision by handle
    // with link-specific POSIX disposition.
    prod::mark_for_posix_deletion(&file_pin).unwrap();
    drop((file_pin, chain, _ancestors));
    assert!(!path.try_exists().unwrap());
    // The freed name is reusable and independent of the deleted revision.
    fs::write(&path, b"replacement").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[test]
fn production_pin_unsupported_volume_and_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let probe = pin(temp.path()).expect("open temp fixture");
    let name = volume_filesystem_name(&probe).expect("volume name");
    // The gate is active: NTFS passes, everything else is refused.
    assert!(is_ntfs_filesystem_name(&name));
    assert!(!is_ntfs_filesystem_name("FAT32"));
    prod::require_ntfs_volume(&probe).expect("NTFS fixture must pass");
    drop(probe);

    // Dropped pins release their shares: a rename blocked while held succeeds
    // after the handles close (success, error and cancellation paths).
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let moved_root = temp.path().join("moved-root");
    {
        let (_ancestors, _chain, _file_pin) =
            prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
                .unwrap();
        assert_mutation_denied(
            "rename pinned root",
            fs::rename(&root, &moved_root).unwrap_err(),
        );
        // Early drop: both handles close here.
    }
    fs::rename(&root, &moved_root).unwrap();
    assert!(moved_root.join("file").try_exists().unwrap());
}

// ---------------------------------------------------------------------------
// Adapter lifecycle over the production pin (capabilities stay disabled).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn adapter_pin_lifecycle_serves_reads_and_blocks_mutations() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::local_move_pin;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::options::{
        ConflictResolution, CopyOptions, DeleteMode, MoveOptions,
    };

    require_temp_volume_is_ntfs(&tempfile::tempdir().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root_probe = pin(temp.path()).expect("probe volume");
    if volume_filesystem_name(&root_probe).unwrap() != "NTFS" {
        println!("adapter pin lifecycle requires NTFS; skipping");
        return;
    }
    drop(root_probe);

    let backend_id = BackendId("adapter-pin".to_string());
    let adapter = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id.clone());
    let name = "source.txt";
    fs::write(temp.path().join(name), b"pinned-bytes").unwrap();
    let native = super::stable_id::get_stable_id(&temp.path().join(name)).unwrap();
    let path_key = StableId(iris_platform_integration::staging::encode_path(
        &temp.path().join(name),
    ));
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(native.clone())),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: path_key.clone(),
        },
        parent_stable_id: None,
        display_path: name.to_string(),
    };

    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    assert!(local_move_pin(&pinned).is_some());
    // The listed ref keeps a path-encoded entry key and leaves native
    // context absent; the pin source above supplies its identity explicitly.
    let listed = adapter
        .list_names(
            &iris_core_domain::types::object::ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: iris_core_domain::types::object::ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: super::stable_id::get_stable_id(temp.path()).unwrap(),
                },
                parent_stable_id: None,
                display_path: String::new(),
            },
            None,
        )
        .await
        .unwrap();
    let listed_source = listed
        .entries
        .iter()
        .find(|e| e.name().name == name)
        .expect("listed source")
        .name()
        .object_ref
        .clone();
    assert_eq!(
        listed_source.key.stable_id, path_key,
        "Windows list must use the path-encoded entry key"
    );
    assert!(
        super::move_pin::native_file_id(&listed_source).is_none(),
        "Windows list must leave native context absent in the name-only fast path"
    );
    // Stat/metadata/reads address the pinned handle.
    let stat = adapter.stat(&pinned).await.unwrap();
    assert_eq!(stat.size, Some(b"pinned-bytes".len() as u64));
    let metadata = adapter
        .get_metadata(
            &pinned,
            iris_core_domain::types::metadata::MetadataLevel::L1,
        )
        .await
        .unwrap();
    assert_eq!(metadata.size, Some(b"pinned-bytes".len() as u64));
    assert_eq!(adapter.get_stable_id(&pinned).await.unwrap(), native);
    // Full, range, sequential and concurrent streams are consumed with exact
    // bytes/lengths; positional reads give each stream an independent offset.
    {
        use tokio::io::AsyncReadExt;
        let mut full = adapter.read(&pinned, None).await.unwrap();
        assert_eq!(full.content_length, Some(b"pinned-bytes".len() as u64));
        assert!(full.content_range.is_none());
        let mut full_bytes = Vec::new();
        full.stream.read_to_end(&mut full_bytes).await.unwrap();
        assert_eq!(full_bytes, b"pinned-bytes");
        assert_eq!(full_bytes.len() as u64, full.content_length.unwrap());
    }
    {
        use tokio::io::AsyncReadExt;
        let mut ranged = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 1,
                    length: Some(2),
                }),
            )
            .await
            .unwrap();
        assert_eq!(ranged.content_length, Some(2));
        let content_range = ranged.content_range.as_ref().expect("reported range");
        assert_eq!(content_range.offset, 1);
        assert_eq!(content_range.length, Some(2));
        let mut range_bytes = Vec::new();
        ranged.stream.read_to_end(&mut range_bytes).await.unwrap();
        assert_eq!(range_bytes, b"inned-bytes"[..2]);
        assert_eq!(range_bytes.len() as u64, 2);
    }
    {
        use tokio::io::AsyncReadExt;
        // The same pin shares a cursor, but its lock preserves independent offsets.
        let mut first = adapter.read(&pinned, None).await.unwrap();
        let mut second = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 7,
                    length: Some(5),
                }),
            )
            .await
            .unwrap();
        let mut a = Vec::new();
        let mut b = Vec::new();
        first.stream.read_to_end(&mut a).await.unwrap();
        second.stream.read_to_end(&mut b).await.unwrap();
        assert_eq!(a, b"pinned-bytes");
        assert_eq!(b, b"bytes");
    }
    {
        use tokio::io::AsyncReadExt;
        // Concurrent streams have independent offsets.
        let mut left = adapter.read(&pinned, None).await.unwrap();
        let mut right = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 0,
                    length: Some(6),
                }),
            )
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            async {
                let mut v = Vec::new();
                left.stream.read_to_end(&mut v).await.unwrap();
                v
            },
            async {
                let mut v = Vec::new();
                right.stream.read_to_end(&mut v).await.unwrap();
                v
            }
        );
        assert_eq!(a, b"pinned-bytes");
        assert_eq!(b, b"pinned");
    }

    // Mutable path operations on the pin fail closed.
    assert!(adapter
        .delete(&pinned, DeleteMode::Permanent)
        .await
        .is_err());
    assert!(adapter
        .write_object(&pinned, b"x".to_vec(), ConflictResolution::Overwrite)
        .await
        .is_err());
    let dst = ObjectRef {
        display_path: "dst.txt".to_string(),
        ..source.clone()
    };
    assert!(adapter
        .copy(
            &pinned,
            &dst,
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            }
        )
        .await
        .is_err());
    assert!(adapter
        .move_object(
            &pinned,
            &dst,
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            }
        )
        .await
        .is_err());
    assert!(adapter
        .set_mtime(&pinned, std::time::SystemTime::now())
        .await
        .is_err());

    // Release is idempotent; the live name is untouched.
    adapter.release_move_source_pin(&pinned).await.unwrap();
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert_eq!(fs::read(temp.path().join(name)).unwrap(), b"pinned-bytes");

    // Re-pin and delete only the pinned link after verification. POSIX
    // disposition removes the pinned link while a late hard link stays intact.
    let repinned = adapter.pin_move_source(&source).await.expect("re-pin");
    let alias = temp.path().join("late-alias");
    let hardlink_allowed = fs::hard_link(temp.path().join(name), &alias).is_ok();
    if hardlink_allowed {
        adapter
            .delete_pinned_move_source(&repinned)
            .await
            .expect("POSIX deletion removes only the pinned link");
        assert!(
            !temp.path().join(name).try_exists().unwrap(),
            "the pinned link should be removed"
        );
        assert_eq!(
            fs::read(&alias).unwrap(),
            b"pinned-bytes",
            "the concurrently created hard link must remain intact"
        );
        fs::remove_file(&alias).unwrap();
    } else {
        println!("late hard link creation was denied while pinned");
        adapter.delete_pinned_move_source(&repinned).await.unwrap();
        assert!(!temp.path().join(name).try_exists().unwrap());
    }
    // Capabilities remain disabled: no cross-backend Move is claimed.
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);
}

#[tokio::test]
async fn adapter_pin_rejects_traversal_directories_and_wrong_backend() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let temp = tempfile::tempdir().unwrap();
    let root_probe = pin(temp.path()).expect("probe volume");
    if volume_filesystem_name(&root_probe).unwrap() != "NTFS" {
        println!("adapter pin rejection requires NTFS; skipping");
        return;
    }
    drop(root_probe);

    let backend_id = BackendId("adapter-pin-reject".to_string());
    let adapter = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id.clone());
    fs::write(temp.path().join("file"), b"data").unwrap();
    fs::create_dir(temp.path().join("dir")).unwrap();
    let file_id = super::stable_id::get_stable_id(&temp.path().join("file")).unwrap();
    let dir_id = super::stable_id::get_stable_id(&temp.path().join("dir")).unwrap();
    let mk = |display: &str, stable: StableId| ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: stable,
        },
        parent_stable_id: None,
        display_path: display.to_string(),
    };
    // Traversal never reaches the handle.
    assert!(adapter
        .pin_move_source(&mk("../outside", file_id.clone()))
        .await
        .is_err());
    // Directories are not regular-file sources.
    assert!(adapter.pin_move_source(&mk("dir", dir_id)).await.is_err());
    // Wrong backend and lossy refs fail closed.
    let mut foreign = mk("file", file_id.clone());
    foreign.key.backend_id = BackendId("other".to_string());
    assert!(adapter.pin_move_source(&foreign).await.is_err());
    let mut lossy = mk("file", file_id);
    lossy.local_path_is_lossy = true;
    assert!(adapter.pin_move_source(&lossy).await.is_err());
    assert!(!adapter.capabilities().can_pin_move_source);
}

#[tokio::test]
async fn adapter_pin_drop_releases_handles_without_explicit_release() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let root = parent.join("root");
    let mid = root.join("mid");
    fs::create_dir_all(&mid).unwrap();
    let file = mid.join("file.txt");
    fs::write(&file, b"drop-cleanup").unwrap();

    let backend_id = BackendId("adapter-pin-drop-cleanup".to_string());
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    let native = super::stable_id::get_stable_id(&file).unwrap();
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(native)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&file),
            ),
        },
        parent_stable_id: None,
        display_path: "mid/file.txt".to_string(),
    };

    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    let file_moved = mid.join("file-moved.txt");
    let mid_moved = root.join("mid-moved");
    let moved_root = parent.join("moved-root");
    let parent_moved = temp.path().join("parent-moved");

    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&file, &file_moved).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned intermediate directory",
        fs::rename(&mid, &mid_moved).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned root",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned ancestor",
        fs::rename(&parent, &parent_moved).unwrap_err(),
    );
    assert!(!file_moved.try_exists().unwrap());
    assert!(!mid_moved.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!parent_moved.try_exists().unwrap());
    assert_eq!(fs::read(&file).unwrap(), b"drop-cleanup");

    // RAII cleanup: drop the pinned ref without an explicit release call.
    drop(pinned);

    fs::rename(&file, &file_moved).unwrap();
    assert_eq!(fs::read(&file_moved).unwrap(), b"drop-cleanup");
    fs::rename(&file_moved, &file).unwrap();

    fs::rename(&mid, &mid_moved).unwrap();
    assert!(mid_moved.join("file.txt").try_exists().unwrap());
    fs::rename(&mid_moved, &mid).unwrap();

    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("mid/file.txt")).unwrap(),
        b"drop-cleanup"
    );
    fs::rename(&moved_root, &root).unwrap();

    fs::rename(&parent, &parent_moved).unwrap();
    assert_eq!(
        fs::read(parent_moved.join("root/mid/file.txt")).unwrap(),
        b"drop-cleanup"
    );
    fs::rename(&parent_moved, &parent).unwrap();

    assert_eq!(fs::read(&file).unwrap(), b"drop-cleanup");
    assert!(!file_moved.try_exists().unwrap());
    assert!(!mid_moved.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!parent_moved.try_exists().unwrap());
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);
}

#[test]
fn destination_reservation_holds_only_physical_ancestry_until_drop() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::types::object::BackendId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let ancestor = temp.path().join("ancestor");
    let root = ancestor.join("root");
    let parent = root.join("Parent");
    fs::create_dir_all(&parent).unwrap();
    let adapter = LocalFsAdapter::new(root.clone(), BackendId("destination".into()));
    let held = adapter
        .reserve_move_destination(Path::new("Parent/new.txt"))
        .unwrap();
    let physical = prod::final_path_by_handle(&prod::pin_directory(&parent).unwrap()).unwrap();
    assert!(physical.starts_with(r"\\?\Volume{"));
    assert_eq!(
        held.physical_path().as_os_str(),
        Path::new(&physical).join("new.txt").as_os_str()
    );
    let (_, dst) = held.relay_target();
    assert_eq!(dst.display_path, "new.txt");
    assert_eq!(dst.key.backend_id, BackendId("destination".into()));
    assert_eq!(
        dst.key.stable_id.0,
        iris_platform_integration::staging::encode_path(held.physical_path())
    );
    assert!(fs::read_dir(&parent).unwrap().next().is_none());
    for dir in [&ancestor, &root, &parent] {
        assert_mutation_denied(
            "rename reserved destination ancestor",
            fs::rename(dir, dir.with_extension("moved")).unwrap_err(),
        );
    }
    drop(held);
    for dir in [&parent, &root, &ancestor] {
        fs::rename(dir, dir.with_extension("moved")).unwrap();
    }
}

#[test]
fn destination_reservation_rejects_untrusted_roots_and_invalid_paths() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::types::object::BackendId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let id = BackendId("destination".into());
    let missing = LocalFsAdapter::new(root.clone(), id.clone());
    fs::create_dir(&root).unwrap();
    let leaf = Path::new("new");
    assert!(missing.reserve_move_destination(leaf).is_err());
    assert!(LocalFsAdapter::nfs_mount(root.clone(), id.clone())
        .reserve_move_destination(leaf)
        .is_err());
    let adapter = LocalFsAdapter::new(root.clone(), id);
    fs::create_dir(temp.path().join("outside")).unwrap();
    create_junction(&temp, r"root\alias", "outside").unwrap();
    for invalid in [
        "",
        "..",
        "../new",
        r"C:\new",
        "new:stream",
        "new/",
        "new\\",
        "new/.",
        "new.",
        "new ",
        "*",
        "alias/new",
        "missing/new",
    ] {
        assert!(
            adapter
                .reserve_move_destination(Path::new(invalid))
                .is_err(),
            "accepted {invalid:?}"
        );
    }
    fs::remove_dir(root.join("alias")).unwrap();
    fs::rename(&root, temp.path().join("original")).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(adapter.reserve_move_destination(leaf).is_err());
}

#[test]
fn recovery_sibling_discard_removes_the_empty_created_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-empty";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    assert!(directory.is_dir());
    assert!(prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected).unwrap());
    assert!(!directory.try_exists().unwrap());
}

#[test]
fn recovery_sibling_discard_preserves_a_substituted_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-substituted";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    fs::remove_dir(&directory).unwrap();
    fs::create_dir(&directory).unwrap();
    let result = prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected);
    assert!(result.is_err());
    assert!(directory.is_dir());
}

#[test]
fn recovery_sibling_discard_preserves_a_nonempty_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-nonempty";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    fs::write(directory.join("keep.txt"), b"keep").unwrap();
    assert!(!prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected).unwrap());
    assert_eq!(
        fs::read(directory.join("keep.txt")).unwrap(),
        b"keep".to_vec()
    );
}

#[test]
fn recovery_discard_removes_the_pinned_file_but_keeps_the_sibling() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let discarded =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id)
            .unwrap();
    let proof = match discarded {
        prod::RecoveryDiscard::Discarded(proof) => proof,
        prod::RecoveryDiscard::Absent => panic!("expected the retained file to be discarded"),
    };
    drop(proof);
    assert!(!retained.try_exists().unwrap());
    assert_eq!(fs::read(&other).unwrap(), b"other");
    assert!(temp.path().is_dir());
}

#[test]
fn recovery_discard_reports_absent_for_a_missing_leaf() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "missing.bin";
    let missing = temp.path().join(leaf);
    fs::write(&missing, b"retained").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&missing).unwrap();
    fs::remove_file(&missing).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let discarded =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id)
            .unwrap();
    assert!(matches!(discarded, prod::RecoveryDiscard::Absent));
    assert!(!missing.try_exists().unwrap());
    assert!(temp.path().is_dir());
}

#[test]
fn recovery_discard_rejects_a_missing_parent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let sibling = temp.path().join("sibling");
    fs::create_dir(&sibling).unwrap();
    let leaf = "retained.bin";
    let retained = sibling.join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let parent_id = super::stable_id::get_stable_id(&sibling).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let missing_parent = Path::new(&physical).join("sibling");
    fs::remove_dir_all(&sibling).unwrap();
    // The parent chain was never verified: a missing parent is an error,
    // never `Absent`.
    let result =
        prod::discard_recovery_file(&missing_parent, Path::new(leaf), &parent_id, &file_id);
    assert!(matches!(result, Err(_)));
    assert!(!sibling.try_exists().unwrap());
}

#[test]
fn recovery_discard_rejects_a_replaced_parent_identity() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    // The path names the real parent but binds a different directory's
    // identity: the parent verification must fail before the leaf is read.
    let wrong_parent_id = super::stable_id::get_stable_id(&other).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let result = prod::discard_recovery_file(
        Path::new(&physical),
        Path::new(leaf),
        &wrong_parent_id,
        &file_id,
    );
    assert!(matches!(result, Err(_)));
    assert_eq!(fs::read(&retained).unwrap(), b"retained");
}

#[test]
fn recovery_discard_preserves_a_substituted_file() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    fs::remove_file(&retained).unwrap();
    fs::write(&retained, b"substitute").unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let result =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id);
    assert!(result.is_err());
    assert_eq!(fs::read(&retained).unwrap(), b"substitute");
    assert_eq!(fs::read(&other).unwrap(), b"other");
}

#[test]
fn recovery_discard_seam_race_is_an_error_not_absent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // The parent holds the retained leaf plus an unrelated sibling directory.
    // The seam renames that sibling (proving the seam ran inside the single
    // walk after ancestors + root were retained) and substitutes the leaf
    // identity after the parent chain was verified in that same walk.
    let sibling = temp.path().join("sibling");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("keep.txt"), b"keep").unwrap();
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();

    let seam_sibling = sibling.clone();
    let seam_sibling_moved = temp.path().join("sibling-moved");
    let seam_sibling_moved_check = seam_sibling_moved.clone();
    let seam_keep_moved = seam_sibling_moved.join("keep.txt");
    let seam_retained = retained.clone();
    let seam_moved = temp.path().join("retained-moved.bin");
    let seam_moved_check = seam_moved.clone();
    let seam = || {
        // Unrelated children are never retained, so this rename must succeed
        // while the parent itself stays retained. It proves the seam ran
        // after ancestors + root were verified in the single walk.
        fs::rename(&seam_sibling, &seam_sibling_moved).unwrap();
        // Move the original aside so its survival is observable, then plant a
        // substitute identity at the recorded leaf path. The staged core must
        // fail closed on the identity mismatch (Err), never report the leaf
        // as absent.
        fs::rename(&seam_retained, &seam_moved).unwrap();
        fs::write(&seam_retained, b"substitute").unwrap();
    };

    let result = prod::discard_recovery_file_with_seam(
        Path::new(&physical),
        Path::new(leaf),
        &parent_id,
        &file_id,
        Some(&seam as &dyn Fn()),
    );
    // A parent-walk vs leaf-absence confusion would surface as `Absent` and
    // drop the journal without ever verifying the capture; the single-walk
    // core must fail closed instead.
    assert!(
        matches!(result, Err(_)),
        "seam race must be an error, never Absent or Discarded"
    );
    // The seam ran: the sibling directory moved with its child intact.
    assert!(!seam_sibling.try_exists().unwrap());
    assert!(seam_sibling_moved_check.is_dir());
    assert_eq!(fs::read(&seam_keep_moved).unwrap(), b"keep");
    // The moved original survives untouched; the substitute is preserved.
    assert_eq!(fs::read(&seam_moved_check).unwrap(), b"retained");
    assert_eq!(fs::read(&retained).unwrap(), b"substitute");
    assert_eq!(fs::read(&other).unwrap(), b"other");
    assert!(temp.path().is_dir());
}

#[test]
fn staged_capture_parent_walk_not_found_is_failed_not_absent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // Root holds one intermediate directory with the retained leaf. The seam
    // removes that intermediate after ancestors + root are retained but before
    // `sub` is opened, so the parent walk itself reports `NotFound`.
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file.txt");
    fs::write(&file, b"pinned").unwrap();
    let root_id = super::stable_id::get_stable_id(&root).unwrap();
    let file_id = super::stable_id::get_stable_id(&file).unwrap();
    let parent = prod::pin_directory(&root).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    drop(parent);

    let seam_file = file.clone();
    let seam_sub = sub.clone();
    let seam = || {
        // `sub` is not yet held at seam time, so removing the leaf and its
        // parent succeeds deterministically while the retained root stays held.
        fs::remove_file(&seam_file).unwrap();
        fs::remove_dir(&seam_sub).unwrap();
    };
    let outcome = prod::pin_ntfs_regular_file_capture_staged(
        Path::new(&physical),
        Path::new("sub/file.txt"),
        prod::PinPurpose::Recovery(&file_id),
        Some(&root_id),
        Some(&seam as &dyn Fn()),
    );
    // The seam ran: the intermediate is gone.
    assert!(!seam_sub.try_exists().unwrap());
    // A parent-walk `NotFound` is a failure, never leaf absence. Mapping it to
    // `LeafAbsent` would drop the journal without ever verifying the capture.
    match outcome {
        prod::CaptureOutcome::Failed(_) => {}
        prod::CaptureOutcome::LeafAbsent => {
            panic!("parent-walk NotFound must be Failed, never LeafAbsent")
        }
        prod::CaptureOutcome::Pinned(..) => {
            panic!("pin must fail after the seam removed the parent walk target")
        }
    }

    // Control: the same capture on a restored layout pins successfully,
    // proving the fixture itself is valid.
    fs::create_dir(&sub).unwrap();
    fs::write(&file, b"pinned").unwrap();
    let control_file_id = super::stable_id::get_stable_id(&file).unwrap();
    let control = prod::pin_ntfs_regular_file_capture_staged(
        Path::new(&physical),
        Path::new("sub/file.txt"),
        prod::PinPurpose::Recovery(&control_file_id),
        Some(&root_id),
        None,
    );
    assert!(
        matches!(control, prod::CaptureOutcome::Pinned(..)),
        "intact layout must pin"
    );
}
