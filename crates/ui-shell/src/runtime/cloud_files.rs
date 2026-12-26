//! Classify filesystem redirection for transfers and hydration risk for previews.
//!
//! Windows Cloud Files placeholders are classified from recall attributes and
//! placeholder state; macOS dataless files are classified from the BSD
//! `SF_DATALESS` flag that APFS sets while a File Provider holds the content.
//! Both answer the same question for the preview guard: would opening this
//! path force a download?

#[cfg(windows)]
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

// Win32 file-attribute flags for Cloud Files placeholders. Recall-on-open
// overlaps FILE_ATTRIBUTE_EA outside directory-enumeration information, so it
// is considered only from WIN32_FIND_DATA returned by FindFirstFileW.
/// Recall-on-data-access: placeholder content is not fully local; reading it
/// may hydrate (download) the file.
pub(super) const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
/// Recall-on-open: virtual file with no physical representation. This bit is
/// trustworthy only in directory-enumeration information classes.
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// Pinned: user intent to keep the file available locally, not proof that
/// hydration completed. It never clears a recall signal.
#[cfg(test)]
const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;

/// Classifies the stat-style attributes exposed by `MetadataExt::file_attributes`.
/// Recall-on-open is deliberately excluded because this API is not an
/// enumeration information class and the bit aliases FILE_ATTRIBUTE_EA there.
#[cfg_attr(not(windows), allow(dead_code))]
fn cloud_placeholder_stat_hydration_risk(file_attributes: u32) -> bool {
    file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0
}

/// Classifies attributes obtained from a Win32 directory-enumeration result.
/// This context distinguishes recall-on-open from the same bit's stat alias.
#[cfg_attr(not(windows), allow(dead_code))]
fn cloud_placeholder_enumeration_hydration_risk(file_attributes: u32) -> bool {
    file_attributes & (FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0
}

/// Cloud Files placeholder-state flags reported by
/// `CfGetPlaceholderStateFromAttributeTag` (CldApi, Windows 10 1709+). Values
/// mirror `CF_PLACEHOLDER_STATE_*` in `windows-sys` 0.61.2
/// (`Win32_Storage_CloudFilters`): a bitmask where `INVALID` is all bits set.
#[cfg_attr(not(windows), allow(dead_code))]
const CF_PLACEHOLDER_STATE_NO_STATES: u32 = 0;
#[cfg_attr(not(windows), allow(dead_code))]
const CF_PLACEHOLDER_STATE_PARTIAL: u32 = 16;
#[cfg_attr(not(windows), allow(dead_code))]
const CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK: u32 = 32;
#[cfg_attr(not(windows), allow(dead_code))]
const CF_PLACEHOLDER_STATE_INVALID: u32 = u32::MAX;

/// Classifies a `CF_PLACEHOLDER_STATE` value as an *additional*
/// hydration-risk signal. Only the partial-content flags add risk; every other
/// value (including `NO_STATES` and `INVALID`) contributes nothing, so the
/// existing recall-bit classification is never relaxed. `INVALID` is excluded
/// first because it has every bit set, including the partial-content bits.
#[cfg_attr(not(windows), allow(dead_code))]
fn cloud_placeholder_state_hydration_risk(placeholder_state: u32) -> bool {
    placeholder_state != CF_PLACEHOLDER_STATE_INVALID
        && placeholder_state != CF_PLACEHOLDER_STATE_NO_STATES
        && placeholder_state
            & (CF_PLACEHOLDER_STATE_PARTIAL | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK)
            != 0
}

/// Fail-closed composition of the enumeration recall-bit signal with the Cloud
/// Files placeholder-state signal: the state can only add hydration-risk
/// classifications, never remove ones the recall bits produce. A missing state
/// (`None`, e.g. CldApi unavailable) leaves the recall-bit outcome unchanged.
/// This observation is pre-open only; it does not prevent the file from
/// hydrating between this check and a later open.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn cloud_placeholder_enumeration_hydration_risk_with_state(
    file_attributes: u32,
    placeholder_state: Option<u32>,
) -> bool {
    cloud_placeholder_enumeration_hydration_risk(file_attributes)
        || placeholder_state.is_some_and(cloud_placeholder_state_hydration_risk)
}

/// `CfGetPlaceholderStateFromAttributeTag` (CldApi.dll, `system` ABI),
/// resolved dynamically so hosts without CldApi keep recall-bit behavior.
#[cfg(windows)]
type CfPlaceholderStateFromAttributeTagFn = unsafe extern "system" fn(u32, u32) -> u32;

/// File name of the Windows Cloud Files API library, joined onto the
/// System32 directory by [`cldapi_system_dll_path_from_system_dir`]. Kept
/// separate so the join (the Linux-testable half of the hardened resolution)
/// can be unit-tested without touching the loader.
#[cfg_attr(not(windows), allow(dead_code))]
const CLDAPI_DLL_FILE_NAME: &[u16] = &[
    b'c' as u16,
    b'l' as u16,
    b'd' as u16,
    b'a' as u16,
    b'p' as u16,
    b'i' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
];

/// Joins a System32 directory prefix (wide characters, without NUL) with the
/// CldApi file name into a NUL-terminated absolute path for the loader.
/// Returns `None` when the directory is empty (or only a NUL), so every
/// resolution failure maps to the recall-bit-only fallback. A trailing
/// separator on the directory is honored without doubling it.
#[cfg_attr(not(windows), allow(dead_code))]
fn cldapi_system_dll_path_from_system_dir(system_dir: &[u16]) -> Option<Vec<u16>> {
    let end = system_dir
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(system_dir.len());
    if end == 0 {
        return None;
    }
    let dir = &system_dir[..end];
    let needs_separator = match dir.last() {
        Some(&unit) => unit != b'\\' as u16 && unit != b'/' as u16,
        None => true,
    };
    let capacity = dir.len() + usize::from(needs_separator) + CLDAPI_DLL_FILE_NAME.len() + 1;
    let mut path = Vec::with_capacity(capacity);
    path.extend_from_slice(dir);
    if needs_separator {
        path.push(b'\\' as u16);
    }
    path.extend_from_slice(CLDAPI_DLL_FILE_NAME);
    path.push(0);
    Some(path)
}

#[cfg(windows)]
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

#[cfg(windows)]
extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn LoadLibraryExW(file_name: *const u16, file: isize, flags: u32) -> isize;
    fn GetProcAddress(module: isize, proc_name: *const u8) -> *const core::ffi::c_void;
}

#[cfg(windows)]
fn resolve_cf_placeholder_state_fn() -> Option<CfPlaceholderStateFromAttributeTagFn> {
    const PROC_NAME: &[u8] = b"CfGetPlaceholderStateFromAttributeTag\0";
    // The CldApi library is resolved only via its absolute System32 path:
    // no basename lookup and no pre-loaded-module shortcut, so an
    // application-directory or ambient-search-path `cldapi.dll` can never be
    // substituted. Any failure (directory, load, export) maps to `None` and
    // the caller keeps the recall-bit-only behavior.
    // The existing resolver boundary contains the only unsafe block for all
    // CldApi calls: `buffer` supplies the writable capacity to
    // GetSystemDirectoryW, `path` is a NUL-terminated absolute System32 path,
    // and `PROC_NAME` is a NUL-terminated export name. A null return from any
    // system-directory/load/export lookup maps to `None` and preserves the
    // recall-bit fallback. The module handle is intentionally never freed:
    // the cached function pointer remains valid for the process lifetime.
    let function = unsafe {
        const INITIAL_CAPACITY: usize = 260;
        let mut buffer = vec![0u16; INITIAL_CAPACITY];
        let mut len = GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        if len == 0 {
            return None;
        }
        if len >= buffer.len() {
            // GetSystemDirectoryW returns the required length without NUL
            // when the supplied buffer is too small; retry once with room.
            buffer.resize(len.checked_add(1)?, 0);
            len = GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) as usize;
            if len == 0 || len >= buffer.len() {
                return None;
            }
        }
        let path = cldapi_system_dll_path_from_system_dir(&buffer[..len])?;
        let module = LoadLibraryExW(path.as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module == 0 {
            return None;
        }
        let address = GetProcAddress(module, PROC_NAME.as_ptr());
        if address.is_null() {
            return None;
        }
        std::mem::transmute::<*const core::ffi::c_void, CfPlaceholderStateFromAttributeTagFn>(
            address,
        )
    };
    Some(function)
}

/// Queries `CfGetPlaceholderStateFromAttributeTag` for `(attributes, tag)`
/// without linking CldApi at load time. Returns `None` when CldApi (or its
/// export) is unavailable; otherwise the raw `CF_PLACEHOLDER_STATE` for
/// `cloud_placeholder_state_hydration_risk` to classify.
#[cfg(windows)]
fn cf_placeholder_state_from_attributes(file_attributes: u32, reparse_tag: u32) -> Option<u32> {
    static RESOLVED: std::sync::OnceLock<Option<CfPlaceholderStateFromAttributeTagFn>> =
        std::sync::OnceLock::new();
    let function = (*RESOLVED.get_or_init(resolve_cf_placeholder_state_fn))?;
    // SAFETY: `function` is the CldApi export resolved by name with the
    // documented `(u32, u32) -> u32` signature; the call passes only values and
    // receives a state enum, touching no caller memory.
    Some(unsafe { function(file_attributes, reparse_tag) })
}

/// A junction may look like a directory even to symlink_metadata. Cloud Files
/// folders also have a reparse point, but do not redirect pathname traversal.
pub(super) fn redirecting_directory(path: &Path, metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.is_dir()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !non_redirecting_tag(windows_enumeration_metadata(path).map(|(_, tag)| tag))
    }
    #[cfg(not(windows))]
    {
        let _ = (path, metadata);
        false
    }
}

#[cfg(any(windows, test))]
fn non_redirecting_tag(tag: Option<u32>) -> bool {
    // Windows IsReparseTagNameSurrogate, not the reparse attribute itself.
    // Tags 0 through 2 are reserved (IO_REPARSE_TAG_RESERVED_RANGE).
    const NAME_SURROGATE: u32 = 0x2000_0000;
    tag.is_some_and(|tag| tag > 2 && tag & NAME_SURROGATE == 0)
}

/// Win32 symbolic-link reparse tag, returned in `WIN32_FIND_DATAW::dwReserved0`.
#[cfg(windows)]
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// Windows permits at most 63 reparse points in one path (Microsoft Learn:
/// <https://learn.microsoft.com/en-us/windows/win32/fileio/symbolic-link-programming-considerations>).
#[cfg(windows)]
const MAX_WINDOWS_REPARSE_POINTS: usize = 63;

/// Build an extended-length absolute path without resolving any filesystem links.
/// Lexical normalization is required because `\\?\` paths do not normalize `.`
/// or `..`; this only adjusts path syntax and does not open the target.
#[cfg(windows)]
fn extended_find_path(path: &Path) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::Component;

    let mut path_wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let extended_unc = "\\\\?\\UNC\\".encode_utf16().collect::<Vec<_>>();
    let is_extended_unc = path_wide.starts_with(&extended_unc);
    let is_extended_drive = path_wide.len() >= 7
        && path_wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
        && ((b'A' as u16..=b'Z' as u16).contains(&path_wide[4])
            || (b'a' as u16..=b'z' as u16).contains(&path_wide[4]))
        && path_wide[5] == b':' as u16
        && path_wide[6] == b'\\' as u16;
    if is_extended_unc {
        let mut ordinary_unc = [b'\\' as u16, b'\\' as u16].to_vec();
        ordinary_unc.extend_from_slice(&path_wide[extended_unc.len()..]);
        path_wide = ordinary_unc;
    } else if is_extended_drive {
        path_wide.drain(..4);
    }
    let ordinary_path = PathBuf::from(std::ffi::OsString::from_wide(&path_wide));
    let absolute = if ordinary_path.is_absolute() {
        ordinary_path
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(&ordinary_path))
            .unwrap_or(ordinary_path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized
                    .components()
                    .next_back()
                    .is_some_and(|component| matches!(component, Component::Normal(_)))
                {
                    normalized.pop();
                }
            }
        }
    }

    let mut wide = normalized.as_os_str().encode_wide().collect::<Vec<_>>();
    for unit in &mut wide {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        }
    }
    let starts_with = |prefix: &[u16]| wide.starts_with(prefix);
    if starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
        || starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16])
    {
        return std::ffi::OsString::from_wide(&wide);
    }

    let extended_prefix = "\\\\?\\".encode_utf16().collect::<Vec<_>>();
    if starts_with(&[b'\\' as u16, b'\\' as u16]) {
        let unc_prefix = "\\\\?\\UNC\\".encode_utf16().collect::<Vec<_>>();
        let mut extended = unc_prefix;
        extended.extend_from_slice(&wide[2..]);
        std::ffi::OsString::from_wide(&extended)
    } else if wide.len() >= 3 && wide[1] == b':' as u16 && wide[2] == b'\\' as u16 {
        let mut extended = extended_prefix;
        extended.extend_from_slice(&wide);
        std::ffi::OsString::from_wide(&extended)
    } else {
        std::ffi::OsString::from_wide(&wide)
    }
}

#[cfg(windows)]
fn windows_enumeration_metadata(path: &Path) -> Option<(u32, u32)> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    let path_wide = extended_find_path(path)
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: `path_wide` is NUL-terminated and `data` is writable for the
    // duration of the call. FindFirstFileW only queries name/attributes.
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(path_wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a successful FindFirstFileW handle is closed exactly once.
    unsafe { FindClose(handle) };
    Some((data.dwFileAttributes, data.dwReserved0))
}

/// Whether `path` is an online-only Cloud Files placeholder (Windows only).
///
/// FindFirstFileW returns enumeration attributes, including recall-on-open,
/// without opening file contents. When the final path component is a symbolic
/// link, read its reparse target and inspect that target instead; `read_link`
/// reads link metadata without opening the target's contents. Extended-length
/// paths prevent MAX_PATH from silently switching this guard to the fallback.
/// Stat metadata remains a fallback for ordinary paths and can independently
/// detect recall-on-data-access. Unresolvable symbolic links conservatively
/// skip thumbnailing because their target cannot be proven safe to open.
#[cfg(windows)]
fn source_is_cloud_placeholder_with(
    path: &Path,
    mut enumeration_metadata: impl FnMut(&Path) -> Option<(u32, u32)>,
    mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
    mut stat_hydration_risk: impl FnMut(&Path) -> bool,
) -> bool {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let mut target = path.to_path_buf();
    let mut followed_link = false;
    for hop in 0..=MAX_WINDOWS_REPARSE_POINTS {
        let Some((attributes, reparse_tag)) = enumeration_metadata(&target) else {
            // If a symbolic-link target cannot be enumerated, do not allow its
            // original path to proceed to a content open without the guard.
            return followed_link || stat_hydration_risk(&target);
        };
        // The placeholder state is fail-closed: it can only add risk, so a
        // partially-on-disk file with clean recall bits still classifies as a
        // hydration risk, while NO_STATES/INVALID/unavailable leave the
        // recall-bit outcome unchanged. This check observes pre-open metadata
        // only; it does not prevent hydration racing a later open.
        if cloud_placeholder_enumeration_hydration_risk_with_state(
            attributes,
            cf_placeholder_state_from_attributes(attributes, reparse_tag),
        ) {
            return true;
        }
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 || reparse_tag != IO_REPARSE_TAG_SYMLINK {
            return stat_hydration_risk(&target);
        }
        if hop == MAX_WINDOWS_REPARSE_POINTS {
            // Do not manually follow more links than Windows itself permits.
            return true;
        }

        let Ok(link_target) = read_link(&target) else {
            // A known but unreadable link cannot be safely classified.
            return true;
        };
        target = if link_target.is_absolute() {
            link_target
        } else {
            target
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(link_target)
        };
        followed_link = true;
    }

    // A path that exceeds Windows' reparse limit is not safe to open either.
    true
}

/// BSD file flag `SF_DATALESS` (`sys/stat.h`): an APFS file whose content a
/// File Provider stores remotely and the kernel fetches on access. `stat`
/// reports the flag without materializing the file.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const SF_DATALESS: u32 = 0x4000_0000;

/// Classifies the BSD file flags of a `stat` result. Only `SF_DATALESS` marks
/// a placeholder; flags such as immutable, append-only or archived say
/// nothing about where the content lives.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn dataless_hydration_risk(st_flags: u32) -> bool {
    st_flags & SF_DATALESS != 0
}

/// Classifies a path from `stat`, following symbolic links so the target's
/// flags decide, as the Windows guard follows reparse points. Unreadable
/// metadata is not a placeholder verdict; the content open reports its own
/// error.
#[cfg(target_os = "macos")]
pub(super) fn source_is_cloud_placeholder(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt as _;

    std::fs::metadata(path)
        .map(|metadata| dataless_hydration_risk(metadata.st_flags()))
        .unwrap_or(false)
}

#[cfg(windows)]
pub(super) fn source_is_cloud_placeholder(path: &Path) -> bool {
    source_is_cloud_placeholder_with(
        path,
        windows_enumeration_metadata,
        |candidate: &Path| std::fs::read_link(candidate),
        stat_has_hydration_risk,
    )
}

#[cfg(windows)]
fn stat_has_hydration_risk(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt as _;

    std::fs::metadata(path)
        .map(|metadata| cloud_placeholder_stat_hydration_risk(metadata.file_attributes()))
        .unwrap_or(false)
}

/// Whether automatic local media probes may hydrate or fetch this source.
/// Windows and macOS expose per-file cloud-placeholder state. Linux has no
/// generic FUSE placeholder protocol, so recognized local and network mounts
/// are opened; unknown mounts are skipped before reading contents.
/// This pre-open observation cannot prevent a mount from changing before open.
pub(super) fn source_may_hydrate(path: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        source_is_cloud_placeholder(path)
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::canonicalize(path)
            .map(|canonical| {
                !iris_platform_integration::mount::is_known_local_or_network_filesystem(&canonical)
            })
            .unwrap_or(true)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_nonlocal_mounts_are_hydration_risks() {
        assert!(source_may_hydrate(Path::new("/proc/self/status")));
    }

    #[cfg(windows)]
    use super::super::thumbnail_bridge::local_source_may_be_opened;
    use super::*;

    #[test]
    fn cloud_directories_are_not_junctions() {
        assert!(non_redirecting_tag(Some(0x9000_001a))); // CLOUD
        assert!(non_redirecting_tag(Some(0x9000_f01a))); // CLOUD_F
        assert!(!non_redirecting_tag(Some(0xa000_0003))); // MOUNT_POINT
        assert!(!non_redirecting_tag(Some(0xa000_000c))); // SYMLINK
        assert!(!non_redirecting_tag(Some(0)));
        assert!(!non_redirecting_tag(None));
    }

    #[cfg(windows)]
    #[test]
    fn cloud_placeholder_guard_blocks_thumbnail_for_synthetic_target_signal() {
        use std::os::windows::fs::symlink_file;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("placeholder.jpg");
        std::fs::write(&target, b"no content open in this test").unwrap();
        let link = directory.path().join("alias.jpg");
        if let Err(error) = symlink_file(Path::new("placeholder.jpg"), &link) {
            if error.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("skipping symbolic-link path check: {error}");
                return;
            }
            panic!("could not create test symbolic link: {error}");
        }

        let is_placeholder = |path: &Path| {
            source_is_cloud_placeholder_with(
                path,
                |candidate| {
                    if candidate == link {
                        Some((
                            windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
                            IO_REPARSE_TAG_SYMLINK,
                        ))
                    } else if candidate == target {
                        Some((FILE_ATTRIBUTE_RECALL_ON_OPEN, 0))
                    } else {
                        None
                    }
                },
                |candidate: &Path| std::fs::read_link(candidate),
                |_| false,
            )
        };

        let target_signal_detected = is_placeholder(&link);
        assert!(
            target_signal_detected,
            "target enumeration reports recall-on-open"
        );
        assert!(
            !local_source_may_be_opened(&link, |_| target_signal_detected),
            "the thumbnail source guard must reject the synthetic placeholder"
        );
    }

    #[cfg(windows)]
    #[test]
    fn cloud_placeholder_guard_checks_symbolic_link_target() {
        use std::os::windows::fs::symlink_file;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("photo.jpg");
        std::fs::write(&target, b"thumbnail source").unwrap();
        let link = directory.path().join("alias.jpg");
        if let Err(error) = symlink_file(Path::new("photo.jpg"), &link) {
            if error.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("skipping symbolic-link path check: {error}");
                return;
            }
            panic!("could not create test symbolic link: {error}");
        }

        assert!(!source_is_cloud_placeholder(&link));
    }

    #[cfg(windows)]
    #[test]
    fn extended_find_path_handles_drive_unc_and_dot_segments() {
        assert_eq!(
            extended_find_path(Path::new(r"C:\Users\..\photo.jpg")),
            std::ffi::OsString::from(r"\\?\C:\photo.jpg"),
        );
        assert_eq!(
            extended_find_path(Path::new(r"\\server\share\folder\photo.jpg")),
            std::ffi::OsString::from(r"\\?\UNC\server\share\folder\photo.jpg"),
        );
        assert_eq!(
            extended_find_path(Path::new(r"\\?\C:\Users\..\photo.jpg")),
            std::ffi::OsString::from(r"\\?\C:\photo.jpg"),
        );
    }

    #[test]
    fn thumbnail_cloud_placeholder_hydration_risk_classification() {
        assert!(!cloud_placeholder_stat_hydration_risk(0));
        assert!(cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        // The same bit is FILE_ATTRIBUTE_EA in stat metadata, not recall-on-open.
        assert!(!cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_OPEN
        ));
        assert!(cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_stat_hydration_risk(
            0x0000_0001 | 0x0000_0020
        ));

        // In enumeration data, recall-on-open is meaningful and should prevent
        // a thumbnail read even when recall-on-data-access is absent.
        assert!(cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_OPEN
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk(
            0x0000_0001 | 0x0000_0020
        ));
    }

    #[test]
    fn thumbnail_cloud_placeholder_state_hydration_risk_mapping() {
        // Only the partial-content flags add risk.
        assert!(!cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_NO_STATES
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIAL
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIAL | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK
        ));
        // INVALID has every bit set (including the partial-content bits) yet
        // must never add risk on its own.
        assert!(!cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_INVALID
        ));
        // Other state flags alone add no risk.
        assert!(!cloud_placeholder_state_hydration_risk(1)); // PLACEHOLDER
        assert!(!cloud_placeholder_state_hydration_risk(2)); // SYNC_ROOT
        assert!(!cloud_placeholder_state_hydration_risk(4)); // ESSENTIAL_PROP_PRESENT
        assert!(!cloud_placeholder_state_hydration_risk(8)); // IN_SYNC
        assert!(!cloud_placeholder_state_hydration_risk(8 | 1));
    }

    #[test]
    fn thumbnail_cloud_placeholder_enumeration_state_composition() {
        // Partial states classify as hydration risk even with clean recall bits.
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_PARTIAL),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK),
        ));
        // NO_STATES preserves the recall-bit outcome both ways.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        // INVALID never relaxes a recall-bit risk classification.
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            Some(CF_PLACEHOLDER_STATE_INVALID),
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_INVALID),
        ));
        // An unavailable CldApi leaves existing behavior unchanged.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0, None,
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            None,
        ));
    }

    #[test]
    fn cldapi_system_path_construction_never_falls_back_to_basename() {
        // Linux-testable half of the hardened CldApi resolution: the loader
        // only ever receives an absolute System32 path, and any failure maps
        // to `None` so the classifier keeps recall-bit behavior. The
        // `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` half runs only
        // on Windows and is provable only there (presence/absence of the
        // system API and its export).
        assert!(cldapi_system_dll_path_from_system_dir(&[]).is_none());
        assert!(cldapi_system_dll_path_from_system_dir(&[0]).is_none());

        let system: Vec<u16> = "C:\\Windows\\System32".encode_utf16().collect();
        let path = cldapi_system_dll_path_from_system_dir(&system).expect("system path joins");
        assert_eq!(path.last(), Some(&0));
        let without_nul = &path[..path.len() - 1];
        let tail: Vec<u16> = "cldapi.dll".encode_utf16().collect();
        assert!(without_nul.starts_with(&system));
        assert_eq!(without_nul[system.len()], b'\\' as u16);
        assert!(without_nul.ends_with(&tail));
        assert!(without_nul.len() > tail.len());

        let mut trailing = system.clone();
        trailing.push(b'\\' as u16);
        let joined = cldapi_system_dll_path_from_system_dir(&trailing).expect("trailing sep joins");
        let joined = &joined[..joined.len() - 1];
        assert!(joined.ends_with(&tail));
        assert!(!joined
            .windows(2)
            .any(|pair| pair == [b'\\' as u16, b'\\' as u16]));

        // Resolution failure preserves the recall-bit outcome exactly.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0, None
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            None,
        ));
    }

    #[test]
    fn thumbnail_dataless_flag_classification() {
        assert!(!dataless_hydration_risk(0));
        assert!(dataless_hydration_risk(SF_DATALESS));
        assert!(dataless_hydration_risk(SF_DATALESS | 0x0000_0001));
        // SF_SNAPSHOT and other BSD flags do not imply remote content.
        assert!(!dataless_hydration_risk(0x0020_0000));
        assert!(!dataless_hydration_risk(0x8000_0000));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_regular_local_file_is_not_a_cloud_placeholder() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("photo.jpg");
        std::fs::write(&path, b"content").unwrap();
        assert!(!source_is_cloud_placeholder(&path));
        assert!(!source_is_cloud_placeholder(
            &directory.path().join("missing.jpg")
        ));
    }
}
