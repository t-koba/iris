//! The bulk enumerator must report exactly what `std::fs::read_dir`
//! reports, with level-L1 facts for the entries hydration would stat.

use super::super::{macos_listing, RawEntryType};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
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

fn bulk_entries(path: &Path) -> BTreeMap<OsString, super::super::RawListEntry> {
    let mut dir = macos_listing::BulkDir::open(path.to_path_buf()).expect("bulk open");
    let mut entries = BTreeMap::new();
    loop {
        let mut batch = Vec::new();
        assert!(dir.read_batch(7, &mut batch).is_none(), "bulk read");
        if batch.is_empty() {
            break;
        }
        for entry in batch {
            let name = entry.path.file_name().expect("entry name").to_os_string();
            entries.insert(name, entry);
        }
    }
    entries
}

fn bulk_facts(path: &Path) -> BTreeSet<EntryFacts> {
    bulk_entries(path)
        .into_iter()
        .map(|(name, entry)| {
            let RawEntryType::Known { is_dir, is_symlink } = entry.entry_type else {
                panic!("bulk entry type is unknown");
            };
            (name, is_dir, is_symlink)
        })
        .collect()
}

#[test]
fn bulk_listing_matches_std_read_dir() {
    let root = TempDir::new().expect("temp dir");
    for name in ["plain.txt", "sp ace #1.bin", "naïve-目录.txt", ".hidden"] {
        std::fs::write(root.path().join(name), b"xx").expect("write");
    }
    let resource_fork_file = root.path().join("resource-fork.txt");
    std::fs::write(&resource_fork_file, b"data fork").expect("write data fork");
    let resource_fork = resource_fork_file.join("..namedfork").join("rsrc");
    std::fs::write(&resource_fork, b"resource fork bytes").expect("write resource fork");
    std::fs::create_dir(root.path().join("subdir")).expect("subdir");
    std::fs::write(root.path().join("subdir").join("nested.txt"), b"x").expect("nested");
    std::fs::create_dir(root.path().join("empty")).expect("empty dir");
    std::os::unix::fs::symlink("plain.txt", root.path().join("file-link")).expect("file link");
    std::os::unix::fs::symlink("subdir", root.path().join("dir-link")).expect("dir link");
    std::os::unix::fs::symlink("no-such-target", root.path().join("dangling-link"))
        .expect("dangling link");
    let fifo = std::process::Command::new("mkfifo")
        .arg(root.path().join("pipe"))
        .status()
        .expect("mkfifo");
    assert!(fifo.success(), "create fifo");
    // More entries than one page, so several fill rounds run.
    for index in 0..300 {
        std::fs::write(root.path().join(format!("bulk-{index:04}.dat")), b"x").expect("bulk file");
    }

    assert_eq!(bulk_facts(root.path()), std_entries(root.path()));
    assert!(std_entries(&root.path().join("empty")).is_empty());
    assert!(bulk_facts(&root.path().join("empty")).is_empty());

    let entries = bulk_entries(root.path());
    let plain = &entries[&OsString::from("plain.txt")];
    let metadata = std::fs::metadata(root.path().join("plain.txt")).expect("plain metadata");
    let attrs = plain
        .bulk_attrs
        .as_ref()
        .expect("plain file carries bulk facts");
    assert_eq!(attrs.size, Some(metadata.len()));
    assert_eq!(Some(attrs.mtime), metadata.modified().ok());

    let resource_fork_entry = &entries[&OsString::from("resource-fork.txt")];
    let resource_fork_attrs = resource_fork_entry
        .bulk_attrs
        .as_ref()
        .expect("resource-fork file carries bulk facts");
    let metadata = std::fs::metadata(&resource_fork_file).expect("data-fork metadata");
    assert!(
        std::fs::metadata(&resource_fork)
            .expect("resource-fork metadata")
            .len()
            > 0
    );
    assert_eq!(
        resource_fork_attrs.size,
        Some(metadata.len()),
        "bulk size matches the readable data fork, not data plus resource fork"
    );

    let subdir = &entries[&OsString::from("subdir")];
    let metadata = std::fs::metadata(root.path().join("subdir")).expect("dir metadata");
    let attrs = subdir
        .bulk_attrs
        .as_ref()
        .expect("directory carries bulk facts");
    assert_eq!(
        attrs.size, None,
        "directories report no size, like hydration"
    );
    assert_eq!(Some(attrs.mtime), metadata.modified().ok());

    for link in ["file-link", "dir-link", "dangling-link"] {
        let entry = &entries[&OsString::from(link)];
        assert!(
            entry.bulk_attrs.is_none(),
            "symlink {link} stays pending for the stat fallback"
        );
    }
}
