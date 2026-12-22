use super::*;

/// Creates at `dst` a symlink with the same target as `link`. An existing file or link at `dst`
/// is replaced only with explicit overwrite authorization; a directory is never removed.
pub(super) fn recreate_symlink(link: &Path, dst: &Path, overwrite: bool) -> std::io::Result<()> {
    let target = std::fs::read_link(link)?;
    recreate_symlink_with(
        dst,
        overwrite,
        |destination| {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, destination)
            }
            #[cfg(windows)]
            {
                // Windows needs to know the kind; creating links needs Developer Mode or elevation.
                if std::fs::metadata(link).is_ok_and(|metadata| metadata.is_dir()) {
                    std::os::windows::fs::symlink_dir(&target, destination)
                } else {
                    std::os::windows::fs::symlink_file(&target, destination)
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = (&target, destination);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "symlinks are unsupported on this platform",
                ))
            }
        },
        |staged, destination| std::fs::rename(staged, destination),
    )
}

/// `create` must atomically create a new link or leave its path untouched on error, just
/// like the platform symlink APIs. In particular, AlreadyExists never grants ownership.
pub(super) fn recreate_symlink_with(
    dst: &Path,
    overwrite: bool,
    create: impl Fn(&Path) -> std::io::Result<()>,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if overwrite {
        match std::fs::symlink_metadata(dst) {
            Ok(existing) if existing.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "a directory already exists at the destination",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let parent = dst
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Without explicit Overwrite, creation itself atomically rejects any occupied entry.
    if !overwrite {
        return create(dst);
    }

    static NEXT_LINK: AtomicU64 = AtomicU64::new(0);
    let staged = loop {
        let candidate = parent.join(format!(
            ".iris-link-{}-{}",
            std::process::id(),
            NEXT_LINK.fetch_add(1, Ordering::Relaxed)
        ));
        match create(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    // Same-filesystem replace-rename: Unix rename / Windows MoveFileExW with
    // REPLACE_EXISTING (via std). If Windows refuses replacement (e.g. a sharing lock
    // or directory link), fail closed, never unlink or move the original aside. This
    // avoids a fallible backup/restore window altogether. A directory racing with
    // our earlier check also cannot be replaced by a non-directory link on Unix.
    match replace(&staged, dst) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Only this successfully created entry belongs to us; never remove a collision.
            remove_symlink_sync(&staged)?;
            // A conflicting entry must not turn a failed commit into target-copy fallback.
            if std::fs::symlink_metadata(dst).is_ok() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    error,
                ))
            } else {
                Err(error)
            }
        }
    }
}

pub(super) fn remove_symlink_sync(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if cfg!(windows) => std::fs::remove_dir(path).map_err(|_| error),
        result => result,
    }
}

/// Removes the link, never what it points to (Windows directory links need `remove_dir`).
pub(super) async fn remove_symlink(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if cfg!(windows) => tokio::fs::remove_dir(path).await.map_err(|_| error),
        result => result,
    }
}
