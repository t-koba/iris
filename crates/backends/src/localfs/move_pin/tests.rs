use super::*;
use std::sync::{Arc, Mutex};

#[test]
fn relative_validation_rejects_traversal_and_absolute() {
    assert!(validate_relative_components(Path::new("a/b.txt")).is_ok());
    assert!(validate_relative_components(Path::new("")).is_err());
    assert!(validate_relative_components(Path::new("..")).is_err());
    assert!(validate_relative_components(Path::new("../a")).is_err());
    assert!(validate_relative_components(Path::new("a/../b")).is_err());
    // `CurDir` normalizes away in `components()` and stays within root.
    assert!(validate_relative_components(Path::new("a/./b")).is_ok());
    #[cfg(not(windows))]
    assert!(validate_relative_components(Path::new(r"a:b\c/.")).is_ok());
    #[cfg(windows)]
    assert!(validate_relative_components(Path::new("C:\\a")).is_err());
    #[cfg(not(windows))]
    assert!(validate_relative_components(Path::new("/a")).is_err());
}

#[test]
fn join_validated_relative_builds_native_entry_key() {
    // Regression for Windows forward-slash display paths: the entry key
    // must be rebuilt component-wise so `sub/file` encodes to the same
    // native path produced by directory listings, not to a mixed
    // `root.join("sub/file")` form.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let entry = join_validated_relative(root, Path::new("sub/file")).unwrap();
    assert_eq!(entry, root.join("sub").join("file"));
    // Forward-slash and single-component forms converge on the native
    // entry; traversal, absolute and empty inputs fail closed.
    assert!(join_validated_relative(root, Path::new("../outside")).is_err());
    assert!(join_validated_relative(root, Path::new("")).is_err());
    #[cfg(windows)]
    {
        assert!(join_validated_relative(root, Path::new("C:\\a")).is_err());
        assert_eq!(
            join_validated_relative(root, Path::new("sub\\file")).unwrap(),
            root.join("sub").join("file"),
        );
    }
    #[cfg(not(windows))]
    {
        assert!(join_validated_relative(root, Path::new("/a")).is_err());
    }
}

#[test]
fn recovery_requires_raw_physical_sibling_paths() {
    let root = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\";
    let id = recovery_name(123);
    let retained = format!(r"{root}saved\{id}");
    let valid = |original: &str, saved: &str| {
        validate_recovery_locations(Path::new(original), Path::new(saved), &id).is_ok()
    };
    assert!(recovery_path(Path::new(root), true).is_ok());
    let original = format!("{root}原本");
    assert!(valid(&original, &retained));
    assert!(!valid(&original, &format!(r"{root}saved\other")));
    assert!(!valid(&original, &format!(r"{root}other\saved\{id}")));
    for tail in [
        "", ".", "..", "x\0", "x:y", "x::$DATA", r"\x", r"x\", r"a\\x", r"a\.\x", r"a\..\x",
        r"a:b\x", "a/x",
    ] {
        assert!(!valid(&format!("{root}{tail}"), &retained), "{tail:?}");
        assert!(
            !valid(&original, &format!(r"{root}{tail}\{id}")),
            "{tail:?}"
        );
    }
}

#[test]
fn move_requires_a_volume_guid_directory() {
    for path in [
        r"C:\file",
        r"\\.\C:\file",
        r"\\?\GLOBALROOT\Device\file",
        r"\\server\share\file",
        r"\\?\UNC\server\share\file",
        r"\\?\Z:\file",
        r"\\?\Volume{}\file",
        r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdeg}\file",
        r"\\?\Volume{01234567889ab-cdef-0123-456789abcdef}\file",
        r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
    ] {
        assert!(volume_guid_root(path).is_err(), "{path}");
    }
}

#[test]
fn final_path_containment_is_case_insensitive_with_separator() {
    let root = "\\\\?\\C:\\root";
    let file = "\\\\?\\C:\\ROOT\\sub\\file.txt";
    let remainder = final_path_remainder(root, file).unwrap();
    assert!(remainder.eq_ignore_ascii_case("sub\\file.txt"));
    assert!(remainder_matches_relative(
        remainder,
        Path::new("sub/file.txt")
    ));
    assert!(!remainder_matches_relative(
        remainder,
        Path::new("sub/other.txt")
    ));
    assert!(final_path_remainder(root, "\\\\?\\C:\\other\\file.txt").is_none());
    assert!(final_path_remainder(root, root).is_none());
    // Prefix without separator must not match (`root2` is not inside `root`).
    assert!(final_path_remainder(root, "\\\\?\\C:\\root2\\file.txt").is_none());
}

#[test]
fn final_path_remainder_handles_trailing_separator_and_rejects_degenerate() {
    assert_eq!(
        final_path_remainder("C:/root/", "C:/root/sub/file.txt"),
        Some("sub/file.txt")
    );
    assert_eq!(
        final_path_remainder("C:/root", "C:/root/sub/file.txt"),
        Some("sub/file.txt")
    );
    assert!(final_path_remainder("C:/root", "C:/root").is_none());
    assert!(final_path_remainder("C:/root", "C:/root/").is_none());
    assert!(final_path_remainder("C:/root/", "C:/root/").is_none());
    assert!(final_path_remainder("C:/root", "C:/root//file").is_none());
    assert!(final_path_remainder("C:/root/", "C:/root//file").is_none());
    assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root\\\\file").is_none());
    assert!(final_path_remainder("C:/root", "C:/root2/file").is_none());
    assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root2\\file").is_none());
    assert_eq!(final_path_remainder("C:/ROOT/", "c:/root/sub"), Some("sub"));
    assert_eq!(
        final_path_remainder("\\\\?\\C:\\", "\\\\?\\C:\\file.txt"),
        Some("file.txt")
    );
    assert_eq!(
        final_path_remainder("\\\\?\\C:\\root\\", "\\\\?\\C:\\root\\sub\\file.txt"),
        Some("sub\\file.txt")
    );
    assert!(final_path_remainder("\\\\?\\C:\\", "\\\\?\\C:\\").is_none());
    assert!(final_path_remainder("\\\\?\\C:\\root", "\\\\?\\C:\\root\\").is_none());
}

#[test]
fn ntfs_gate_accepts_only_ntfs() {
    assert!(is_ntfs_filesystem_name("NTFS"));
    assert!(!is_ntfs_filesystem_name("FAT32"));
    assert!(!is_ntfs_filesystem_name("ReFS"));
    assert!(!is_ntfs_filesystem_name("exFAT"));
    assert!(!is_ntfs_filesystem_name(""));
}

#[test]
fn remainder_mismatch_catches_resolved_reparse_name() {
    // A link `root\link -> root\target` resolving inside the root still
    // changes the final name; the remainder will not match the request.
    let root = "\\\\?\\C:\\root";
    let resolved = "\\\\?\\C:\\root\\target\\child";
    let remainder = final_path_remainder(root, resolved).unwrap();
    assert!(!remainder_matches_relative(
        remainder,
        Path::new("link/child")
    ));
    assert!(remainder_matches_relative(
        remainder,
        Path::new("target/child")
    ));
}

#[tokio::test]
async fn positional_reader_serves_full_range_and_sequential_with_exact_bytes() {
    use tokio::io::AsyncReadExt;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bytes.bin");
    let bytes: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
    std::fs::write(&path, &bytes).unwrap();

    // Full read.
    let file = std::fs::File::open(&path).unwrap();
    let len = file.metadata().unwrap().len();
    let mut reader = PinnedPositionalReader::new(file, 0, len, Arc::new(Mutex::new(())));
    let mut full = Vec::new();
    reader.read_to_end(&mut full).await.unwrap();
    assert_eq!(full, bytes);
    assert_eq!(full.len() as u64, len);

    // Range read with explicit offset/length.
    let file = std::fs::File::open(&path).unwrap();
    let mut ranged = PinnedPositionalReader::new(file, 100, 50, Arc::new(Mutex::new(())));
    let mut part = Vec::new();
    ranged.read_to_end(&mut part).await.unwrap();
    assert_eq!(part, bytes[100..150]);
    assert_eq!(part.len(), 50);

    // Cloned handles share Windows' cursor, so independent logical offsets
    // use the same lock around each seek/read operation.
    let base = std::fs::File::open(&path).unwrap();
    let first_clone = base.try_clone().unwrap();
    let second_clone = base.try_clone().unwrap();
    drop(base);
    let read_cursor_lock = Arc::new(Mutex::new(()));
    let mut first = PinnedPositionalReader::new(first_clone, 0, 16, Arc::clone(&read_cursor_lock));
    let mut second = PinnedPositionalReader::new(second_clone, 16, 16, read_cursor_lock);
    let mut a = Vec::new();
    let mut b = Vec::new();
    first.read_to_end(&mut a).await.unwrap();
    second.read_to_end(&mut b).await.unwrap();
    assert_eq!(a, bytes[..16]);
    assert_eq!(b, bytes[16..32]);
}

#[tokio::test]
async fn positional_readers_have_independent_concurrent_offsets() {
    use tokio::io::AsyncReadExt;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("concurrent.bin");
    let bytes: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &bytes).unwrap();

    let base = std::fs::File::open(&path).unwrap();
    let file_a = base.try_clone().unwrap();
    let file_b = base.try_clone().unwrap();
    let total = base.metadata().unwrap().len();
    drop(base);
    let read_cursor_lock = Arc::new(Mutex::new(()));
    let mut reader_a = PinnedPositionalReader::new(file_a, 0, total, Arc::clone(&read_cursor_lock));
    let mut reader_b =
        PinnedPositionalReader::new(file_b, 1024, 512, Arc::clone(&read_cursor_lock));
    let (out_a, out_b) = tokio::join!(
        async {
            let mut v = Vec::new();
            reader_a.read_to_end(&mut v).await.unwrap();
            v
        },
        async {
            let mut v = Vec::new();
            reader_b.read_to_end(&mut v).await.unwrap();
            v
        }
    );
    assert_eq!(out_a, bytes);
    assert_eq!(out_b, bytes[1024..1536]);
    assert_eq!(out_a.len() as u64, total);
    assert_eq!(out_b.len(), 512);

    // Interleaved small reads also advance independent logical offsets.
    let base = std::fs::File::open(&path).unwrap();
    let file_c = base.try_clone().unwrap();
    let file_d = base.try_clone().unwrap();
    let read_cursor_lock = Arc::new(Mutex::new(()));
    let mut reader_c = PinnedPositionalReader::new(file_c, 0, 8, Arc::clone(&read_cursor_lock));
    let mut reader_d = PinnedPositionalReader::new(file_d, 8, 8, read_cursor_lock);
    let mut buf_c = [0u8; 3];
    let mut buf_d = [0u8; 3];
    reader_c.read_exact(&mut buf_c).await.unwrap();
    reader_d.read_exact(&mut buf_d).await.unwrap();
    assert_eq!(&buf_c, &bytes[..3]);
    assert_eq!(&buf_d, &bytes[8..11]);
    let mut rest_c = Vec::new();
    let mut rest_d = Vec::new();
    reader_c.read_to_end(&mut rest_c).await.unwrap();
    reader_d.read_to_end(&mut rest_d).await.unwrap();
    assert_eq!(rest_c, bytes[3..8]);
    assert_eq!(rest_d, bytes[11..16]);
}

#[cfg(unix)]
#[test]
fn file_ext_read_at_does_not_change_shared_cursor() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::FileExt;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cursor.bin");
    let bytes = b"0123456789abcdef";
    {
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
    }
    let file = std::fs::File::open(&path).unwrap();
    let mut probe = file.try_clone().unwrap();
    probe.seek(SeekFrom::Start(10)).unwrap();
    let mut direct = [0u8; 4];
    file.read_at(&mut direct, 2).unwrap();
    assert_eq!(&direct, b"2345");
    let mut cursor_buf = [0u8; 1];
    probe.read_exact(&mut cursor_buf).unwrap();
    assert_eq!(&cursor_buf, b"a");
}
