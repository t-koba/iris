//! Directory-capability helpers for recursive downloads.
//!
//! The selected root and each descent are addressed relative to held `Dir`
//! handles, and child opens do not follow symlinks/reparse points. This prevents
//! remote-controlled names and link substitutions from redirecting operations
//! through a path. It is not a sandbox against local namespace changes: a
//! handle follows its directory inode if a local actor renames it outside the
//! selected tree, and subsequent writes follow that move.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

/// Validate a server-supplied directory entry as a single safe local path component.
///
/// SFTP listings are untrusted: parent components and `/` can escape the
/// download root on every supported host. Windows additionally treats `\` as
/// a separator and `:` as drive/alternate-stream syntax; reject those only
/// under Windows semantics so valid Unix filenames retain their full range.
///
/// Names containing U+FFFD are rejected on every host: `russh-sftp` decodes
/// filename bytes with lossy UTF-8, so invalid bytes and a literal U+FFFD are
/// indistinguishable and transfer paths cannot reliably address them.
///
/// A trailing ASCII dot/space is rejected only under Windows semantics: Win32
/// trims those suffixes, so `".. "` aliases `".."`. Unix preserves such names,
/// so they stay accepted there.
pub(super) fn validate_download_entry_name(name: &str) -> Result<(), String> {
    validate_download_entry_name_on(name, cfg!(windows))
}

/// Test hook for [`validate_download_entry_name`]: `windows` selects the
/// destination platform's path semantics so both rules can be tested on any host.
pub(super) fn validate_download_entry_name_on(name: &str, windows: bool) -> Result<(), String> {
    if name.is_empty() {
        return Err("entry name is empty".to_string());
    }
    if name == "." || name == ".." {
        return Err(format!("entry name {name:?} is a directory alias"));
    }
    if name.contains('\0') {
        return Err("entry name contains NUL".to_string());
    }
    if name.contains('\u{FFFD}') {
        return Err("entry name contains an unsupported U+FFFD character".to_string());
    }
    if name.contains('/') {
        return Err("entry name contains the SFTP path separator".to_string());
    }
    if windows && name.contains('\\') {
        return Err("entry name contains a Windows path separator".to_string());
    }
    // Windows drive and alternate data stream syntax is meaningful only on
    // Windows; Unix treats colon and backslash as ordinary filename characters.
    if windows && name.contains(':') {
        return Err("entry name contains a Windows drive/ADS separator".to_string());
    }
    // Win32 trims trailing dots/spaces, so `".. "`, `". "` or `"..."` would
    // alias directory aliases or empty names once written on Windows. Reject
    // them there; Unix keeps such distinct names.
    if windows && (name.ends_with('.') || name.ends_with(' ')) {
        return Err("entry name has a trailing dot/space reserved on Windows".to_string());
    }
    // Once the host's separators and rooted spellings have been rejected,
    // every remaining nonempty name is one normal component. Avoid the host
    // parser here so the test hook can faithfully model Unix names on Windows.
    Ok(())
}

fn cap_staging_name(prefix: &str) -> io::Result<String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    Ok(format!("{prefix}{:032x}", u128::from_ne_bytes(random)))
}

fn create_local_staging_file(
    dir: &cap_std::fs::Dir,
    prefix: &str,
    mode: u32,
) -> io::Result<(String, cap_std::fs::File)> {
    for _ in 0..8 {
        let name = cap_staging_name(prefix)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        match dir.open_with(&name, &options) {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique local staging name",
    ))
}

/// RAII guard removing an unpublished same-directory staging file. The local
/// file handle must be closed before removal (required on Windows): declare
/// this guard before the file handle so drop order closes the handle first.
pub(super) struct LocalStagingGuard<'a> {
    dir: &'a cap_std::fs::Dir,
    name: String,
    armed: bool,
}

impl<'a> LocalStagingGuard<'a> {
    fn new(dir: &'a cap_std::fs::Dir, name: String) -> Self {
        Self {
            dir,
            name,
            armed: true,
        }
    }

    pub(super) fn create(dir: &'a cap_std::fs::Dir) -> Result<(Self, tokio::fs::File), String> {
        let (name, file) = create_local_staging_file(dir, ".iris-sftp-", 0o600)
            .map_err(|error| format!("failed to create local staging file: {error}"))?;
        Ok((
            Self::new(dir, name),
            tokio::fs::File::from_std(file.into_std()),
        ))
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn publish(
        mut self,
        local_file: cap_std::fs::File,
        file_name: &OsStr,
    ) -> Result<(), String> {
        let parent_dir = self.dir;
        #[cfg(unix)]
        {
            let permissions = download_permissions_in_dir(parent_dir, file_name)
                .and_then(|permissions| local_file.set_permissions(permissions));
            permissions.map_err(|error| {
                format!(
                    "failed to set download permissions for {}: {error}",
                    file_name.to_string_lossy()
                )
            })?;
        }
        drop(local_file);
        parent_dir
            .rename(&self.name, parent_dir, file_name)
            .map_err(|error| format!("failed to publish local file {file_name:?}: {error}"))?;
        self.disarm();
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LocalStagingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

pub(super) fn open_local_directory(path: &Path) -> Result<cap_std::fs::Dir, String> {
    cap_std::fs::Dir::create_ambient_dir_all(path, cap_std::ambient_authority())
        .map_err(|error| format!("failed to create directory {}: {error}", path.display()))?;
    cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
        .map_err(|error| format!("failed to open directory {}: {error}", path.display()))
}

/// Resolve a recursive download's top-level destination as a single no-follow
/// child of its selected local parent, just like every descendant directory.
pub(super) fn open_local_download_root(path: &Path) -> Result<cap_std::fs::Dir, String> {
    let name = path.file_name().and_then(OsStr::to_str).ok_or_else(|| {
        format!(
            "download destination has no usable final component: {}",
            path.display()
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_dir = open_local_directory(parent)?;
    open_cap_child_dir(&parent_dir, name)
}

/// Create (if missing) and open a single validated child directory relative
/// to its held parent. The no-follow open is atomic with respect to the path
/// lookup, so a concurrent symlink replacement cannot redirect descent.
pub(super) fn open_cap_child_dir(
    parent: &cap_std::fs::Dir,
    name: &str,
) -> Result<cap_std::fs::Dir, String> {
    match parent.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!("failed to create directory {name:?}: {error}"));
        }
    }
    open_cap_directory_nofollow(parent, name)
}

pub(super) fn open_cap_directory_nofollow(
    parent: &cap_std::fs::Dir,
    name: &str,
) -> Result<cap_std::fs::Dir, String> {
    let parent_file = parent
        .try_clone()
        .map_err(|error| format!("failed to clone local directory capability: {error}"))?
        .into_std_file();
    let child =
        cap_primitives::fs::open_dir_nofollow(&parent_file, Path::new(name)).map_err(|error| {
            format!("failed to open local directory {name:?} without following symlinks: {error}")
        })?;
    Ok(cap_std::fs::Dir::from_std_file(child))
}

/// Unix permission selection without following a symlink: an existing regular
/// file contributes its rwx bits; otherwise an empty `0666` relative probe
/// lets the filesystem apply umask/directory defaults. Payload staging stays
/// private throughout transfer, and the probe is removed on every exit path.
#[cfg(unix)]
fn download_permissions_in_dir(
    dir: &cap_std::fs::Dir,
    name: &OsStr,
) -> std::io::Result<cap_std::fs::Permissions> {
    use cap_std::fs::PermissionsExt;

    match dir.symlink_metadata(name) {
        Ok(metadata) if metadata.is_file() => {
            return Ok(cap_std::fs::Permissions::from_mode(
                metadata.permissions().mode() & 0o777,
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let (probe_name, probe_handle) = create_local_staging_file(dir, ".iris-sftp-mode-", 0o666)?;
    let mut probe_guard = LocalStagingGuard::new(dir, probe_name.clone());
    let probe = probe_handle;
    let permissions = probe.metadata()?.permissions();
    drop(probe);
    dir.remove_file(&probe_name)?;
    probe_guard.disarm();
    Ok(permissions)
}
