use crate::segment::{IndexedKind, SegmentRecord};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkStats {
    pub visited_dirs: usize,
    pub skipped_hidden: usize,
    pub skipped_symlinks: usize,
    /// Entries or subdirectories that could not be read (permission denied, vanished mid-walk).
    pub skipped_unreadable: usize,

    pub cancelled: bool,
}

/// Visit records as they are discovered, without following links. A false
/// return from the visitor stops the walk, including in nested directories.
pub fn walk_local(
    root: &Path,
    include_hidden: bool,
    mut is_cancelled: impl FnMut() -> bool,
    mut visit: impl FnMut(SegmentRecord) -> bool,
) -> std::io::Result<WalkStats> {
    let mut stats = WalkStats::default();
    walk_dir(
        root,
        include_hidden,
        &mut stats,
        &mut is_cancelled,
        &mut visit,
    )?;
    Ok(stats)
}

fn walk_dir(
    root: &Path,
    include_hidden: bool,
    stats: &mut WalkStats,
    is_cancelled: &mut impl FnMut() -> bool,
    visit: &mut impl FnMut(SegmentRecord) -> bool,
) -> std::io::Result<()> {
    if is_cancelled() {
        stats.cancelled = true;
        return Ok(());
    }
    stats.visited_dirs += 1;
    for entry in fs::read_dir(root)? {
        if is_cancelled() {
            stats.cancelled = true;
            return Ok(());
        }
        let Ok(entry) = entry else {
            stats.skipped_unreadable += 1;
            continue;
        };
        let path = entry.path();
        let file_name = entry.file_name();
        if !include_hidden && is_hidden(&file_name.to_string_lossy()) {
            stats.skipped_hidden += 1;
            continue;
        }

        let Ok(metadata) = fs::symlink_metadata(&path) else {
            stats.skipped_unreadable += 1;
            continue;
        };
        if metadata.file_type().is_symlink() {
            stats.skipped_symlinks += 1;
            continue;
        }

        let is_dir = metadata.is_dir();
        if !visit(record_from_metadata(&path, &metadata)) {
            stats.cancelled = true;
            return Ok(());
        }
        if is_dir {
            // A subdirectory that cannot be opened is skipped, not fatal: one unreadable
            // folder must not discard the results of the whole tree. The root itself still
            // fails the walk when it cannot be read.
            if walk_dir(&path, include_hidden, stats, is_cancelled, visit).is_err() {
                stats.skipped_unreadable += 1;
            }
            if stats.cancelled {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn record_from_metadata(path: &Path, metadata: &fs::Metadata) -> SegmentRecord {
    let path_string = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path_string.clone());
    let kind = if metadata.is_file() || metadata.is_dir() {
        IndexedKind::for_path(path, metadata.is_dir())
    } else {
        IndexedKind::Other
    };
    SegmentRecord {
        native_locator: path
            .to_str()
            .is_none()
            .then(|| iris_platform_integration::staging::encode_path(path)),
        local_path_is_lossy: path.to_str().is_none(),
        path: path_string,
        name,
        size: if metadata.is_file() {
            metadata.len()
        } else {
            0
        },
        mtime_secs: system_time_to_secs(metadata.modified().unwrap_or(UNIX_EPOCH)),
        kind,
        width: None,
        height: None,
        capture_secs: None,
        capture_offset_min: None,
        camera: None,
        lens: None,
        gps_lat: None,
        gps_lon: None,
    }
}

pub fn system_time_to_secs(value: SystemTime) -> i64 {
    match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().min(i64::MAX as u64) as i64,
        Err(error) => -(error.duration().as_secs().min(i64::MAX as u64) as i64),
    }
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Listing {
        records: Vec<SegmentRecord>,
        stats: WalkStats,
    }
    fn collect(path: &Path) -> std::io::Result<Listing> {
        let mut records = Vec::new();
        let stats = walk_local(
            path,
            false,
            || false,
            |r| {
                records.push(r);
                true
            },
        )?;
        Ok(Listing { records, stats })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn walk_local_distinguishes_colliding_lossy_native_locators() {
        use iris_platform_integration::staging::encode_path;
        use std::collections::HashSet;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join(OsString::from_vec(b"a\xff.txt".to_vec()));
        let second = dir.path().join(OsString::from_vec(b"a\xfe.txt".to_vec()));
        let unicode = dir.path().join("a\u{FFFD}.txt");
        for path in [&first, &second, &unicode] {
            fs::write(path, b"same size and timestamp-independent identity").unwrap();
        }
        let records = collect(dir.path()).unwrap().records;
        assert_eq!(records.len(), 3);
        assert!(records
            .iter()
            .all(|record| record.path == unicode.to_str().unwrap()));
        let lossy = records
            .iter()
            .filter(|record| record.local_path_is_lossy)
            .collect::<Vec<_>>();
        assert_eq!(lossy.len(), 2);
        assert_ne!(lossy[0].native_locator, lossy[1].native_locator);
        let expected = HashSet::from([Some(encode_path(&first)), Some(encode_path(&second))]);
        assert_eq!(
            lossy
                .iter()
                .map(|record| record.native_locator.clone())
                .collect::<HashSet<_>>(),
            expected
        );
        assert!(lossy
            .iter()
            .all(|record| !record.native_locator.as_ref().unwrap().contains('\0')));
        assert!(records
            .iter()
            .find(|record| !record.local_path_is_lossy)
            .unwrap()
            .native_locator
            .is_none());
        let keys = records
            .iter()
            .map(|record| {
                (
                    record.path.clone(),
                    record.local_path_is_lossy,
                    record.native_locator.clone(),
                )
            })
            .collect::<HashSet<_>>();
        assert_eq!(keys.len(), 3);
        fs::remove_file(&first).unwrap();
        let remaining = collect(dir.path()).unwrap().records;
        assert_eq!(remaining.len(), 2);
        assert!(remaining
            .iter()
            .any(|record| record.native_locator == Some(encode_path(&second))));
        assert!(remaining
            .iter()
            .all(|record| record.native_locator != Some(encode_path(&first))));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn walk_local_preserves_lossy_marker() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path()
                .join(OsString::from_vec(b"native-\xff.txt".to_vec())),
            b"A",
        )
        .unwrap();
        fs::write(dir.path().join("native-\u{FFFD}.txt"), b"B").unwrap();
        fs::write(dir.path().join("日本語.txt"), b"Unicode").unwrap();
        let records = collect(dir.path()).unwrap().records;
        assert_eq!(records.len(), 3);
        let colliding = records
            .iter()
            .filter(|record| record.name == "native-\u{FFFD}.txt")
            .collect::<Vec<_>>();
        assert_eq!(colliding.len(), 2);
        assert_eq!(colliding[0].path, colliding[1].path);
        assert_ne!(
            colliding[0].local_path_is_lossy,
            colliding[1].local_path_is_lossy
        );
        assert!(
            !records
                .iter()
                .find(|record| record.name == "日本語.txt")
                .unwrap()
                .local_path_is_lossy
        );
    }

    #[test]
    fn walk_local_classifies_recursive_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("nested")).expect("nested");
        fs::write(dir.path().join("b.pdf"), b"pdf").expect("pdf");
        fs::write(dir.path().join("a.jpg"), b"jpg").expect("jpg");
        fs::write(dir.path().join("nested/c.mp4"), b"video").expect("video");

        let result = collect(dir.path()).expect("walk");
        let mut names = result
            .records
            .iter()
            .map(|record| (record.name.as_str(), record.kind))
            .collect::<Vec<_>>();

        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                ("a.jpg", IndexedKind::Image),
                ("b.pdf", IndexedKind::Pdf),
                ("c.mp4", IndexedKind::Video),
                ("nested", IndexedKind::Directory),
            ]
        );
        assert_eq!(result.stats.visited_dirs, 2);
    }

    #[test]
    fn walk_local_classifies_modern_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        for extension in ["avif", "heic", "jp2", "jxr", "jxl"] {
            fs::write(dir.path().join(format!("sample.{extension}")), b"fixture")
                .expect("modern image");
        }

        let result = collect(dir.path()).expect("walk");
        assert_eq!(result.records.len(), 5);
        assert!(result
            .records
            .iter()
            .all(|record| record.kind == IndexedKind::Image));
    }

    #[test]
    fn walk_stops_when_consumer_leaves() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", ".hidden"] {
            fs::write(dir.path().join(name), []).unwrap();
        }
        let mut seen = Vec::new();
        let stats = walk_local(
            dir.path(),
            false,
            || false,
            |record| {
                seen.push(record.name);
                false
            },
        )
        .unwrap();
        assert_eq!(seen.len(), 1);
        assert!(stats.cancelled);
        assert_eq!(collect(dir.path()).unwrap().stats.skipped_hidden, 1);
        let stats = walk_local(dir.path(), true, || true, |_| panic!("cancelled")).unwrap();
        assert!(stats.cancelled);
        assert_eq!(stats.visited_dirs, 0);
    }

    #[cfg(unix)]
    #[test]
    fn walk_local_skips_unreadable_directories() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("visible.txt"), b"v").expect("visible");
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).expect("locked");
        fs::write(locked.join("inside.txt"), b"i").expect("inside");
        let readable = dir.path().join("readable");
        fs::create_dir(&readable).expect("readable");
        fs::write(readable.join("nested.txt"), b"n").expect("nested");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        if fs::read_dir(&locked).is_ok() {
            // A privileged runner can still read the directory; nothing to observe.
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("restore");
            return;
        }

        let result = collect(dir.path()).expect("walk");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("restore");

        assert_eq!(result.stats.skipped_unreadable, 1);
        let names: Vec<&str> = result.records.iter().map(|r| r.name.as_str()).collect();
        assert!(names.contains(&"visible.txt"));
        assert!(names.contains(&"nested.txt"));
        assert!(names.contains(&"locked"));
        assert!(!names.contains(&"inside.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn walk_local_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        fs::write(outside.path().join("outside.pdf"), b"outside").expect("outside");
        symlink(outside.path(), dir.path().join("outside-link")).expect("symlink");

        let result = collect(dir.path()).expect("walk");

        assert!(result.records.is_empty());
        assert_eq!(result.stats.skipped_symlinks, 1);
    }
}
