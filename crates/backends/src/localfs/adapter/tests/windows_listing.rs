//! The bulk enumerator must report exactly what `std::fs::read_dir` reports.

use super::super::{windows_listing, RawEntryType, LOCAL_LIST_PAGE_SIZE};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::time::Instant;
use tempfile::TempDir;

type EntryFacts = (OsString, bool, bool);

fn std_entries(path: &Path) -> BTreeSet<EntryFacts> {
    std::fs::read_dir(path)
        .expect("std read_dir")
        .map(|entry| {
            let entry = entry.expect("std entry");
            let file_type = entry.file_type().expect("std file type");
            (
                entry.file_name(),
                file_type.is_dir(),
                file_type.is_symlink(),
            )
        })
        .collect()
}

fn bulk_entries(path: &Path, batch_size: usize) -> BTreeSet<EntryFacts> {
    let mut dir = windows_listing::BulkDir::open(path.to_path_buf()).expect("bulk open");
    let mut entries = BTreeSet::new();
    loop {
        let mut batch = Vec::new();
        assert!(
            dir.read_batch(batch_size, &mut batch).is_none(),
            "bulk read"
        );
        if batch.is_empty() {
            break;
        }
        for entry in batch {
            let RawEntryType::Known { is_dir, is_symlink } = entry.entry_type else {
                panic!("bulk entry type is unknown");
            };
            let name = entry.path.file_name().expect("entry name").to_os_string();
            entries.insert((name, is_dir, is_symlink));
        }
    }
    entries
}

#[test]
fn bulk_listing_matches_std_read_dir() {
    let root = TempDir::new().expect("temp dir");
    for name in ["plain.txt", "sp ace #1.bin", "naïve-目录.txt", ".hidden"] {
        std::fs::write(root.path().join(name), b"x").expect("write");
    }
    std::fs::create_dir(root.path().join("subdir")).expect("subdir");
    std::fs::write(root.path().join("subdir").join("nested.txt"), b"x").expect("nested");
    std::fs::create_dir(root.path().join("empty")).expect("empty dir");
    // A junction needs no privilege and exercises the reparse-tag path:
    // std reports it as a symlink, not a directory, and so must the bulk reader.
    let junction = root.path().join("dir-link");
    let target = root.path().join("subdir");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&target)
        .status()
        .expect("mklink");
    assert!(status.success(), "create junction");
    let junction_facts = std_entries(root.path())
        .into_iter()
        .find(|(name, _, _)| name == "dir-link")
        .expect("junction listed by std");
    assert_eq!(
        (junction_facts.1, junction_facts.2),
        (false, true),
        "std reports the junction as a symlink, not a directory"
    );
    // A name that is not valid Unicode keeps its exact UTF-16 units.
    let native = OsString::from_wide(&[
        0x6e, 0x61, 0x74, 0x69, 0x76, 0x65, 0xd800, 0x2e, 0x74, 0x78, 0x74,
    ]);
    std::fs::write(root.path().join(&native), b"x").expect("native name");
    // More entries than one buffer holds, so several record calls run.
    for index in 0..1024 {
        std::fs::write(root.path().join(format!("bulk-{index:04}.dat")), b"x").expect("bulk file");
    }

    assert_eq!(bulk_entries(root.path(), 7), std_entries(root.path()));
    assert!(std_entries(&root.path().join("empty")).is_empty());
    assert!(bulk_entries(&root.path().join("empty"), 7).is_empty());

    // Evidence for the item, not a gate: the same directory through both.
    let started = Instant::now();
    let std_count = std_entries(root.path()).len();
    let std_time = started.elapsed();
    let started = Instant::now();
    let bulk_count = bulk_entries(root.path(), LOCAL_LIST_PAGE_SIZE).len();
    let bulk_time = started.elapsed();
    assert_eq!(std_count, bulk_count);
    println!("listing {std_count} entries: std {std_time:?}, bulk {bulk_time:?}");
}

#[test]
#[ignore = "manual 100k-entry Windows listing diagnostic; run via the dedicated workflow"]
fn bulk_listing_100k_diagnostic() {
    let root = TempDir::new().expect("temp dir");
    for index in 0..100_000 {
        std::fs::write(root.path().join(format!("entry-{index:06}.dat")), b"x")
            .expect("write benchmark entry");
    }

    let expected = std_entries(root.path());
    assert_eq!(bulk_entries(root.path(), LOCAL_LIST_PAGE_SIZE), expected);

    let started = Instant::now();
    let std_count = std_entries(root.path()).len();
    let std_time = started.elapsed();
    let started = Instant::now();
    let bulk_count = bulk_entries(root.path(), LOCAL_LIST_PAGE_SIZE).len();
    let bulk_time = started.elapsed();
    assert_eq!(std_count, bulk_count);
    println!("listing {std_count} entries: std {std_time:?}, bulk {bulk_time:?}");
}
