use crate::segment::{IndexedKind, SegmentRecord};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkOptions {
    pub recursive: bool,
    pub include_hidden: bool,
    pub max_entries: Option<usize>,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            include_hidden: false,
            max_entries: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkStats {
    pub visited_dirs: usize,
    pub skipped_hidden: usize,
    pub skipped_symlinks: usize,
    /// Entries or subdirectories that could not be read (permission denied, vanished mid-walk).
    pub skipped_unreadable: usize,
    pub truncated: bool,
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WalkResult {
    pub records: Vec<SegmentRecord>,
    pub stats: WalkStats,
}

pub fn walk_local<C>(
    root: &Path,
    options: &WalkOptions,
    mut is_cancelled: C,
) -> std::io::Result<WalkResult>
where
    C: FnMut() -> bool,
{
    let mut result = WalkResult {
        records: Vec::new(),
        stats: WalkStats::default(),
    };
    walk_dir(root, options, &mut result, &mut is_cancelled)?;
    result.records.sort_by(|lhs, rhs| lhs.path.cmp(&rhs.path));
    Ok(result)
}

fn walk_dir<C>(
    root: &Path,
    options: &WalkOptions,
    result: &mut WalkResult,
    is_cancelled: &mut C,
) -> std::io::Result<()>
where
    C: FnMut() -> bool,
{
    if result.stats.truncated || result.stats.cancelled {
        return Ok(());
    }
    if is_cancelled() {
        result.stats.cancelled = true;
        return Ok(());
    }
    result.stats.visited_dirs += 1;
    for entry in fs::read_dir(root)? {
        if is_cancelled() {
            result.stats.cancelled = true;
            return Ok(());
        }
        let Ok(entry) = entry else {
            result.stats.skipped_unreadable += 1;
            continue;
        };
        let path = entry.path();
        let file_name = entry.file_name();
        if !options.include_hidden && is_hidden(&file_name.to_string_lossy()) {
            result.stats.skipped_hidden += 1;
            continue;
        }

        let Ok(metadata) = fs::symlink_metadata(&path) else {
            result.stats.skipped_unreadable += 1;
            continue;
        };
        if metadata.file_type().is_symlink() {
            result.stats.skipped_symlinks += 1;
            continue;
        }

        let is_dir = metadata.is_dir();
        result.records.push(record_from_metadata(&path, &metadata));
        if reached_limit(options, result) {
            result.stats.truncated = true;
            return Ok(());
        }
        if is_dir && options.recursive {
            // A subdirectory that cannot be opened is skipped, not fatal: one unreadable
            // folder must not discard the results of the whole tree. The root itself still
            // fails the walk when it cannot be read.
            if walk_dir(&path, options, result, is_cancelled).is_err() {
                result.stats.skipped_unreadable += 1;
            }
        }
    }
    Ok(())
}

fn reached_limit(options: &WalkOptions, result: &WalkResult) -> bool {
    options
        .max_entries
        .is_some_and(|max_entries| result.records.len() >= max_entries)
}

fn record_from_metadata(path: &Path, metadata: &fs::Metadata) -> SegmentRecord {
    let path_string = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path_string.clone());
    let kind = IndexedKind::for_path(path, metadata.is_dir());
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
        content_signature: None,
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

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn walk_local_distinguishes_colliding_lossy_native_locators() {
        use crate::reconcile::{reconcile_segment, ReconcileStats};
        use crate::segment::Segment;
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
        let records = walk_local(dir.path(), &WalkOptions::default(), || false)
            .unwrap()
            .records;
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

        let inserted = reconcile_segment(&Segment::default(), records.clone());
        assert_eq!(
            inserted.stats,
            ReconcileStats {
                inserted: 3,
                ..ReconcileStats::default()
            }
        );
        assert_eq!(inserted.segment.records().len(), 3);
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = cache_dir.path().join("colliding.idx");
        fs::write(&cache, inserted.segment.to_bytes().unwrap()).unwrap();
        let restored = Segment::read(&cache).unwrap();
        assert_eq!(restored, inserted.segment);

        // A fresh rescan must preserve both locators, not reuse one colliding record twice.
        let fresh = reconcile_segment(&restored, records);
        assert_eq!(
            fresh.stats,
            ReconcileStats {
                unchanged: 3,
                ..ReconcileStats::default()
            }
        );
        assert_eq!(fresh.segment, restored);
        fs::remove_file(&first).unwrap();
        let remaining = walk_local(dir.path(), &WalkOptions::default(), || false)
            .unwrap()
            .records;
        let removed = reconcile_segment(&restored, remaining);
        assert_eq!(
            removed.stats,
            ReconcileStats {
                removed: 1,
                unchanged: 2,
                ..ReconcileStats::default()
            }
        );
        assert_eq!(removed.segment.records().len(), 2);
        assert!(removed
            .segment
            .records()
            .iter()
            .any(|record| record.native_locator == Some(encode_path(&second))));
        assert!(removed
            .segment
            .records()
            .iter()
            .all(|record| record.native_locator != Some(encode_path(&first))));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn walk_local_preserves_lossy_marker_through_cache_and_reconcile() {
        use crate::reconcile::{reconcile_segment, ReconcileStats};
        use crate::segment::Segment;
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
        let records = walk_local(dir.path(), &WalkOptions::default(), || false)
            .unwrap()
            .records;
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

        let segment = Segment::new(records.clone());
        let cache_path = dir.path().join("root.idx");
        fs::write(&cache_path, segment.to_bytes().unwrap()).unwrap();
        let restored = Segment::read(&cache_path).unwrap();
        assert_eq!(restored, segment);
        let reconciled = reconcile_segment(&restored, records.clone());
        assert_eq!(reconciled.segment, segment);
        assert_eq!(
            reconciled.stats,
            ReconcileStats {
                unchanged: 3,
                ..ReconcileStats::default()
            }
        );

        // Both directions must count deletion even though the display path remains.
        for removed_lossy in [false, true] {
            let remaining = records
                .iter()
                .filter(|record| {
                    record.name == "日本語.txt" || record.local_path_is_lossy != removed_lossy
                })
                .cloned()
                .collect::<Vec<_>>();
            let result = reconcile_segment(&restored, remaining.clone());
            assert_eq!(
                result.stats,
                ReconcileStats {
                    unchanged: 2,
                    removed: 1,
                    ..ReconcileStats::default()
                }
            );
            assert_eq!(result.segment.records(), remaining);
            let reinserted = reconcile_segment(&result.segment, records.clone());
            assert_eq!(reinserted.segment, segment);
            assert_eq!(
                reinserted.stats,
                ReconcileStats {
                    unchanged: 2,
                    inserted: 1,
                    ..ReconcileStats::default()
                }
            );
        }
    }

    #[test]
    fn cache_and_reconcile_preserve_colliding_lossy_native_locators() {
        use crate::reconcile::{reconcile_segment, ReconcileStats};
        use crate::segment::Segment;

        let records = ["native-first", "native-second"]
            .into_iter()
            .map(|locator| SegmentRecord {
                native_locator: Some(locator.into()),
                path: "a\u{FFFD}.txt".into(),
                local_path_is_lossy: true,
                name: "a\u{FFFD}.txt".into(),
                size: 1,
                mtime_secs: 0,
                kind: IndexedKind::File,
                width: None,
                height: None,
                capture_secs: None,
                capture_offset_min: None,
                camera: None,
                lens: None,
                gps_lat: None,
                gps_lon: None,
                content_signature: None,
            })
            .collect::<Vec<_>>();
        let segment = Segment::new(records.clone());
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("colliding.idx");
        fs::write(&cache_path, segment.to_bytes().unwrap()).unwrap();
        let restored = Segment::read(&cache_path).unwrap();
        assert_eq!(restored.records(), records);

        let inserted = reconcile_segment(&Segment::default(), records.clone());
        assert_eq!(
            inserted.stats,
            ReconcileStats {
                inserted: 2,
                ..ReconcileStats::default()
            }
        );
        assert_eq!(inserted.segment, restored);

        let remaining = [records[1].clone()];
        let removed = reconcile_segment(&restored, remaining.clone());
        assert_eq!(
            removed.stats,
            ReconcileStats {
                removed: 1,
                unchanged: 1,
                ..ReconcileStats::default()
            }
        );
        assert_eq!(removed.segment.records(), remaining);
    }

    #[test]
    fn walk_local_classifies_and_sorts_recursive_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("nested")).expect("nested");
        fs::write(dir.path().join("b.pdf"), b"pdf").expect("pdf");
        fs::write(dir.path().join("a.jpg"), b"jpg").expect("jpg");
        fs::write(dir.path().join("nested/c.mp4"), b"video").expect("video");

        let result = walk_local(dir.path(), &WalkOptions::default(), || false).expect("walk");
        let names = result
            .records
            .iter()
            .map(|record| (record.name.as_str(), record.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                ("a.jpg", IndexedKind::Image),
                ("b.pdf", IndexedKind::Pdf),
                ("nested", IndexedKind::Directory),
                ("c.mp4", IndexedKind::Video),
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

        let result = walk_local(dir.path(), &WalkOptions::default(), || false).expect("walk");
        assert_eq!(result.records.len(), 5);
        assert!(result
            .records
            .iter()
            .all(|record| record.kind == IndexedKind::Image));
    }

    #[test]
    fn walk_local_skips_hidden_and_respects_non_recursive_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("nested")).expect("nested");
        fs::write(dir.path().join(".secret.pdf"), b"hidden").expect("hidden");
        fs::write(dir.path().join("nested/c.pdf"), b"nested").expect("nested file");

        let result = walk_local(
            dir.path(),
            &WalkOptions {
                recursive: false,
                include_hidden: false,
                max_entries: None,
            },
            || false,
        )
        .expect("walk");

        assert_eq!(
            result
                .records
                .iter()
                .map(|record| record.name.as_str())
                .collect::<Vec<_>>(),
            vec!["nested"]
        );
        assert_eq!(result.stats.skipped_hidden, 1);
        assert_eq!(result.stats.visited_dirs, 1);
    }

    #[test]
    fn walk_local_stops_at_entry_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("a.txt"), b"a").expect("a");
        fs::write(dir.path().join("b.txt"), b"b").expect("b");

        let result = walk_local(
            dir.path(),
            &WalkOptions {
                max_entries: Some(1),
                ..Default::default()
            },
            || false,
        )
        .expect("walk");

        assert_eq!(result.records.len(), 1);
        assert!(result.stats.truncated);
        assert!(!result.stats.cancelled);
    }

    #[test]
    fn walk_local_can_cancel_before_reading_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("a.txt"), b"a").expect("a");

        let result = walk_local(dir.path(), &WalkOptions::default(), || true).expect("walk");

        assert!(result.records.is_empty());
        assert_eq!(result.stats.visited_dirs, 0);
        assert!(result.stats.cancelled);
        assert!(!result.stats.truncated);
    }

    #[test]
    fn walk_local_can_cancel_between_directory_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("a.txt"), b"a").expect("a");
        fs::write(dir.path().join("b.txt"), b"b").expect("b");
        let mut checks = 0;

        let result = walk_local(dir.path(), &WalkOptions::default(), || {
            checks += 1;
            checks > 1
        })
        .expect("walk");

        assert!(result.records.is_empty());
        assert_eq!(result.stats.visited_dirs, 1);
        assert!(result.stats.cancelled);
        assert!(!result.stats.truncated);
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

        let result = walk_local(dir.path(), &WalkOptions::default(), || false).expect("walk");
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

        let result = walk_local(dir.path(), &WalkOptions::default(), || false).expect("walk");

        assert!(result.records.is_empty());
        assert_eq!(result.stats.skipped_symlinks, 1);
    }
}
