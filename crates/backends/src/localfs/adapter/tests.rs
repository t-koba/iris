use super::*;
use tempfile::TempDir;

mod listing_paths;
#[cfg(target_os = "macos")]
mod macos_listing;
mod native_paths;
mod staged_writes;
#[cfg(windows)]
mod windows_listing;

fn root_ref(backend_id: &BackendId) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId("root".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    }
}

fn file_ref(backend_id: &BackendId, name: &str) -> ObjectRef {
    ObjectRef {
        display_path: name.into(),
        ..root_ref(backend_id)
    }
}

#[cfg(all(any(unix, windows), not(target_os = "macos")))]
async fn native_name_fixture() -> (TempDir, LocalFsAdapter, ObjectRef, PathBuf, PathBuf) {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec())
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[110, 97, 116, 105, 118, 101, 45, 0xd800, 46, 116, 120, 116])
    };
    let root = TempDir::new().unwrap();
    let native = root.path().join(name);
    let alias = root.path().join("native-\u{fffd}.txt");
    std::fs::write(&native, b"A").unwrap();
    std::fs::write(&alias, b"replacement sibling B").unwrap();
    let id = BackendId("native-names".into());
    let adapter = LocalFsAdapter::new(root.path().into(), id.clone());
    let entries = adapter
        .list_names(&root_ref(&id), None)
        .await
        .unwrap()
        .entries;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name().name, entries[1].name().name);
    assert_ne!(
        entries[0].name().object_ref.key,
        entries[1].name().object_ref.key
    );
    let object = entries
        .iter()
        .find(|entry| entry.name().object_ref.local_path_is_lossy)
        .unwrap()
        .name()
        .object_ref
        .clone();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.name().object_ref.local_path_is_lossy)
            .count(),
        1
    );
    (root, adapter, object, native, alias)
}

#[cfg(any(unix, windows))]
fn assert_native_refusal<T>(result: Result<T, BackendError>) {
    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "local path cannot be represented losslessly as Unicode"
        })
    ));
}

async fn create_flat_files(root: &Path, count: usize) {
    for index in 0..count {
        let path = root.join(format!("file-{index:04}.txt"));
        fs::write(path, b"x").await.expect("write synthetic file");
    }
}

#[tokio::test]
async fn range_read_reports_only_bytes_available_at_eof() {
    use iris_core_domain::types::progress::ByteRange;
    use tokio::io::AsyncReadExt;

    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("short.bin"), b"short").unwrap();
    let id = BackendId("range-eof".into());
    let adapter = LocalFsAdapter::new(temp.path().to_path_buf(), id.clone());
    let object = file_ref(&id, "short.bin");

    let mut handle = adapter
        .read(
            &object,
            Some(ByteRange {
                offset: 3,
                length: Some(8),
            }),
        )
        .await
        .unwrap();
    assert_eq!(handle.content_length, Some(2));
    let mut bytes = Vec::new();
    handle.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"rt");
}
