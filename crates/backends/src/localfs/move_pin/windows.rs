//! Windows NTFS move-source pin implementation; the parent module documents the lifecycle.

use super::*;
use crate::localfs::adapter::LocalFsAdapter;
use iris_core_domain::types::object::BackendId;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle};
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx,
    FileStandardInfo, FileStreamInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_INFO_BY_HANDLE_CLASS, FILE_NAME_NORMALIZED, FILE_SHARE_MODE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
};

pub fn open_for_disposition(path: &Path, sharing: FILE_SHARE_MODE) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub fn pin_file(path: &Path) -> io::Result<File> {
    open_for_disposition(path, FILE_SHARE_READ)
}

/// Retain a directory without requesting DELETE permission. Sharing read
/// and write permits unrelated child creation while omitting
/// FILE_SHARE_DELETE so the directory itself cannot be renamed/replaced
/// until the handle closes.
pub fn pin_directory(path: &Path) -> io::Result<File> {
    hold_directory(path, GENERIC_READ)
}

fn hold_directory(path: &Path, access: u32) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

trait FileInformationRecord {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS;
}

// FILE_STREAM_INFO with inline UTF-16 storage for exactly ::$DATA.
// A larger result must fail the query or report another entry.
#[repr(C, align(8))]
#[derive(Default)]
struct StreamInfo {
    next_offset: u32,
    name_bytes: u32,
    stream_size: i64,
    allocation_size: i64,
    name: [u16; 7],
}

impl FileInformationRecord for StreamInfo {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileStreamInfo;
}

fn require_unnamed_stream_only(handle: &File) -> io::Result<()> {
    let info = file_information::<StreamInfo>(handle)?;
    if info.next_offset != 0
        || info.name_bytes as usize != std::mem::size_of_val(&info.name)
        || info.name != (*b"::$DATA").map(u16::from)
    {
        return Err(io::Error::other(
            "move source requires only the unnamed data stream",
        ));
    }
    Ok(())
}

impl FileInformationRecord for FILE_BASIC_INFO {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileBasicInfo;
}

impl FileInformationRecord for FILE_STANDARD_INFO {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileStandardInfo;
}

impl FileInformationRecord for FILE_ATTRIBUTE_TAG_INFO {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileAttributeTagInfo;
}

impl FileInformationRecord for FILE_DISPOSITION_INFO {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileDispositionInfo as FILE_INFO_BY_HANDLE_CLASS;
}

impl FileInformationRecord for FILE_DISPOSITION_INFO_EX {
    const CLASS: FILE_INFO_BY_HANDLE_CLASS = FileDispositionInfoEx as FILE_INFO_BY_HANDLE_CLASS;
}

fn file_information<T: FileInformationRecord + Default>(handle: &File) -> io::Result<T> {
    let mut info = T::default();
    // SAFETY: `handle` owns a live handle; `FileInformationRecord` ties
    // this record's initialized layout to the matching Windows class.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            T::CLASS,
            (&raw mut info).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub fn file_link_count(handle: &File) -> io::Result<u32> {
    Ok(file_information::<FILE_STANDARD_INFO>(handle)?.NumberOfLinks)
}

pub fn file_attribute_tag(handle: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    file_information(handle)
}

pub fn require_single_link(links: u32) -> io::Result<()> {
    if links != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("refusing a file with {links} links"),
        ));
    }
    Ok(())
}

pub fn require_plain_directory(handle: &File) -> io::Result<()> {
    let tag = file_attribute_tag(handle)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "directory component is a reparse point",
        ));
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "directory component is not a directory",
        ));
    }
    Ok(())
}

pub fn require_plain_regular_file(handle: &File) -> io::Result<()> {
    let tag = file_attribute_tag(handle)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "move source is a reparse point",
        ));
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "move source is a directory",
        ));
    }
    Ok(())
}

pub fn volume_filesystem_name(handle: &File) -> io::Result<String> {
    const FS_NAME_CAP: u32 = 64;
    let mut fs_name = [0u16; 64];
    // SAFETY: `handle` owns a live handle, the name buffer and length match.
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
    String::from_utf16(&fs_name[..len]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("volume filesystem name is not valid UTF-16: {error}"),
        )
    })
}

pub fn require_ntfs_volume(handle: &File) -> io::Result<()> {
    let name = volume_filesystem_name(handle)?;
    if !super::is_ntfs_filesystem_name(&name) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("move source volume '{name}' is not NTFS"),
        ));
    }
    Ok(())
}

pub fn final_path_by_handle(handle: &File) -> io::Result<String> {
    // Shares have no volume GUID path, even when mapped to a drive letter.
    // Require this namespace on both calls, without a DOS fallback.
    let path = normalized_path(handle, VOLUME_NAME_GUID)?;
    volume_guid_root(&path)?;
    Ok(path)
}

fn normalized_path(handle: &File, volume: u32) -> io::Result<String> {
    let flags = FILE_NAME_NORMALIZED | volume;
    // SAFETY: the first call queries with a null, zero-length buffer; the
    // second receives storage sized from that result plus a terminator.
    let (written, buf) = unsafe {
        let needed =
            GetFinalPathNameByHandleW(handle.as_raw_handle(), std::ptr::null_mut(), 0, flags);
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u16; needed as usize + 1];
        let written = GetFinalPathNameByHandleW(
            handle.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            flags,
        );
        (written, buf)
    };
    if written == 0 || written as usize >= buf.len() {
        return Err(io::Error::last_os_error());
    }
    let path = String::from_utf16(&buf[..written as usize]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("final handle path is not valid UTF-16: {error}"),
        )
    })?;
    Ok(path)
}

pub fn stable_id_string(handle: &File) -> io::Result<String> {
    super::super::stable_id::get_stable_id_from_handle_io(handle.as_handle()).map(|id| id.0)
}

fn volume_of_stable_id(stable: &str) -> Option<&str> {
    stable.split_once(':').map(|(volume, _)| volume)
}

fn map_pin_error(error: io::Error) -> BackendError {
    BackendError::Internal(Box::new(error))
}

pub(crate) enum PinPurpose<'a> {
    Move(Option<&'a StableId>),
    Recovery(&'a StableId),
}

fn pin_directory_info(path: &Path) -> io::Result<(File, String, String)> {
    let handle = pin_directory(path)?;
    require_plain_directory(&handle)?;
    require_ntfs_volume(&handle)?;
    let final_path = final_path_by_handle(&handle)?;
    let id = stable_id_string(&handle)?;
    Ok((handle, final_path, id))
}

fn rename_directory(path: &Path, expected: &StableId) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ADD_FILE;
    let directory = hold_directory(path, GENERIC_READ | FILE_ADD_FILE)?;
    if directory_identity(&directory, path)? != *expected {
        return Err(io::Error::other("rename directory changed"));
    }
    Ok(directory)
}

fn directory_identity(directory: &File, path: &Path) -> io::Result<StableId> {
    require_plain_directory(directory)?;
    require_ntfs_volume(directory)?;
    if Path::new(&final_path_by_handle(directory)?).as_os_str() != path.as_os_str() {
        return Err(io::Error::other("directory path changed"));
    }
    super::super::stable_id::get_stable_id_from_handle_io(directory.as_handle())
}

/// Existing recovery directory next to the pinned source. Never create or
/// remove it by path. Its parent must remain pinned by the caller.
pub struct RecoverySibling {
    directory: File,
    name: String,
    target: crate::common::WindowsRenameTarget,
}

fn verify_recovery_directory(directory: &File, newly_created: bool) -> io::Result<()> {
    crate::common::windows_security_operation(
        crate::common::WindowsSecurityOperation::VerifyRecoveryDirectory {
            handle: directory.as_handle(),
            newly_created,
        },
    )
}

/// A fresh unpredictable recovery name in the writer's `iris-<hex>`
/// layout, from the OS random source. Used for both the pre-created
/// private sibling leaf and the retained name recorded in the journal.
pub fn new_recovery_name() -> io::Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("randomness unavailable"))?;
    Ok(recovery_name(u128::from_le_bytes(bytes)))
}

impl RecoverySibling {
    /// Explicit setup only. Keep the original parent and its ancestry pinned
    /// throughout. Even on verification failure the folder is user-managed.
    pub fn create_directory(parent: &File, leaf: &str) -> io::Result<StableId> {
        require_plain_directory(parent)?;
        require_ntfs_volume(parent)?;
        let parent_id = stable_id_string(parent)?;
        let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
        let directory = crate::common::create_recovery_directory(parent.as_handle(), leaf)?;
        let id = directory_identity(&directory, &path)?;
        if id.0 == parent_id || volume_of_stable_id(&id.0) != volume_of_stable_id(&parent_id) {
            return Err(io::Error::other("unexpected recovery directory identity"));
        }
        verify_recovery_directory(&directory, true)?;
        Ok(id)
    }

    pub fn hold(parent: &File, leaf: &Path, expected: &StableId) -> io::Result<Self> {
        use crate::common::WindowsRenameTarget;
        WindowsRenameTarget::new(leaf.as_os_str())?;
        let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
        let directory = rename_directory(&path, expected)?;
        verify_recovery_directory(&directory, false)?;
        let name = new_recovery_name()?;
        let target = WindowsRenameTarget::new(name.as_ref())?;
        Ok(Self {
            directory,
            name,
            target,
        })
    }

    pub fn directory(&self) -> &File {
        &self.directory
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn rename_no_replace(self, source: &File) -> io::Result<()> {
        verify_recovery_directory(&self.directory, false)?;
        self.target
            .rename_no_replace(source.as_handle(), self.directory.as_handle())
    }

    /// Delete this exact app-created sibling if it is still empty.
    /// The directory is opened by identity with DELETE access and
    /// sharing that excludes DELETE, so it cannot be renamed or
    /// replaced while held. After the identity and emptiness checks,
    /// FileDispositionInfo marks that verified handle; deletion takes
    /// effect on close. A replacement directory at the same path is
    /// never touched. Returns false when the directory is not empty.
    pub fn discard_if_empty(parent: &File, leaf: &Path, expected: &StableId) -> io::Result<bool> {
        use crate::common::WindowsRenameTarget;
        WindowsRenameTarget::new(leaf.as_os_str())?;
        let path = Path::new(&final_path_by_handle(parent)?).join(leaf);
        let directory = open_for_disposition(&path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        if directory_identity(&directory, &path)? != *expected {
            return Err(io::Error::other("recovery directory changed"));
        }
        verify_recovery_directory(&directory, false)?;
        if std::fs::read_dir(&path)?.next().is_some() {
            return Ok(false);
        }
        mark_for_deletion(&directory)?;
        drop(directory);
        Ok(true)
    }
}

/// Reopen one recorded rename leaf under its absolute parent after restart.
/// Recovery preserves the entire file, including any late named streams.
pub fn hold_recovery_file(
    parent: &Path,
    leaf: &Path,
    parent_id: &StableId,
    file_id: &StableId,
) -> Result<RecoveryFileProof, BackendError> {
    // Validate the original spelling before Path components normalize it.
    if leaf.to_str().is_none() {
        return Err(map_pin_error(io::Error::other("invalid recovery leaf")));
    }
    crate::common::WindowsRenameTarget::new(leaf.as_os_str()).map_err(map_pin_error)?;
    let (ancestors, chain, file, _) = pin_ntfs_regular_file_capture_with_seam(
        parent,
        leaf,
        PinPurpose::Recovery(file_id),
        Some(parent_id),
        None,
    )?;
    Ok(RecoveryFileProof {
        _file: file,
        _chain: chain,
        _ancestors: ancestors,
    })
}

/// Outcome of an identity-bound discard of a retained Move original.
/// `Discarded` carries the marked proof: it doubles as the journal guard
/// during row removal, and the file disappears when the proof handles
/// close. `Absent` means the leaf open reported I/O `NotFound` after the
/// parent chain was verified in the same walk; it never covers a missing
/// or replaced parent, whose walk failure is always an error.
pub enum RecoveryDiscard {
    Discarded(RecoveryFileProof),
    Absent,
}

/// Delete the retained original by identity without touching the
/// destination. The leaf spelling is validated exactly like
/// [`hold_recovery_file`]. The parent chain (including its identity) and
/// the leaf open share a single walk via the staged capture core: `Absent`
/// means the leaf open itself reported I/O `NotFound` after the parent
/// chain was verified in that same walk. Any parent-walk failure —
/// including a parent or ancestor removed between two walks in the old
/// two-phase shape — is an error and never `Absent`. A substituted file
/// at the same leaf stays an error and is never reported as absent.
pub fn discard_recovery_file(
    parent: &Path,
    leaf: &Path,
    parent_id: &StableId,
    file_id: &StableId,
) -> Result<RecoveryDiscard, BackendError> {
    discard_recovery_file_with_seam(parent, leaf, parent_id, file_id, None)
}

/// Test seam over [`discard_recovery_file`]. `seam`, when present, runs
/// synchronously after ancestors + root are retained but before any
/// descendant opens, while ancestor share reservations are held.
/// Production uses `None`.
pub(crate) fn discard_recovery_file_with_seam(
    parent: &Path,
    leaf: &Path,
    parent_id: &StableId,
    file_id: &StableId,
    seam: Option<&dyn Fn()>,
) -> Result<RecoveryDiscard, BackendError> {
    // Validate the original spelling before Path components normalize it.
    if leaf.to_str().is_none() {
        return Err(map_pin_error(io::Error::other("invalid recovery leaf")));
    }
    crate::common::WindowsRenameTarget::new(leaf.as_os_str()).map_err(map_pin_error)?;
    // Single walk: the staged core distinguishes leaf-absence from any
    // parent-walk failure, so no preliminary `retain_parent` phase runs
    // here and nothing is verified twice.
    match pin_ntfs_regular_file_capture_staged(
        parent,
        leaf,
        PinPurpose::Recovery(file_id),
        Some(parent_id),
        seam,
    ) {
        CaptureOutcome::Pinned(ancestors, chain, file, _) => {
            mark_for_deletion(&file).map_err(map_pin_error)?;
            Ok(RecoveryDiscard::Discarded(RecoveryFileProof {
                _file: file,
                _chain: chain,
                _ancestors: ancestors,
            }))
        }
        CaptureOutcome::LeafAbsent => Ok(RecoveryDiscard::Absent),
        CaptureOutcome::Failed(error) => Err(error),
    }
}

/// Keeps both sides pinned across the caller's final journal check.
pub struct RecoveryRestore {
    proof: RecoveryFileProof,
    directory: File,
    target: crate::common::WindowsRenameTarget,
}

impl RecoveryRestore {
    pub fn hold(
        retained: &Path,
        recovery_id: &str,
        recovery_parent: &StableId,
        source: &StableId,
        original: &Path,
        original_parent: &StableId,
    ) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid recovery location");
        validate_recovery_locations(original, retained, recovery_id)?;
        let sibling = retained.parent().ok_or_else(invalid)?;
        let proof = hold_recovery_file(sibling, Path::new(recovery_id), recovery_parent, source)
            .map_err(|_| invalid())?;
        // The sibling is the pin root. Its immediate physical parent is
        // the last retained ancestor, not a caller-selected directory.
        let parent = proof._ancestors.last().ok_or_else(invalid)?;
        let path = PathBuf::from(final_path_by_handle(parent)?);
        let leaf = original.file_name().ok_or_else(invalid)?;
        let target = crate::common::WindowsRenameTarget::new(leaf)?;
        if sibling.parent().map(Path::as_os_str) != Some(path.as_os_str())
            || path.join(leaf).as_os_str() != original.as_os_str()
            || stable_id_string(parent)? != original_parent.0
        {
            return Err(invalid());
        }
        let directory = rename_directory(&path, original_parent)?;
        Ok(Self {
            proof,
            directory,
            target,
        })
    }

    pub fn rename_no_replace(self) -> io::Result<()> {
        self.target
            .rename_no_replace(self.proof._file.as_handle(), self.directory.as_handle())
    }
}

/// Retained-ancestry NTFS regular-file pin with pin-time identity capture.
///
/// Ancestors are opened top-down and retained after handle validation;
/// the configured root must match its trusted identity. Descendants are
/// opened under retained parents and checked against the live root. The
/// final no-follow regular-file handle provides the `StableId`; if an
/// expected identity is supplied, it must match, and when absent the
/// captured ID becomes the pin identity. Returns
/// `(ancestors, chain, file, actual)`. Any failure closes all opened
/// handles. Use [`pin_ntfs_regular_file_capture_with_seam`] to exercise the
/// retained-ancestry race seam in synthetic tests.
pub fn pin_ntfs_regular_file_capture(
    root: &Path,
    relative: &Path,
    expected_stable_id: Option<&StableId>,
    expected_root_id: Option<&StableId>,
) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
    pin_ntfs_regular_file_capture_with_seam(
        root,
        relative,
        PinPurpose::Move(expected_stable_id),
        expected_root_id,
        None,
    )
}

/// Strict NTFS regular-file pin requiring an expected identity.
///
/// Wrapper over [`pin_ntfs_regular_file_capture`] that discards the
/// captured identity after the comparison; kept so existing Windows
/// tests stay explicit about the expected identity.
pub fn pin_ntfs_regular_file(
    root: &Path,
    relative: &Path,
    expected_stable_id: &StableId,
    expected_root_id: Option<&StableId>,
) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
    let (ancestors, chain, file, _) =
        pin_ntfs_regular_file_capture(root, relative, Some(expected_stable_id), expected_root_id)?;
    Ok((ancestors, chain, file))
}
/// Keep the verbatim root separator explicitly, independent of how
/// `Path::ancestors` represents the volume prefix.
fn ancestor_chain_paths(root: &str) -> io::Result<Vec<&Path>> {
    let anchor = Path::new(volume_guid_root(root)?);
    let mut chain: Vec<_> = Path::new(root)
        .ancestors()
        .take_while(|path| path.as_os_str().len() > anchor.as_os_str().len())
        .collect();
    chain.push(anchor);
    chain.reverse();
    Ok(chain)
}

/// Strict NTFS regular-file pin with a deterministic test seam.
///
/// Wrapper over [`pin_ntfs_regular_file_capture_with_seam`] that
/// requires an expected identity and discards the captured identity
/// after the comparison.
pub fn pin_ntfs_regular_file_with_seam(
    root: &Path,
    relative: &Path,
    expected_stable_id: &StableId,
    expected_root_id: Option<&StableId>,
    seam: Option<&dyn Fn()>,
) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
    let (ancestors, chain, file, _) = pin_ntfs_regular_file_capture_with_seam(
        root,
        relative,
        PinPurpose::Move(Some(expected_stable_id)),
        expected_root_id,
        seam,
    )?;
    Ok((ancestors, chain, file))
}

struct ParentWalk {
    ancestors: Vec<File>,
    chain: Vec<File>,
    root_final: String,
    root_volume: String,
    prev_dir_final: String,
    current: PathBuf,
}

fn retain_parent(
    root: &Path,
    relative: &Path,
    purpose: &PinPurpose<'_>,
    expected_root_id: Option<&StableId>,
    seam: Option<&dyn Fn()>,
) -> Result<ParentWalk, BackendError> {
    validate_relative_components(relative).map_err(map_pin_error)?;
    let expected_root = expected_root_id.ok_or_else(|| {
        map_pin_error(io::Error::new(
            io::ErrorKind::InvalidData,
            "move source root identity is unavailable",
        ))
    })?;
    let components: Vec<_> = relative.iter().collect();
    if !root.is_absolute() {
        return Err(map_pin_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "move source root must be absolute",
        )));
    }
    let (probe_handle, canonical_root_final) = match purpose {
        // Configured roots can have lexical aliases. Hold the trusted
        // root while acquiring its physical ancestry.
        PinPurpose::Move(_) => {
            let (probe, path, id) = pin_directory_info(root).map_err(map_pin_error)?;
            if id != expected_root.0 {
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source root identity changed",
                )));
            }
            (Some(probe), path)
        }
        // Never probe a journal-supplied parent ahead of its ancestors.
        PinPurpose::Recovery(_) => (
            None,
            recovery_path(root, true).map_err(map_pin_error)?.to_owned(),
        ),
    };
    let ancestor_paths = ancestor_chain_paths(&canonical_root_final).map_err(map_pin_error)?;
    let mut ancestors: Vec<File> = Vec::new();
    let mut chain: Vec<File> = Vec::with_capacity(components.len() + 1);
    let mut drive_final: Option<String> = None;
    let mut drive_volume: Option<String> = None;
    let mut root_final = String::new();
    let mut root_volume = String::new();
    // Retained-parent anchor: each ancestor's final path must remain under
    // the previously retained ancestor's final path. `drive_final` alone
    // proves containment in the volume; this proves the chain itself was
    // not diverted between opens.
    let mut prev_ancestor_final: Option<String> = None;
    for (index, ancestor_path) in ancestor_paths.iter().copied().enumerate() {
        let is_root = index + 1 == ancestor_paths.len();
        let (handle, final_path, id) = pin_directory_info(ancestor_path).map_err(map_pin_error)?;
        if matches!(purpose, PinPurpose::Recovery(_))
            && Path::new(&final_path).as_os_str() != ancestor_path.as_os_str()
        {
            return Err(map_pin_error(io::Error::other(
                "recovery directory path changed",
            )));
        }
        if index == 0 {
            drive_final = Some(final_path.clone());
            drive_volume = Some(volume_of_stable_id(&id).unwrap_or("").to_string());
        } else {
            let drive_volume_ref = drive_volume.as_deref().unwrap_or("");
            if volume_of_stable_id(&id).unwrap_or("") != drive_volume_ref {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component is on a different volume",
                )));
            }
            let drive_final_ref = drive_final.as_deref().unwrap_or("");
            let Some(remainder) = super::final_path_remainder(drive_final_ref, &final_path) else {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component escaped its volume root",
                )));
            };
            let drive_root_path = ancestor_paths[0];
            let expected_rel = ancestor_path.strip_prefix(drive_root_path).map_err(|_| {
                map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component is not under its volume root",
                ))
            })?;
            if expected_rel.as_os_str().is_empty() {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component has an empty volume-relative name",
                )));
            }
            if !super::remainder_matches_relative(remainder, expected_rel) {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component traversed a reparse component",
                )));
            }
        }
        // Each ancestor beyond the volume root must remain under the
        // previously retained ancestor's live final path.
        if let Some(prev) = prev_ancestor_final.as_deref() {
            let Some(parent_remainder) = super::final_path_remainder(prev, &final_path) else {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component escaped its retained parent",
                )));
            };
            let file_name = ancestor_path.file_name().ok_or_else(|| {
                map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component has no final name",
                ))
            })?;
            if !super::remainder_matches_relative(parent_remainder, Path::new(file_name)) {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ancestor component is not under its retained parent",
                )));
            }
        }
        // Retain the live final path for the next parent check before the
        // handle moves into its owner.
        let live_final = final_path.clone();
        if is_root {
            if id != expected_root.0 {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source root identity changed",
                )));
            }
            if !final_path.eq_ignore_ascii_case(&canonical_root_final) {
                drop(handle);
                return Err(map_pin_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source root was replaced",
                )));
            }
            root_final = canonical_root_final.clone();
            root_volume = volume_of_stable_id(&id).unwrap_or("").to_string();
            chain.push(handle);
        } else {
            ancestors.push(handle);
        }
        prev_ancestor_final = Some(live_final);
    }
    // The canonical root is now retained; the probe only blocked the
    // lexical rename window while the physical chain was acquired.
    drop(probe_handle);
    if let Some(hook) = seam {
        hook();
    }
    // Retained-parent anchor for descendants: each intermediate must remain
    // under the previously retained directory's live final path, not just
    // under the root text. Descendants open from the canonical root so a
    // lexical reparse prefix cannot divert them.
    let mut prev_dir_final = root_final.clone();
    let mut current = PathBuf::from(&canonical_root_final);
    let mut prefix = PathBuf::new();
    for name in &components[..components.len() - 1] {
        current.push(name);
        prefix.push(name);
        let handle = pin_directory(&current).map_err(map_pin_error)?;
        let validated = (|| -> io::Result<String> {
            require_plain_directory(&handle)?;
            require_ntfs_volume(&handle)?;
            let id = stable_id_string(&handle)?;
            if volume_of_stable_id(&id).unwrap_or("") != root_volume {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory component is on a different volume",
                ));
            }
            let final_path = final_path_by_handle(&handle)?;
            let Some(remainder) = super::final_path_remainder(&root_final, &final_path) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory component escaped its root",
                ));
            };
            if !super::remainder_matches_relative(remainder, &prefix) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory component traversed a reparse component",
                ));
            }
            // Prove containment under the retained parent's live path.
            let Some(parent_remainder) = super::final_path_remainder(&prev_dir_final, &final_path)
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory component escaped its retained parent",
                ));
            };
            if !super::remainder_matches_relative(parent_remainder, Path::new(name)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory component is not under its retained parent",
                ));
            }
            Ok(final_path)
        })();
        let cur_final = match validated {
            Ok(cur_final) => cur_final,
            Err(error) => {
                drop(handle);
                return Err(map_pin_error(error));
            }
        };
        prev_dir_final = cur_final;
        chain.push(handle);
    }
    Ok(ParentWalk {
        ancestors,
        chain,
        root_final,
        root_volume,
        prev_dir_final,
        current,
    })
}

/// Holds every physical ancestor through the destination parent, not the leaf.
#[must_use]
pub struct MoveDestinationReservation {
    // Drop the installed-file hold and its alias before the parent chain.
    adapter: LocalFsAdapter,
    _chain: Vec<File>,
    _ancestors: Vec<File>,
    path: PathBuf,
    leaf: ObjectRef,
}

impl MoveDestinationReservation {
    pub fn set_stage_transport(
        &mut self,
        transport: impl crate::localfs::adapter::StageTransport + 'static,
    ) {
        self.adapter.transport = Some(Box::new(transport));
    }

    /// Borrow the physical adapter and its exact entry for a no-replace relay.
    /// Keep this reservation alive through verification; the leaf is not locked.
    pub fn relay_target(&self) -> (&LocalFsAdapter, &ObjectRef) {
        (&self.adapter, &self.leaf)
    }

    pub fn physical_path(&self) -> &Path {
        &self.path
    }
}

/// Bind the mapped drive to its actual
/// UNC share root, then open each parent by UNC so remapping the drive after
/// consent cannot redirect the write. Never put a share in the recovery log.
fn share_parent(
    root: &Path,
    relative: &Path,
    expected: &StableId,
) -> io::Result<(PathBuf, Vec<File>)> {
    use std::path::Prefix;
    validate_relative_components(relative)?;
    let drive = pin_directory(root)?;
    require_plain_directory(&drive)?;
    let mut path = PathBuf::from(normalized_path(&drive, VOLUME_NAME_DOS)?);
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimUNC(..)))
        || path.parent().is_some()
        || stable_id_string(&drive)? != expected.0
    {
        return Err(io::Error::other("expected the selected mapped share root"));
    }
    let mut chain = vec![drive];
    let mut components = relative.iter().peekable();
    while let Some(name) = components.next() {
        let last = components.peek().is_none();
        let held = if last {
            use windows_sys::Win32::Storage::FileSystem::FILE_ADD_FILE;
            hold_directory(&path, GENERIC_READ | FILE_ADD_FILE)?
        } else {
            pin_directory(&path)?
        };
        require_plain_directory(&held)?;
        let id = stable_id_string(&held)?;
        if (chain.len() == 1 && id != expected.0)
            || volume_of_stable_id(&id) != volume_of_stable_id(&expected.0)
            || Path::new(&normalized_path(&held, VOLUME_NAME_DOS)?) != path
        {
            return Err(io::Error::other("mapped share directory changed"));
        }
        chain.push(held);
        if last {
            return Ok((path, chain));
        }
        path.push(name);
    }
    Err(io::Error::other("missing file name"))
}

// The alias lives only while a confirmed Move owns the pin. Never remove
// the last name or a replacement, even on cancellation or a failed repin.
struct ShareAlias {
    path: PathBuf,
    id: String,
}

impl ShareAlias {
    fn create(original: &Path, id: &str) -> io::Result<Option<Self>> {
        let path = original.with_file_name(format!(".{}", new_recovery_name()?));
        if std::fs::hard_link(original, &path).is_err() {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            id: id.to_owned(),
        }))
    }

    fn check(&self) -> io::Result<()> {
        let link = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)?;
        require_plain_regular_file(&link)?;
        if stable_id_string(&link)? != self.id {
            return Err(io::Error::other("share read alias changed"));
        }
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        let link = pin_file(&self.path)?;
        require_plain_regular_file(&link)?;
        if stable_id_string(&link)? != self.id
            || file_link_count(&link)? < 2
            || Path::new(&normalized_path(&link, VOLUME_NAME_DOS)?) != self.path
        {
            return Err(io::Error::other("cannot identify temporary share link"));
        }
        mark_for_deletion(&link)
    }
}

impl Drop for ShareAlias {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            tracing::warn!(%error, "could not remove temporary share link");
        }
    }
}

/// Unlike an NTFS pin, this live SMB hold never authorizes deletion or
/// automatic recovery after reconnect. Only rename within the same parent.
pub struct ShareSource {
    // Release the deny-delete pin before removing the link, but keep all
    // parent directory holds until after cleanup.
    file: File,
    alias: Option<ShareAlias>,
    change_time: i64,
    directory: File,
    _chain: Vec<File>,
    original: PathBuf,
    recovery: PathBuf,
    metadata: std::fs::Metadata,
}

impl ShareSource {
    pub fn open(root: &Path, selected: &ObjectRef) -> io::Result<Self> {
        let entry = selected_entry(root, selected).map_err(io::Error::other)?;
        let root_id = super::super::stable_id::get_stable_id(root).map_err(io::Error::other)?;
        let (parent, mut chain) = share_parent(root, Path::new(&selected.display_path), &root_id)?;
        let directory = chain.pop().expect("held share parent");
        let name = entry
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("missing share file name"))?;
        let original = parent.join(name);
        let recovery_name = format!("{name}.iris-recovery");
        let recovery = parent.join(&recovery_name);
        if recovery_name.encode_utf16().count() > 255 {
            return Err(io::Error::other("recovery name too long"));
        }
        if recovery.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "recovery name occupied",
            ));
        }
        let file = pin_file(&original)?;
        let id = stable_id_string(&file)?;
        if expected_file_id(selected)
            .map_err(io::Error::other)?
            .is_some_and(|expected| expected.0 != id)
        {
            return Err(io::Error::other("selected share file changed"));
        }
        let metadata = file.metadata()?;
        let change_time = file_information::<FILE_BASIC_INFO>(&file)?.ChangeTime;
        let source = Self {
            file,
            alias: None,
            change_time,
            directory,
            _chain: chain,
            original,
            recovery,
            metadata,
        };
        source.validate()?;
        Ok(source)
    }

    fn validate(&self) -> io::Result<()> {
        require_plain_regular_file(&self.file)?;
        let links = file_link_count(&self.file)?;
        if let Some(alias) = &self.alias {
            alias.check()?;
            if links != 2 {
                return Err(io::Error::other("unexpected share links"));
            }
        } else {
            require_single_link(links)?;
        }
        require_unnamed_stream_only(&self.file)?;
        let current = self.file.metadata()?;
        if file_information::<FILE_BASIC_INFO>(&self.file)?.ChangeTime != self.change_time
            || current.len() != self.metadata.len()
            || current.modified()? != self.metadata.modified()?
            || Path::new(&normalized_path(&self.file, VOLUME_NAME_DOS)?) != self.original
        {
            return Err(io::Error::other("share source changed"));
        }
        Ok(())
    }

    /// Bind an SSH open to a fresh name for this exact file. SMB hard-link
    /// creation needs DELETE sharing. Bridge the two exclusive pins with a
    /// read hold denying writes; recheck the live ID before using either name.
    /// Unsupported shares use only the mounted reader.
    pub fn prepare_read_alias(&mut self) -> io::Result<Option<String>> {
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        self.validate()?;
        let id = stable_id_string(&self.file)?;
        let anchor = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.original)?;
        if stable_id_string(&anchor)? != id {
            return Err(io::Error::other("share source changed"));
        }
        self.file = anchor;
        self.alias = ShareAlias::create(&self.original, &id)?;
        let pin = pin_file(&self.original)?;
        if stable_id_string(&pin)? != id {
            return Err(io::Error::other("share source replaced during SSH setup"));
        }
        if self.alias.is_some() {
            // The new link updates ChangeTime before the first SSH read.
            self.change_time = file_information::<FILE_BASIC_INFO>(&pin)?.ChangeTime;
        }
        self.file = pin;
        self.validate()?;
        Ok(self.alias.as_ref().map(|link| {
            link.path
                .file_name()
                .expect("generated name")
                .to_string_lossy()
                .into_owned()
        }))
    }

    pub fn paths(&self) -> (&Path, &Path) {
        (&self.original, &self.recovery)
    }
    pub fn metadata(&self) -> &std::fs::Metadata {
        &self.metadata
    }
    pub fn reader(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    pub fn retain(self, cancel: &tokio_util::sync::CancellationToken) -> io::Result<()> {
        self.validate()?;
        let target = crate::common::WindowsRenameTarget::new(
            self.recovery.file_name().expect("recovery name"),
        )?;
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        target.rename_no_replace(self.file.as_handle(), self.directory.as_handle())
    }
}

fn hold_install(path: &Path, expected: &StableId, sharing: FILE_SHARE_MODE) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    require_plain_regular_file(&file)?;
    if stable_id_string(&file)? != expected.0 {
        return Err(io::Error::other("move destination changed"));
    }
    Ok(file)
}

impl MoveDestinationReservation {
    /// Keep the installed plain file read-only and non-replaceable through
    /// comparison and the final source rename.
    pub fn hold_install(&self, expected: &StableId) -> io::Result<File> {
        hold_install(&self.path, expected, FILE_SHARE_READ)
    }
}

/// Owned by the per-proposal adapter through the journaled source handoff.
/// The installed handle must close before alias cleanup requests DELETE.
pub(in crate::localfs) struct InstalledShare {
    file: File,
    alias: Option<ShareAlias>,
}

impl InstalledShare {
    pub(in crate::localfs) async fn read(
        hold: &std::sync::OnceLock<Self>,
        path: PathBuf,
        expected: StableId,
        transport: Option<&dyn crate::localfs::adapter::StageTransport>,
    ) -> Result<iris_core_domain::types::read_handle::ReadHandle, BackendError> {
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        let mapped = transport.is_some();
        let (installed, meta) = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let anchor = hold_install(&path, &expected, FILE_SHARE_READ | FILE_SHARE_DELETE)?;
            require_single_link(file_link_count(&anchor)?)?;
            let alias = if mapped {
                ShareAlias::create(&path, &expected.0)?
            } else {
                None
            };
            let file = hold_install(&path, &expected, FILE_SHARE_READ)?;
            drop(anchor);
            if let Some(link) = &alias {
                link.check()?;
                if file_link_count(&file)? != 2 {
                    return Err(io::Error::other("unexpected installed links"));
                }
            }
            let meta = file.metadata()?;
            Ok((Self { file, alias }, meta))
        })
        .await
        .map_err(|e| map_pin_error(io::Error::other(e)))?
        .map_err(map_pin_error)?;
        hold.set(installed).map_err(|_| BackendError::Unsupported {
            operation: "repeated retained upload verification",
        })?;
        let installed = hold.get().expect("installed hold");
        if let (Some(transport), Some(link)) = (transport, &installed.alias) {
            if let Some(remote) = transport.open_installed_link(&link.path, &meta).await {
                return Ok(remote);
            }
        }
        Ok(iris_core_domain::types::read_handle::ReadHandle {
            stream: Box::pin(tokio::fs::File::from_std(
                installed.file.try_clone().map_err(map_pin_error)?,
            )),
            content_length: Some(meta.len()),
            content_range: None,
        })
    }
}

pub(in crate::localfs) fn reserve_move_destination(
    root: &Path,
    relative: &Path,
    expected_root: &StableId,
    backend_id: &BackendId,
    mapped_share: bool,
) -> Result<MoveDestinationReservation, BackendError> {
    let leaf = relative
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            iris_path_service::file_name_problem(name).is_none()
                && name.encode_utf16().count() <= 255
        }) // NTFS component limit
        .ok_or(BackendError::Unsupported {
            operation: "invalid move destination name",
        })?;
    let (parent, chain, ancestors) = if mapped_share {
        let (parent, chain) = share_parent(root, relative, expected_root).map_err(map_pin_error)?;
        (parent, chain, Vec::new())
    } else {
        let held = retain_parent(
            root,
            relative,
            &PinPurpose::Move(None),
            Some(expected_root),
            None,
        )?;
        (
            PathBuf::from(held.prev_dir_final),
            held.chain,
            held.ancestors,
        )
    };
    let path = parent.join(leaf);
    let mut adapter = LocalFsAdapter::new(parent, backend_id.clone());
    if mapped_share {
        adapter.installed_share = Some(Box::default());
    }
    let leaf = adapter.make_object_ref(&path, None)?;
    Ok(MoveDestinationReservation {
        adapter,
        leaf,
        _chain: chain,
        _ancestors: ancestors,
        path,
    })
}

/// Staged outcome distinguishing leaf-absence from parent-walk failure
/// within ONE parent walk. `Pinned` carries the retained handles and the
/// captured identity; `LeafAbsent` means only the leaf open reported I/O
/// `NotFound` after the parent chain was verified in that same walk;
/// `Failed` covers every other failure, including ANY `retain_parent`
/// error (never `LeafAbsent`).
pub(crate) enum CaptureOutcome {
    Pinned(Vec<File>, Vec<File>, File, StableId),
    LeafAbsent,
    Failed(BackendError),
}

/// Single-walk core for [`pin_ntfs_regular_file_capture_with_seam`].
/// Stages, in order: `retain_parent` (`Err` => `Failed`, any variant);
/// `pin_file` (`NotFound` => `LeafAbsent`, else `Failed`); the validated
/// closure (plain-file, NTFS, stable-id/volume, single-link,
/// unnamed-stream/purpose-expected and containment checks, exactly as
/// before; `Err` => `Failed`); success => `Pinned`. The `seam` passes
/// through to `retain_parent` unchanged.
pub(crate) fn pin_ntfs_regular_file_capture_staged(
    root: &Path,
    relative: &Path,
    purpose: PinPurpose<'_>,
    expected_root_id: Option<&StableId>,
    seam: Option<&dyn Fn()>,
) -> CaptureOutcome {
    let ParentWalk {
        ancestors,
        chain,
        root_final,
        root_volume,
        prev_dir_final,
        mut current,
    } = match retain_parent(root, relative, &purpose, expected_root_id, seam) {
        Ok(walk) => walk,
        Err(error) => return CaptureOutcome::Failed(error),
    };
    let file_name = Path::new(relative.file_name().expect("validated relative file name"));
    current.push(file_name);
    let file_handle = match pin_file(&current) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return CaptureOutcome::LeafAbsent;
        }
        Err(error) => return CaptureOutcome::Failed(map_pin_error(error)),
    };
    let validated = (|| -> io::Result<String> {
        require_plain_regular_file(&file_handle)?;
        require_ntfs_volume(&file_handle)?;
        let id = stable_id_string(&file_handle)?;
        if volume_of_stable_id(&id).unwrap_or("") != root_volume {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source is on a different volume",
            ));
        }
        require_single_link(file_link_count(&file_handle)?)?;
        let expected_stable_id = match purpose {
            PinPurpose::Move(expected) => {
                require_unnamed_stream_only(&file_handle)?;
                expected
            }
            PinPurpose::Recovery(expected) => Some(expected),
        };
        let actual = StableId(id.clone());
        if let Some(expected) = expected_stable_id {
            if actual.0 != expected.0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "move source identity changed",
                ));
            }
        }
        let file_final = final_path_by_handle(&file_handle)?;
        if matches!(purpose, PinPurpose::Recovery(_))
            && Path::new(&file_final).as_os_str() != current.as_os_str()
        {
            return Err(io::Error::other("recovery file path changed"));
        }
        let Some(remainder) = super::final_path_remainder(&root_final, &file_final) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source escaped its root",
            ));
        };
        if !super::remainder_matches_relative(remainder, relative) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source traversed a reparse component",
            ));
        }
        // Prove the file remains under its retained parent directory.
        let Some(parent_remainder) = super::final_path_remainder(&prev_dir_final, &file_final)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source escaped its retained parent",
            ));
        };
        if !super::remainder_matches_relative(parent_remainder, file_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "move source is not under its retained parent",
            ));
        }
        Ok(id)
    })();
    let actual_id = match validated {
        Ok(id) => StableId(id),
        Err(error) => {
            drop(file_handle);
            return CaptureOutcome::Failed(map_pin_error(error));
        }
    };
    CaptureOutcome::Pinned(ancestors, chain, file_handle, actual_id)
}

/// Test seam for the retained-ancestry pin. `seam`, when present, runs
/// synchronously after ancestors + root are retained but before any
/// descendant opens, while ancestor share reservations are held.
/// Production uses `None`; synthetic ancestor-rename tests attempt the
/// parent rename/replacement and prove the vulnerable window is closed.
fn pin_ntfs_regular_file_capture_with_seam(
    root: &Path,
    relative: &Path,
    purpose: PinPurpose<'_>,
    expected_root_id: Option<&StableId>,
    seam: Option<&dyn Fn()>,
) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
    match pin_ntfs_regular_file_capture_staged(root, relative, purpose, expected_root_id, seam) {
        CaptureOutcome::Pinned(ancestors, chain, file, id) => Ok((ancestors, chain, file, id)),
        CaptureOutcome::LeafAbsent => Err(map_pin_error(io::Error::new(
            io::ErrorKind::NotFound,
            "move source file not found",
        ))),
        CaptureOutcome::Failed(error) => Err(error),
    }
}
pub fn create_pin(
    key: ObjectKey,
    stable_id: StableId,
    ancestors: Vec<File>,
    chain: Vec<File>,
    file_handle: File,
) -> Arc<LocalMoveSourcePin> {
    Arc::new(LocalMoveSourcePin::new(
        key,
        stable_id,
        ancestors,
        chain,
        file_handle,
    ))
}

fn set_file_information<T: FileInformationRecord>(
    handle: &File,
    information: &T,
) -> io::Result<()> {
    // SAFETY: `handle` is live, the record stays borrowed for this call,
    // and `FileInformationRecord` binds its layout to the Windows class.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            T::CLASS,
            (information as *const T).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn mark_for_deletion(handle: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    set_file_information(handle, &info)
}

pub fn mark_for_posix_deletion(handle: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    set_file_information(handle, &info)
}

pub fn mark_file_for_deletion(handle: &File) -> io::Result<()> {
    require_single_link(file_link_count(handle)?)?;
    mark_for_deletion(handle)
}

pub fn mark_pinned_for_deletion(pin: &LocalMoveSourcePin) -> Result<(), BackendError> {
    // Link-specific POSIX disposition removes only the pinned link: a late
    // hard link created after pinning is preserved. No link-count gate is
    // used here (it would be racy); unsupported platforms fail closed.
    pin.with_file(|handle| {
        require_unnamed_stream_only(handle)?;
        mark_for_posix_deletion(handle)
    })
    .map_err(map_pin_error)?;
    // Take effect on close: drop the file handle, keep the chain until the
    // pin itself is dropped.
    pin.take_file();
    Ok(())
}
