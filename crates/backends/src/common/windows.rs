use super::{is_nt_component, nt_relative_name, occupied_error};
use std::os::windows::io::BorrowedHandle;
use std::path::Path;

fn windows_verbatim_path(path: &Path, units: &[u16]) -> Option<Vec<u16>> {
    use std::path::{Component, Prefix};

    let prefix = match path.components().next()? {
        Component::Prefix(prefix) => prefix,
        _ => return None,
    };
    let (mut verbatim, suffix) = match prefix.kind() {
        Prefix::Disk(_) => (r"\\?\".encode_utf16().collect::<Vec<_>>(), units),
        Prefix::UNC(_, _) if units.len() >= 2 => {
            (r"\\?\UNC\".encode_utf16().collect::<Vec<_>>(), &units[2..])
        }
        _ => return None,
    };
    verbatim.extend(suffix.iter().map(|&unit| {
        if unit == b'/' as u16 {
            b'\\' as u16
        } else {
            unit
        }
    }));
    Some(verbatim)
}

fn windows_has_dot_segments(units: &[u16]) -> bool {
    const DOT: u16 = b'.' as u16;
    units
        .split(|unit| *unit == b'\\' as u16 || *unit == b'/' as u16)
        .any(|component| {
            (component.len() == 1 && component[0] == DOT)
                || (component.len() == 2 && component[0] == DOT && component[1] == DOT)
        })
}

pub(super) fn windows_path_to_wide(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const MAX_PATH: usize = 260;

    let input: Vec<u16> = path.as_os_str().encode_wide().collect();
    if input.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "NUL in path",
        ));
    }

    // Prefix long absolute paths before GetFullPathNameW can apply MAX_PATH.
    let absolute_input = if path.is_absolute() && input.len() >= MAX_PATH {
        if windows_has_dot_segments(&input) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "long Windows paths with dot segments are unsupported",
            ));
        }
        windows_verbatim_path(path, &input)
            .map(|units| std::path::PathBuf::from(std::ffi::OsString::from_wide(&units)))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };

    let path = std::path::absolute(absolute_input)?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "NUL in absolute path",
        ));
    }
    if wide.len() >= MAX_PATH {
        if windows_has_dot_segments(&wide) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "long Windows paths with dot segments are unsupported",
            ));
        }
        if let Some(verbatim) = windows_verbatim_path(&path, &wide) {
            wide = verbatim;
        }
    }
    if wide.len() >= 32_767 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Windows path exceeds the extended-length limit",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// Rename without replacing any destination entry, including dangling symlinks.
///
/// Maps to the operating system no-replace primitive where available (Linux
/// renameat2 with NOREPLACE, macOS renamex with EXCL, Windows MoveFileEx
/// without REPLACE). The final install is the authority: callers must never
/// check existence and then rename.
///
/// All occupied destinations (regular files, directories and dangling links)
/// fail with [`std::io::ErrorKind::AlreadyExists`]. Unsupported filesystems
/// or platforms fail closed with an error instead of replacing. Mounted
/// filesystems must implement the primitive correctly; this is not a
/// guarantee of atomicity or crash recovery on arbitrary NFS servers.
pub fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    let from = windows_path_to_wide(src)?;
    let to = windows_path_to_wide(dst)?;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(occupied_error(dst, std::io::Error::last_os_error()))
    }
}

/// A single NT filename, never a path or alternate stream selector.
pub(crate) struct WindowsRenameTarget(Vec<u16>);

impl WindowsRenameTarget {
    pub(crate) fn new(name: &std::ffi::OsStr) -> std::io::Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        if !is_nt_component(name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination file name is not renameable",
            ));
        }
        let wide: Vec<_> = name.encode_wide().collect();
        if wide.len() > u32::MAX as usize / 2 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination file name is too long",
            ));
        }
        Ok(Self(wide))
    }

    pub(crate) fn rename_no_replace(
        &self,
        source: BorrowedHandle<'_>,
        parent: BorrowedHandle<'_>,
    ) -> std::io::Result<()> {
        windows_security_operation(WindowsSecurityOperation::RenameAbsent {
            source,
            parent,
            name: self,
        })
    }
}

/// Narrow Windows boundary for LocalFS staging and recovery.
///
/// The staging directory is created with `CreateDirectoryW` plus explicit
/// `SECURITY_ATTRIBUTES` carrying a single owner-rights allow ACE for
/// `GENERIC_ALL` with object and container inheritance, marked protected so no
/// parent ACEs are inherited. Children therefore inherit a private DACL before
/// any payload path exists; the staged file keeps that owner-only DACL for the
/// whole stream and never carries the parent DACL. The precreated staged file
/// identity and its destination-parent identity are captured at creation and
/// the writer handle is verified before any payload byte; finalization opens
/// the staged path no-follow, verifies the same identity, creates a sentinel
/// relative to the verified destination-parent handle (`NtCreateFile` with
/// `RootDirectory` bound to that handle, `FILE_CREATE`, no sharing,
/// `FILE_DELETE_ON_CLOSE`), then performs a handle-bound no-replace rename
/// (`NtSetInformationFile` with `FileRenameInformation`, `ReplaceIfExists`
/// false, anchored to the verified destination-parent handle). Only the
/// verified installed handle receives the direct-parent reference-file DACL,
/// with DELETE sharing denied so the file
/// cannot be moved or removed during ACL application. The private DACL is
/// captured before rename and restored before deleting on ACL failure, and
/// delete results are checked so no broadened file survives. Any stage or
/// parent mismatch fails closed without broadening the DACL; there is no
/// close-then-path-rename and no full-file copy.
pub(crate) enum WindowsSecurityOperation<'a> {
    RenameAbsent {
        source: BorrowedHandle<'a>,
        parent: BorrowedHandle<'a>,
        name: &'a WindowsRenameTarget,
    },
    CreatePrivateDirectory(PrivateDirectory<'a>),
    VerifyStagedWriterDacl {
        handle: BorrowedHandle<'a>,
    },
    VerifyRecoveryDirectory {
        handle: BorrowedHandle<'a>,
        newly_created: bool,
    },
    FinalizeStagedAbsent {
        stage: std::path::PathBuf,
        dst: std::path::PathBuf,
        expected_stage: String,
        expected_parent: String,
    },
}

pub(crate) enum PrivateDirectory<'a> {
    Staging(&'a Path),
    Recovery {
        parent: BorrowedHandle<'a>,
        leaf: &'a str,
        created: &'a mut Option<std::fs::File>,
    },
}

pub(crate) fn create_private_staging_dir(path: &Path) -> std::io::Result<()> {
    windows_security_operation(WindowsSecurityOperation::CreatePrivateDirectory(
        PrivateDirectory::Staging(path),
    ))
}

pub(crate) fn create_recovery_directory(
    parent: BorrowedHandle<'_>,
    leaf: &str,
) -> std::io::Result<std::fs::File> {
    let mut created = None;
    windows_security_operation(WindowsSecurityOperation::CreatePrivateDirectory(
        PrivateDirectory::Recovery {
            parent,
            leaf,
            created: &mut created,
        },
    ))?;
    created.ok_or_else(|| std::io::Error::other("missing recovery directory handle"))
}

pub(crate) fn finalize_staged_absent(
    stage: &Path,
    dst: &Path,
    expected_stage: &str,
    expected_parent: &str,
) -> std::io::Result<()> {
    if expected_stage.is_empty() || expected_parent.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "staged finalization requires bound stage and parent identity",
        ));
    }
    windows_security_operation(WindowsSecurityOperation::FinalizeStagedAbsent {
        stage: stage.to_path_buf(),
        dst: dst.to_path_buf(),
        expected_stage: expected_stage.to_string(),
        expected_parent: expected_parent.to_string(),
    })
}

pub(crate) fn windows_security_operation(op: WindowsSecurityOperation<'_>) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, PSID, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: raw pointers stay inside this synchronous boundary. Borrowed
    // handles outlive calls; each newly acquired handle has one owner.
    unsafe {
        // TOKEN_USER followed by space for the largest Windows SID.
        #[repr(C)]
        struct UserBuffer {
            user: TOKEN_USER,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut buffer = std::mem::MaybeUninit::<UserBuffer>::uninit();
        let recovery = matches!(
            op,
            WindowsSecurityOperation::VerifyRecoveryDirectory { .. }
                | WindowsSecurityOperation::CreatePrivateDirectory(
                    PrivateDirectory::Recovery { .. }
                )
        );
        // Read only the initialized header. The SID points into buffer, which
        // remains unmoved through descriptor creation or comparison.
        let user = if recovery {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token);
            let mut size = 0;
            if GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of::<UserBuffer>() as u32,
                &mut size,
            ) == 0
            {
                return Err(Error::last_os_error());
            }
            (*buffer.as_ptr()).user.User.Sid
        } else {
            std::ptr::null_mut()
        };

        // Only the staging sentinel uses default security and delete-on-close.
        let create_relative = |parent: BorrowedHandle<'_>,
                               leaf: &str,
                               directory: Option<&SECURITY_DESCRIPTOR>|
         -> std::io::Result<std::fs::File> {
            use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
            use windows_sys::Wdk::Storage::FileSystem::{
                NtCreateFile, FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE,
                FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT as NT_OPEN_REPARSE_POINT,
                FILE_SYNCHRONOUS_IO_NONALERT,
            };
            use windows_sys::Win32::Foundation::{
                RtlNtStatusToDosError, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
                OBJ_CASE_INSENSITIVE, STATUS_SUCCESS, UNICODE_STRING,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                DELETE, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE,
            };
            use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
            let mut wide = nt_relative_name(leaf)?;
            let unicode = UNICODE_STRING {
                Length: (wide.len() * 2) as u16,
                MaximumLength: (wide.len() * 2) as u16,
                Buffer: wide.as_mut_ptr(),
            };
            let object_attrs = OBJECT_ATTRIBUTES {
                Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: parent.as_raw_handle(),
                ObjectName: &unicode,
                Attributes: OBJ_CASE_INSENSITIVE,
                SecurityDescriptor: directory.map_or(std::ptr::null(), std::ptr::from_ref),
                SecurityQualityOfService: std::ptr::null(),
            };
            let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
            let mut handle: HANDLE = std::ptr::null_mut();
            let (access, options) = if directory.is_some() {
                (GENERIC_READ, FILE_DIRECTORY_FILE)
            } else {
                (
                    READ_CONTROL | DELETE | FILE_READ_ATTRIBUTES,
                    FILE_DELETE_ON_CLOSE | FILE_NON_DIRECTORY_FILE,
                )
            };
            let nt_status = NtCreateFile(
                &mut handle,
                access | SYNCHRONIZE,
                &object_attrs,
                &mut iosb,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                0,
                FILE_CREATE,
                options | NT_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                std::ptr::null(),
                0,
            );
            if nt_status != STATUS_SUCCESS {
                let dos = RtlNtStatusToDosError(nt_status);
                return Err(std::io::Error::from_raw_os_error(dos as i32));
            }
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "relative create handle is not bound",
                ));
            }
            Ok(std::fs::File::from_raw_handle(handle))
        };
        match op {
            WindowsSecurityOperation::RenameAbsent {
                source,
                parent,
                name,
            } => {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Wdk::Storage::FileSystem::{
                    FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
                };
                use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
                use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
                let file_name_wide = &name.0;
                let name_len_bytes = (file_name_wide.len() * 2) as u32;
                // Use the NT rename call to keep the relative
                // destination bound to the verified parent handle. The
                // flexible filename tail is sized from its actual field
                // offset, but even a one-character name needs the full
                // FILE_RENAME_INFORMATION ABI minimum. u64 backing
                // provides the record's alignment.
                let file_name_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
                let info_size = file_name_offset
                    .checked_add(name_len_bytes as usize)
                    .map(|size| size.max(std::mem::size_of::<FILE_RENAME_INFORMATION>()))
                    .filter(|size| *size <= u32::MAX as usize)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "rename information size exceeds Windows limit",
                        )
                    })?;
                let mut buffer: Vec<u64> = vec![0; info_size.div_ceil(8)];
                let info_ptr = buffer.as_mut_ptr() as *mut FILE_RENAME_INFORMATION;
                (*info_ptr).Anonymous.ReplaceIfExists = false;
                (*info_ptr).RootDirectory = parent.as_raw_handle();
                (*info_ptr).FileNameLength = name_len_bytes;
                std::ptr::copy_nonoverlapping(
                    file_name_wide.as_ptr(),
                    std::ptr::addr_of_mut!((*info_ptr).FileName).cast::<u16>(),
                    file_name_wide.len(),
                );
                let mut io_status: IO_STATUS_BLOCK = std::mem::zeroed();
                let rename_status = NtSetInformationFile(
                    source.as_raw_handle(),
                    &mut io_status,
                    buffer.as_ptr() as *const std::ffi::c_void,
                    info_size as u32,
                    FileRenameInformation,
                );
                if rename_status < 0 {
                    let error = std::io::Error::from_raw_os_error(RtlNtStatusToDosError(
                        rename_status,
                    ) as i32);
                    return Err(error);
                }
                Ok(())
            }
            WindowsSecurityOperation::CreatePrivateDirectory(target) => {
                use windows_sys::Win32::Foundation::{LocalFree, GENERIC_ALL};
                use windows_sys::Win32::Security::Authorization::{
                    SetEntriesInAclW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SET_ACCESS,
                    TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
                };
                use windows_sys::Win32::Security::{
                    CreateWellKnownSid, InitializeSecurityDescriptor, SetSecurityDescriptorControl,
                    SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
                    WinCreatorOwnerRightsSid, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE,
                    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
                };
                let mut sid_buf = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
                let (sid, trustee_type) = if recovery {
                    (user, TRUSTEE_IS_USER)
                } else {
                    let mut sid_len = std::mem::size_of_val(&sid_buf) as u32;
                    if CreateWellKnownSid(
                        WinCreatorOwnerRightsSid,
                        std::ptr::null_mut(),
                        sid_buf.as_mut_ptr() as PSID,
                        &mut sid_len,
                    ) == 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    (sid_buf.as_mut_ptr() as PSID, TRUSTEE_IS_WELL_KNOWN_GROUP)
                };
                let trustee = TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: trustee_type,
                    ptstrName: sid.cast(),
                };
                let explicit = EXPLICIT_ACCESS_W {
                    grfAccessPermissions: if recovery {
                        windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS
                    } else {
                        GENERIC_ALL
                    },
                    grfAccessMode: SET_ACCESS,
                    grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                    Trustee: trustee,
                };
                let mut dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
                let status = SetEntriesInAclW(1, &explicit, std::ptr::null(), &mut dacl);
                if status != 0 {
                    return Err(std::io::Error::from_raw_os_error(status as i32));
                }
                // The absolute descriptor borrows the SID and ACL until create returns.
                let created = (|| {
                    let mut descriptor = SECURITY_DESCRIPTOR::default();
                    let sd = std::ptr::addr_of_mut!(descriptor) as PSECURITY_DESCRIPTOR;
                    if InitializeSecurityDescriptor(sd, 1) == 0
                        || (recovery && SetSecurityDescriptorOwner(sd, sid, 0) == 0)
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    if SetSecurityDescriptorDacl(sd, 1, dacl, 0) == 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let wide = match target {
                        PrivateDirectory::Recovery {
                            parent,
                            leaf,
                            created,
                        } => {
                            *created = Some(create_relative(parent, leaf, Some(&descriptor))?);
                            return Ok(());
                        }
                        PrivateDirectory::Staging(path) => windows_path_to_wide(path)?,
                    };
                    let attrs = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
                        nLength: std::mem::size_of::<
                            windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
                        >() as u32,
                        lpSecurityDescriptor: sd as _,
                        bInheritHandle: 0,
                    };
                    if windows_sys::Win32::Storage::FileSystem::CreateDirectoryW(
                        wide.as_ptr(),
                        &attrs,
                    ) == 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                })();
                LocalFree(dacl as _);
                created
            }
            WindowsSecurityOperation::VerifyStagedWriterDacl { handle }
            | WindowsSecurityOperation::VerifyRecoveryDirectory { handle, .. } => {
                let newly_created = matches!(
                    op,
                    WindowsSecurityOperation::VerifyRecoveryDirectory {
                        newly_created: true,
                        ..
                    }
                );
                use windows_sys::Win32::Foundation::{LocalFree, GENERIC_ALL};
                use windows_sys::Win32::Security::Authorization::{
                    GetSecurityInfo, SE_FILE_OBJECT,
                };
                use windows_sys::Win32::Security::{
                    EqualSid, GetAce, GetSecurityDescriptorControl, IsWellKnownSid,
                    WinCreatorOwnerRightsSid, ACCESS_ALLOWED_ACE, ACE_HEADER,
                    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, INHERITED_ACE,
                    OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED,
                };
                use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
                let mut info = DACL_SECURITY_INFORMATION;
                let mut owner: PSID = std::ptr::null_mut();
                let owner_out = if recovery {
                    info |= OWNER_SECURITY_INFORMATION;
                    std::ptr::addr_of_mut!(owner)
                } else {
                    std::ptr::null_mut()
                };
                let mut dacl = std::ptr::null_mut();
                let mut descriptor = std::ptr::null_mut();
                let status = GetSecurityInfo(
                    handle.as_raw_handle(),
                    SE_FILE_OBJECT,
                    info,
                    owner_out,
                    std::ptr::null_mut(),
                    &mut dacl,
                    std::ptr::null_mut(),
                    &mut descriptor,
                );
                if status != 0 {
                    return Err(Error::from_raw_os_error(status as i32));
                }
                // Owner, DACL and ACE all borrow this one OS descriptor. Release
                // it after every validation path, including invalid descriptors.
                let result = (|| {
                    let invalid =
                        || Error::new(ErrorKind::InvalidInput, "unexpected owner or private DACL");
                    if descriptor.is_null() || dacl.is_null() || (*dacl).AceCount != 1 {
                        return Err(invalid());
                    }
                    let mut control = 0;
                    let mut revision = 0;
                    if GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0 {
                        return Err(Error::last_os_error());
                    }
                    if (control & SE_DACL_PROTECTED != 0) != recovery {
                        return Err(invalid());
                    }
                    if recovery && (owner.is_null() || EqualSid(owner, user) == 0) {
                        return Err(invalid());
                    }
                    let mut ace = std::ptr::null_mut();
                    if GetAce(dacl, 0, &mut ace) == 0 || ace.is_null() {
                        return Err(invalid());
                    }
                    let header = &*ace.cast::<ACE_HEADER>();
                    // Only a plain ACCESS_ALLOWED_ACE (type 0) with an effective
                    // full grant. Windows may map GENERIC_ALL to FILE_ALL_ACCESS.
                    if header.AceType != 0
                        || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>()
                    {
                        return Err(invalid());
                    }
                    let allow = ace.cast::<ACCESS_ALLOWED_ACE>();
                    let sid = std::ptr::addr_of_mut!((*allow).SidStart).cast();
                    // Staging requires inherited OWNER RIGHTS. Recovery requires
                    // an explicit grant; only propagation bits are optional.
                    let required = if recovery { 0 } else { INHERITED_ACE };
                    let propagation = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
                    if !matches!((*allow).Mask, GENERIC_ALL | FILE_ALL_ACCESS)
                        || u32::from(header.AceFlags) & !propagation != required
                        || ((newly_created || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) == 0)
                            && (!recovery || EqualSid(owner, sid) == 0))
                    {
                        return Err(invalid());
                    }
                    Ok(())
                })();
                LocalFree(descriptor);
                result
            }
            WindowsSecurityOperation::FinalizeStagedAbsent {
                stage,
                dst,
                expected_stage,
                expected_parent,
            } => {
                use windows_sys::Win32::Foundation::{
                    CloseHandle, LocalFree, INVALID_HANDLE_VALUE,
                };
                use windows_sys::Win32::Security::Authorization::{
                    GetSecurityInfo, SetSecurityInfo, SE_FILE_OBJECT,
                };
                use windows_sys::Win32::Security::{
                    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
                    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
                };
                use windows_sys::Win32::Storage::FileSystem::{
                    CreateFileW, FileDispositionInfo, GetFileInformationByHandle, GetFileType,
                    SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ADD_FILE,
                    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
                    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
                    FILE_SHARE_WRITE, FILE_TYPE_DISK, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
                    WRITE_DAC,
                };
                let parent = dst.parent().ok_or_else(|| {
                    std::io::Error::other("destination has no parent for staged finalization")
                })?;
                std::fs::create_dir_all(parent)?;
                // Precompute every fallible path/name conversion before any
                // handle or descriptor is acquired so a conversion failure
                // cannot leak them.
                let parent_wide = windows_path_to_wide(parent)?;
                let stage_wide = windows_path_to_wide(&stage)?;
                let name = WindowsRenameTarget::new(dst.file_name().ok_or_else(|| {
                    std::io::Error::other("destination has no file name for staged finalization")
                })?)?;
                // Open the destination-parent directory first and bind its
                // identity to the expected value captured at staging time.
                // The same handle anchors the handle-bound rename below, so a
                // parent swap between verification and rename cannot redirect
                // the install. FILE_ADD_FILE covers the anchored rename;
                // DELETE sharing stays denied so the parent cannot be moved
                // while the reference DACL is applied.
                let parent_handle = CreateFileW(
                    parent_wide.as_ptr(),
                    FILE_READ_ATTRIBUTES | FILE_ADD_FILE | SYNCHRONIZE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    std::ptr::null_mut(),
                );
                if parent_handle == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }
                let parent_identity = {
                    let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                    if GetFileInformationByHandle(parent_handle, &mut info) == 0 {
                        let error = std::io::Error::last_os_error();
                        CloseHandle(parent_handle);
                        return Err(error);
                    }
                    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                        CloseHandle(parent_handle);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "staged destination parent is not a directory",
                        ));
                    }
                    format!(
                        "{}:{}",
                        info.dwVolumeSerialNumber,
                        ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64)
                    )
                };
                if parent_identity != expected_parent {
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged destination parent identity changed",
                    ));
                }
                static NEXT_SENTINEL_ID: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                // Empty sentinel bound to the verified destination-parent
                // handle: it carries exactly the direct-parent file DACL and
                // never receives payload. Creation uses `NtCreateFile` with
                // `RootDirectory = parent_handle` and a relative name, so no
                // ancestor or path swap can redirect it; the returned exact
                // handle feeds `GetSecurityInfo`. Any handle-relative failure
                // fails closed before rename with no pathname fallback, and
                // filesystems without exact binding cannot yield a mismatched
                // DACL.
                let (sentinel_descriptor, sentinel_dacl, sentinel_protected): (
                    PSECURITY_DESCRIPTOR,
                    *mut windows_sys::Win32::Security::ACL,
                    bool,
                ) = loop {
                    let id = NEXT_SENTINEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let sentinel_name = format!(".iris-sentinel-{}-{id}", std::process::id());
                    let sentinel = match create_relative(
                        BorrowedHandle::borrow_raw(parent_handle),
                        &sentinel_name,
                        None,
                    ) {
                        Ok(file) => file,
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                        Err(e) => {
                            CloseHandle(parent_handle);
                            return Err(e);
                        }
                    };
                    let sentinel_handle = sentinel.as_raw_handle();
                    // The sentinel must be a regular non-reparse file; a
                    // planted link or directory fails closed. The handle is
                    // exact, so no pathname recheck is needed or performed.
                    let sentinel_regular = if GetFileType(sentinel_handle) != FILE_TYPE_DISK {
                        false
                    } else {
                        let mut sinfo: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                        if GetFileInformationByHandle(sentinel_handle, &mut sinfo) == 0 {
                            false
                        } else {
                            (sinfo.dwFileAttributes
                                & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                                == 0
                        }
                    };
                    if !sentinel_regular {
                        CloseHandle(parent_handle);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "sentinel is not a regular non-reparse file",
                        ));
                    }
                    let mut dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
                    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
                    let status = GetSecurityInfo(
                        sentinel_handle,
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut dacl,
                        std::ptr::null_mut(),
                        &mut descriptor,
                    );
                    if status != 0 {
                        if !descriptor.is_null() {
                            LocalFree(descriptor as _);
                        }

                        CloseHandle(parent_handle);
                        return Err(std::io::Error::from_raw_os_error(status as i32));
                    }
                    if descriptor.is_null() || dacl.is_null() {
                        if !descriptor.is_null() {
                            LocalFree(descriptor as _);
                        }

                        CloseHandle(parent_handle);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "sentinel DACL is unavailable",
                        ));
                    }
                    let mut control: u16 = 0;
                    let mut revision: u32 = 0;
                    if windows_sys::Win32::Security::GetSecurityDescriptorControl(
                        descriptor,
                        &mut control,
                        &mut revision,
                    ) == 0
                    {
                        let error = std::io::Error::last_os_error();
                        LocalFree(descriptor as _);

                        CloseHandle(parent_handle);
                        return Err(error);
                    }
                    let protected = (control & SE_DACL_PROTECTED) != 0;
                    // Keep the GetSecurityInfo descriptor alive through
                    // SetSecurityInfo so the DACL pointer stays system-aligned;
                    // no byte copy or cast is made. The delete-on-close
                    // sentinel disappears when its exact handle closes while
                    // the descriptor outlives the rename below.

                    break (descriptor, dacl, protected);
                };
                // Open the completed private staged file with rename and DACL
                // rights, denying DELETE sharing so the object cannot be moved
                // or removed while this handle stays open through ACL
                // application. READ_CONTROL captures the private DACL before
                // rename so any post-rename ACL failure restores it before
                // deleting. The reparse-point flag keeps a substituted link
                // from redirecting this handle; the handle is then verified as
                // the exact regular file captured at staging time.
                let staged = CreateFileW(
                    stage_wide.as_ptr(),
                    DELETE | WRITE_DAC | READ_CONTROL | FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    std::ptr::null_mut(),
                );
                if staged == INVALID_HANDLE_VALUE {
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::last_os_error());
                }
                let staged_id = if GetFileType(staged) != FILE_TYPE_DISK {
                    None
                } else {
                    let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                    if GetFileInformationByHandle(staged, &mut info) == 0 {
                        None
                    } else if (info.dwFileAttributes
                        & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                        != 0
                    {
                        None
                    } else {
                        Some(format!(
                            "{}:{}",
                            info.dwVolumeSerialNumber,
                            ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64)
                        ))
                    }
                };
                let Some(staged_id) = staged_id else {
                    CloseHandle(staged);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged file is not a regular non-reparse file",
                    ));
                };
                if staged_id != expected_stage {
                    CloseHandle(staged);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged file identity changed",
                    ));
                }
                // Capture the staged file's private DACL before rename so a
                // later ACL failure can restore it. The descriptor owns the
                // DACL pointer and stays alive through restore and delete.
                let mut private_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
                let mut private_descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
                let private_status = GetSecurityInfo(
                    staged,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut private_dacl,
                    std::ptr::null_mut(),
                    &mut private_descriptor,
                );
                if private_status != 0 {
                    if !private_descriptor.is_null() {
                        LocalFree(private_descriptor as _);
                    }
                    CloseHandle(staged);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::from_raw_os_error(private_status as i32));
                }
                if private_descriptor.is_null() || private_dacl.is_null() {
                    if !private_descriptor.is_null() {
                        LocalFree(private_descriptor as _);
                    }
                    CloseHandle(staged);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "staged private DACL is unavailable",
                    ));
                }
                let mut private_control: u16 = 0;
                let mut private_revision: u32 = 0;
                if windows_sys::Win32::Security::GetSecurityDescriptorControl(
                    private_descriptor,
                    &mut private_control,
                    &mut private_revision,
                ) == 0
                {
                    let error = std::io::Error::last_os_error();
                    LocalFree(private_descriptor as _);
                    CloseHandle(staged);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(error);
                }
                let private_protected = (private_control & SE_DACL_PROTECTED) != 0;
                // Handle-bound no-replace rename anchored to the verified
                // parent handle. `ReplaceIfExists` stays false and no
                // replacement flags are used; a racer keeps the current
                // conflict policy and the stage DACL is never broadened.
                // Both verified handles remain open through this synchronous call.
                if let Err(error) = name.rename_no_replace(
                    BorrowedHandle::borrow_raw(staged),
                    BorrowedHandle::borrow_raw(parent_handle),
                ) {
                    CloseHandle(staged);
                    LocalFree(private_descriptor as _);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    return Err(occupied_error(&dst, error));
                }
                // The rename must preserve the file object; verify the same
                // installed handle still carries the bound stage identity
                // before broadening its DACL.
                {
                    let mut post: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                    if GetFileInformationByHandle(staged, &mut post) == 0 {
                        let error = std::io::Error::last_os_error();
                        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
                        let deleted = SetFileInformationByHandle(
                            staged,
                            FileDispositionInfo,
                            &disposition as *const _ as *const std::ffi::c_void,
                            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                        );
                        let delete_error = if deleted == 0 {
                            Some(std::io::Error::last_os_error())
                        } else {
                            None
                        };
                        CloseHandle(staged);
                        LocalFree(private_descriptor as _);
                        LocalFree(sentinel_descriptor as _);
                        CloseHandle(parent_handle);
                        if let Some(cleanup_error) = delete_error {
                            return Err(cleanup_error);
                        }
                        return Err(error);
                    }
                    let post_id = format!(
                        "{}:{}",
                        post.dwVolumeSerialNumber,
                        ((post.nFileIndexHigh as u64) << 32) | (post.nFileIndexLow as u64)
                    );
                    if post_id != expected_stage {
                        let original = std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "installed file identity changed",
                        );
                        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
                        let deleted = SetFileInformationByHandle(
                            staged,
                            FileDispositionInfo,
                            &disposition as *const _ as *const std::ffi::c_void,
                            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                        );
                        let delete_error = if deleted == 0 {
                            Some(std::io::Error::last_os_error())
                        } else {
                            None
                        };
                        CloseHandle(staged);
                        LocalFree(private_descriptor as _);
                        LocalFree(sentinel_descriptor as _);
                        CloseHandle(parent_handle);
                        if let Some(cleanup_error) = delete_error {
                            return Err(cleanup_error);
                        }
                        return Err(original);
                    }
                }
                if sentinel_descriptor.is_null() || sentinel_dacl.is_null() {
                    let original = std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "sentinel DACL is unavailable",
                    );
                    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
                    let deleted = SetFileInformationByHandle(
                        staged,
                        FileDispositionInfo,
                        &disposition as *const _ as *const std::ffi::c_void,
                        std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                    );
                    let delete_error = if deleted == 0 {
                        Some(std::io::Error::last_os_error())
                    } else {
                        None
                    };
                    CloseHandle(staged);
                    LocalFree(private_descriptor as _);
                    // Descriptor is null here only on logic error; free only when live.
                    if !sentinel_descriptor.is_null() {
                        LocalFree(sentinel_descriptor as _);
                    }
                    CloseHandle(parent_handle);
                    if let Some(cleanup_error) = delete_error {
                        return Err(cleanup_error);
                    }
                    return Err(original);
                }
                // Only after the anchored rename and handle verification, copy
                // the sentinel DACL onto the same installed handle, matching
                // protection flags. The sentinel descriptor outlives the
                // rename while its exact handle is already closed, and DELETE
                // sharing stays denied on the installed handle. The
                // DACL pointer borrows the live sentinel descriptor, preserving
                // system alignment.
                let dacl_ptr = sentinel_dacl as *const windows_sys::Win32::Security::ACL;
                let info = if sentinel_protected {
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION
                };
                let status = SetSecurityInfo(
                    staged,
                    SE_FILE_OBJECT,
                    info,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl_ptr,
                    std::ptr::null_mut(),
                );
                if status != 0 {
                    // Fail closed: restore the private DACL first so a
                    // half-applied parent DACL never survives, then delete by
                    // handle and check the result. If restore succeeds but
                    // delete fails, report the cleanup failure while the file
                    // stays private rather than broadened.
                    let apply_error = std::io::Error::from_raw_os_error(status as i32);
                    let private_ptr = private_dacl as *const windows_sys::Win32::Security::ACL;
                    let private_info = if private_protected {
                        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
                    } else {
                        DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION
                    };
                    let restore_status = SetSecurityInfo(
                        staged,
                        SE_FILE_OBJECT,
                        private_info,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        private_ptr,
                        std::ptr::null_mut(),
                    );
                    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
                    let deleted = SetFileInformationByHandle(
                        staged,
                        FileDispositionInfo,
                        &disposition as *const _ as *const std::ffi::c_void,
                        std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                    );
                    let delete_error = if deleted == 0 {
                        Some(std::io::Error::last_os_error())
                    } else {
                        None
                    };
                    CloseHandle(staged);
                    LocalFree(private_descriptor as _);
                    LocalFree(sentinel_descriptor as _);
                    CloseHandle(parent_handle);
                    if restore_status != 0 {
                        return Err(std::io::Error::from_raw_os_error(restore_status as i32));
                    }
                    if let Some(cleanup_error) = delete_error {
                        return Err(cleanup_error);
                    }
                    return Err(apply_error);
                }
                CloseHandle(staged);
                LocalFree(private_descriptor as _);
                LocalFree(sentinel_descriptor as _);
                CloseHandle(parent_handle);
                Ok(())
            }
        }
    }
}

/// Audit helper for synthetic Windows tests: check the staging directory and
/// staged file are owner-only, and whether the staged or final file DACL exactly
/// matches a direct-parent reference file. Returns
/// `(dir_private, file_private, dacls_equal)`.
#[cfg(test)]
pub(crate) fn windows_staging_audit(
    staging_dir: &Path,
    staged_file: &Path,
    reference_file: &Path,
) -> std::io::Result<(bool, bool, bool)> {
    let dir_wide = windows_path_to_wide(staging_dir)?;
    let staged_wide = windows_path_to_wide(staged_file)?;
    let reference_wide = windows_path_to_wide(reference_file)?;
    // Single audited Win32 boundary for tests: read-only DACL inspection.
    unsafe {
        use windows_sys::Win32::Foundation::{LocalFree, GENERIC_ALL};
        use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{
            CreateWellKnownSid, WinCreatorOwnerRightsSid, DACL_SECURITY_INFORMATION, INHERITED_ACE,
            PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        };
        // The staging directory carries an OWNER RIGHTS ACE (S-1-3-4), not the
        // owner's personal SID. Validate against the well-known SID so the
        // privacy check cannot pass on a coincidental owner ACE.
        let mut owner_rights_buf = [0u32; 17];
        let mut owner_rights_len = std::mem::size_of_val(&owner_rights_buf) as u32;
        if CreateWellKnownSid(
            WinCreatorOwnerRightsSid,
            std::ptr::null_mut(),
            owner_rights_buf.as_mut_ptr() as PSID,
            &mut owner_rights_len,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let owner_rights: PSID = owner_rights_buf.as_mut_ptr() as PSID;
        let mut dir_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
        let mut dir_desc: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            dir_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dir_dacl,
            std::ptr::null_mut(),
            &mut dir_desc,
        );
        if status != 0 {
            if !dir_desc.is_null() {
                LocalFree(dir_desc);
            }
            return Err(std::io::Error::from_raw_os_error(status as i32));
        }
        let mut dir_private = false;
        if !dir_dacl.is_null() {
            let mut control: u16 = 0;
            let mut revision: u32 = 0;
            if windows_sys::Win32::Security::GetSecurityDescriptorControl(
                dir_desc,
                &mut control,
                &mut revision,
            ) != 0
                && (control & SE_DACL_PROTECTED) != 0
                && (*dir_dacl).AceCount == 1
            {
                let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
                if windows_sys::Win32::Security::GetAce(dir_dacl, 0, &mut ace) != 0
                    && !ace.is_null()
                {
                    let header = &*(ace as *const windows_sys::Win32::Security::ACE_HEADER);
                    if header.AceType == 0 && header.AceSize as usize >= 12 {
                        let mask = *(ace as *const u8).add(4) as u32
                            | (*(ace as *const u8).add(5) as u32) << 8
                            | (*(ace as *const u8).add(6) as u32) << 16
                            | (*(ace as *const u8).add(7) as u32) << 24;
                        let ace_sid =
                            (ace as *const u8).add(8) as windows_sys::Win32::Security::PSID;
                        if (mask == GENERIC_ALL
                            || mask == windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS)
                            && header.AceFlags as u32
                                == (windows_sys::Win32::Security::OBJECT_INHERIT_ACE
                                    | windows_sys::Win32::Security::CONTAINER_INHERIT_ACE)
                            && windows_sys::Win32::Security::EqualSid(owner_rights, ace_sid) != 0
                        {
                            dir_private = true;
                        }
                    }
                }
            }
        }
        LocalFree(dir_desc);
        let mut file_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
        let mut file_desc: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            staged_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut file_dacl,
            std::ptr::null_mut(),
            &mut file_desc,
        );
        if status != 0 {
            if !file_desc.is_null() {
                LocalFree(file_desc);
            }
            return Err(std::io::Error::from_raw_os_error(status as i32));
        }
        let mut file_private = false;
        if !file_dacl.is_null() && (*file_dacl).AceCount == 1 {
            let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
            if windows_sys::Win32::Security::GetAce(file_dacl, 0, &mut ace) != 0 && !ace.is_null() {
                let header = &*(ace as *const windows_sys::Win32::Security::ACE_HEADER);
                if header.AceType == 0 && header.AceSize as usize >= 12 {
                    let mask = *(ace as *const u8).add(4) as u32
                        | (*(ace as *const u8).add(5) as u32) << 8
                        | (*(ace as *const u8).add(6) as u32) << 16
                        | (*(ace as *const u8).add(7) as u32) << 24;
                    let ace_sid = (ace as *const u8).add(8) as PSID;
                    let flags = header.AceFlags as u32;
                    // Same inherited-ACE tolerance as the writer gate: require
                    // INHERITED_ACE and allow only the parent OI/CI propagation
                    // bits Windows may retain, so a broadened DACL still fails.
                    const ALLOWED_INHERIT_FLAGS: u32 = INHERITED_ACE
                        | windows_sys::Win32::Security::OBJECT_INHERIT_ACE as u32
                        | windows_sys::Win32::Security::CONTAINER_INHERIT_ACE as u32;
                    if (mask == GENERIC_ALL
                        || mask == windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS)
                        && (flags & INHERITED_ACE) != 0
                        && (flags & !ALLOWED_INHERIT_FLAGS) == 0
                        && windows_sys::Win32::Security::EqualSid(owner_rights, ace_sid) != 0
                    {
                        file_private = true;
                    }
                }
            }
        }
        let mut reference_dacl: *mut windows_sys::Win32::Security::ACL = std::ptr::null_mut();
        let mut reference_desc: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            reference_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut reference_dacl,
            std::ptr::null_mut(),
            &mut reference_desc,
        );
        if status != 0 {
            LocalFree(file_desc);
            if !reference_desc.is_null() {
                LocalFree(reference_desc);
            }
            return Err(std::io::Error::from_raw_os_error(status as i32));
        }
        let mut dacls_equal = false;
        if file_dacl.is_null() && reference_dacl.is_null() {
            dacls_equal = true;
        } else if !file_dacl.is_null() && !reference_dacl.is_null() {
            let mut file_control: u16 = 0;
            let mut file_revision: u32 = 0;
            let mut reference_control: u16 = 0;
            let mut reference_revision: u32 = 0;
            let file_ok = windows_sys::Win32::Security::GetSecurityDescriptorControl(
                file_desc,
                &mut file_control,
                &mut file_revision,
            ) != 0;
            let reference_ok = windows_sys::Win32::Security::GetSecurityDescriptorControl(
                reference_desc,
                &mut reference_control,
                &mut reference_revision,
            ) != 0;
            if file_ok
                && reference_ok
                && (file_control & SE_DACL_PROTECTED) == (reference_control & SE_DACL_PROTECTED)
                && (*file_dacl).AceCount == (*reference_dacl).AceCount
            {
                let count = (*file_dacl).AceCount as u32;
                let mut all_equal = true;
                let mut index = 0u32;
                while index < count {
                    let mut file_ace: *mut std::ffi::c_void = std::ptr::null_mut();
                    let mut reference_ace: *mut std::ffi::c_void = std::ptr::null_mut();
                    if windows_sys::Win32::Security::GetAce(file_dacl, index, &mut file_ace) == 0
                        || windows_sys::Win32::Security::GetAce(
                            reference_dacl,
                            index,
                            &mut reference_ace,
                        ) == 0
                        || file_ace.is_null()
                        || reference_ace.is_null()
                    {
                        all_equal = false;
                        break;
                    }
                    let file_header =
                        &*(file_ace as *const windows_sys::Win32::Security::ACE_HEADER);
                    let reference_header =
                        &*(reference_ace as *const windows_sys::Win32::Security::ACE_HEADER);
                    if file_header.AceType != reference_header.AceType
                        || file_header.AceFlags != reference_header.AceFlags
                        || file_header.AceSize != reference_header.AceSize
                    {
                        all_equal = false;
                        break;
                    }
                    let size = file_header.AceSize as usize;
                    let file_bytes = std::slice::from_raw_parts(file_ace as *const u8, size);
                    let reference_bytes =
                        std::slice::from_raw_parts(reference_ace as *const u8, size);
                    if file_bytes != reference_bytes {
                        all_equal = false;
                        break;
                    }
                    index += 1;
                }
                dacls_equal = all_equal;
            }
        }
        LocalFree(file_desc);
        LocalFree(reference_desc);
        Ok((dir_private, file_private, dacls_equal))
    }
}
