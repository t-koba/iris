use crate::error::PlatformError;
use std::path::{Component, Path, PathBuf};

/// Path-root matching used for local mounts. On Windows, `canonicalize` may
/// turn drive or UNC prefixes into verbatim forms; treat those spellings as
/// the same root without rewriting the path used for I/O.
pub fn path_starts_with_root(path: &Path, root: &Path) -> bool {
    path.starts_with(root) || {
        #[cfg(windows)]
        {
            strip_equivalent_windows_prefix(path, root).is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

/// Returns the path under `root`, accepting Windows ordinary/verbatim spellings
/// of the same drive or UNC root while leaving the remaining components untouched.
pub fn strip_path_prefix(path: &Path, root: &Path) -> Result<PathBuf, std::path::StripPrefixError> {
    let error = match path.strip_prefix(root) {
        Ok(relative) => return Ok(relative.to_path_buf()),
        Err(error) => error,
    };

    #[cfg(windows)]
    if let Some(relative) = strip_equivalent_windows_prefix(path, root) {
        return Ok(relative);
    }

    Err(error)
}

#[cfg(windows)]
fn strip_equivalent_windows_prefix(path: &Path, root: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};

    fn same_unc_component(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};

        let left: Vec<u16> = left.encode_wide().collect();
        let right: Vec<u16> = right.encode_wide().collect();
        let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
        else {
            return false;
        };
        if left_len == 0 || right_len == 0 {
            return false;
        }

        // SMB path and share names are case-insensitive; compare with Windows' ordinal rules.
        // SAFETY: the owned UTF-16 buffers stay live for this synchronous call, and the lengths
        // are checked to fit i32 so the API reads only their initialized code units.
        unsafe {
            CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1)
                == CSTR_EQUAL
        }
    }

    fn same_windows_prefix(left: Prefix<'_>, right: Prefix<'_>) -> bool {
        match (left, right) {
            (Prefix::Disk(a), Prefix::Disk(b))
            | (Prefix::Disk(a), Prefix::VerbatimDisk(b))
            | (Prefix::VerbatimDisk(a), Prefix::Disk(b))
            | (Prefix::VerbatimDisk(a), Prefix::VerbatimDisk(b)) => a.eq_ignore_ascii_case(&b),
            (Prefix::UNC(a_server, a_share), Prefix::UNC(b_server, b_share))
            | (Prefix::UNC(a_server, a_share), Prefix::VerbatimUNC(b_server, b_share))
            | (Prefix::VerbatimUNC(a_server, a_share), Prefix::UNC(b_server, b_share))
            | (Prefix::VerbatimUNC(a_server, a_share), Prefix::VerbatimUNC(b_server, b_share)) => {
                same_unc_component(a_server, b_server) && same_unc_component(a_share, b_share)
            }
            _ => false,
        }
    }

    let mut path_components = path.components();
    let mut root_components = root.components();
    let (Some(Component::Prefix(path_prefix)), Some(Component::Prefix(root_prefix))) =
        (path_components.next(), root_components.next())
    else {
        return None;
    };
    if !same_windows_prefix(path_prefix.kind(), root_prefix.kind()) {
        return None;
    }

    for root_component in root_components {
        if path_components.next()? != root_component {
            return None;
        }
    }

    let mut relative = PathBuf::new();
    for component in path_components {
        relative.push(component.as_os_str());
    }
    Some(relative)
}

/// Resolves `child` under `parent`, rejecting paths that escape it (directory traversal).
pub fn ensure_within(parent: &Path, child: &Path) -> Result<PathBuf, PlatformError> {
    let resolved = resolve_within(parent, child)?;
    if resolved.starts_with(parent) {
        Ok(resolved)
    } else {
        Err(PlatformError::Path {
            message: format!("path {} escapes root {}", child.display(), parent.display()),
        })
    }
}

/// Logical resolution without canonicalize, so it also works for paths that do not exist yet.
fn resolve_within(parent: &Path, child: &Path) -> Result<PathBuf, PlatformError> {
    let mut result = parent.to_path_buf();
    for component in child.components() {
        match component {
            Component::Normal(c) => result.push(c),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.starts_with(parent) || result == parent {
                    return Err(PlatformError::Path {
                        message: format!(
                            "path {} escapes root {}",
                            child.display(),
                            parent.display()
                        ),
                    });
                }
                result.pop();
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(PlatformError::Path {
                    message: format!("absolute path not allowed: {}", child.display()),
                });
            }
        }
    }
    Ok(result)
}

/// Form a sibling candidate without checking its availability; the mutation must enforce that.
pub fn numbered_sibling_path(path: &Path, index: u64) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    path.with_file_name(format!("{stem} ({index}){ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_within_normal() {
        let parent = Path::new("/home/user/data");
        let child = Path::new("subdir/file.txt");
        let result = resolve_within(parent, child).unwrap();
        assert_eq!(result, PathBuf::from("/home/user/data/subdir/file.txt"));
    }

    #[test]
    fn test_resolve_within_traversal_rejected() {
        let parent = Path::new("/home/user/data");
        let child = Path::new("../../etc/passwd");
        assert!(resolve_within(parent, child).is_err());
    }

    #[test]
    fn test_resolve_within_curdir() {
        let parent = Path::new("/home/user/data");
        let child = Path::new("./subdir/./file.txt");
        let result = resolve_within(parent, child).unwrap();
        assert_eq!(result, PathBuf::from("/home/user/data/subdir/file.txt"));
    }

    #[test]
    fn test_resolve_within_absolute_rejected() {
        let parent = Path::new("/home/user/data");
        let child = Path::new("/etc/passwd");
        assert!(resolve_within(parent, child).is_err());
    }
}
