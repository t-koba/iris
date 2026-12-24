use super::*;

#[tokio::test]
async fn adapter_pin_rejects_missing_trusted_root_identity() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"data").unwrap();
    let file_id = super::stable_id::get_stable_id(&file).unwrap();
    let backend_id = BackendId("adapter-pin-missing-root".to_string());
    let missing = temp.path().join("missing-root");
    let adapter = LocalFsAdapter::new(missing.clone(), backend_id.clone());
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&missing.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "file".to_string(),
    };
    assert!(matches!(
        adapter.pin_move_source(&source).await,
        Err(iris_core_domain::types::error::BackendError::Unsupported {
            operation: "pin immutable move source without trusted root identity"
        })
    ));
}

#[tokio::test]
async fn adapter_pin_rejects_root_replacement_after_selection() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"selected-object").unwrap();
    let file_id = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let backend_id = BackendId("adapter-pin-root-replacement".to_string());
    // Adapter construction captures the root identity before replacement.
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    let moved_root = temp.path().join("original-root");
    fs::rename(&root, &moved_root).unwrap();
    fs::create_dir(&root).unwrap();
    // Keep the selected file's native identity intact while placing it under
    // a different root, isolating the root-identity check.
    fs::rename(moved_root.join("file"), root.join("file")).unwrap();
    assert_eq!(
        super::stable_id::get_stable_id(&root.join("file")).unwrap(),
        file_id
    );
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&root.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "file".to_string(),
    };
    assert!(adapter.pin_move_source(&source).await.is_err());
    assert_eq!(fs::read(root.join("file")).unwrap(), b"selected-object");
}

#[tokio::test]
async fn move_source_pin_captures_contextless_identity_through_lifecycle() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::{local_move_pin, native_file_context, native_file_id};
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use tokio::io::AsyncReadExt;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let contents: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
    let path = temp.path().join("file");
    fs::write(&path, &contents).unwrap();
    let expected_native = super::stable_id::get_stable_id(&path).unwrap();
    let backend_id = BackendId("pin-capture-lifecycle".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());

    // NTFS roots expose the pin lifecycle to cross-backend Move.
    assert!(adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    // Use the actual name-only listing ref: no native identity is present.
    let page = adapter
        .list_names(
            &ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId("root".into()),
                },
                parent_stable_id: None,
                display_path: String::new(),
            },
            None,
        )
        .await
        .expect("list source");
    let bare = page
        .entries
        .iter()
        .find(|entry| entry.name().name == "file")
        .expect("listed source")
        .name()
        .object_ref
        .clone();
    assert!(native_file_id(&bare).is_none());

    // Compare an explicit wrong identity before any successful pin is held, so
    // Windows share enforcement cannot mask the identity check.
    let bogus = ObjectRef {
        context: Some(native_file_context(StableId(format!(
            "wrong:{}",
            expected_native.0
        )))),
        ..bare.clone()
    };
    let mismatch = match adapter.pin_move_source(&bogus).await {
        Err(error) => error,
        Ok(_) => panic!("mismatched expected identity must fail closed"),
    };
    assert!(
        mismatch
            .to_string()
            .contains("move source identity changed"),
        "expected identity-specific refusal, got: {mismatch}"
    );

    let pinned = adapter
        .pin_move_source(&bare)
        .await
        .expect("contextless pin must capture the handle identity");
    let pin = local_move_pin(&pinned).expect("pinned context");
    assert_eq!(pin.stable_id, expected_native);
    assert_eq!(
        adapter
            .get_stable_id(&pinned)
            .await
            .expect("pinned stable id"),
        expected_native
    );

    // Stat and reads are served from the pinned handle.
    let metadata = adapter.stat(&pinned).await.expect("stat pinned");
    assert_eq!(metadata.size, Some(contents.len() as u64));
    let mut full = adapter.read(&pinned, None).await.expect("read pinned");
    let mut ranged = adapter
        .read(
            &pinned,
            Some(iris_core_domain::types::progress::ByteRange {
                offset: 123,
                length: Some(4096),
            }),
        )
        .await
        .expect("read pinned range");
    let mut bytes = Vec::new();
    let mut range_bytes = Vec::new();
    let (full_result, range_result) = tokio::join!(
        full.stream.read_to_end(&mut bytes),
        ranged.stream.read_to_end(&mut range_bytes),
    );
    full_result.expect("read pinned bytes");
    range_result.expect("read pinned range bytes");
    assert_eq!(bytes, contents);
    assert_eq!(range_bytes, contents[123..123 + 4096]);
    drop((full, ranged));

    // Delete removes only the pinned link by handle.
    adapter
        .delete_pinned_move_source(&pinned)
        .await
        .expect("delete pinned");
    assert!(
        fs::symlink_metadata(&path).is_err(),
        "pinned delete must remove the file"
    );
    // Release closes retained handles while the ref stays alive.
    adapter
        .release_move_source_pin(&pinned)
        .await
        .expect("release pinned");
    assert!(
        pin.is_fully_released(),
        "release must close file, chain and ancestors"
    );
}

#[tokio::test]
async fn adapter_pin_release_unblocks_rename_while_pin_alive() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::local_move_pin;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};
    require_temp_volume_is_ntfs(&tempfile::tempdir().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("file"), b"release-bytes").unwrap();
    let backend_id = BackendId("adapter-pin-release".to_string());
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    let file_id = super::stable_id::get_stable_id(&sub.join("file")).unwrap();
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(file_id.clone())),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&sub.join("file")),
            ),
        },
        parent_stable_id: None,
        display_path: "sub/file".to_string(),
    };
    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    let pin = local_move_pin(&pinned).expect("pin context").clone();
    // Reject stale selection metadata at pin time, before copy setup.
    let mut renamed = pinned.clone();
    renamed.display_path = "sub/other".into();
    assert!(adapter.pin_move_source(&renamed).await.is_err());
    let other_root = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id);
    assert!(other_root.pin_move_source(&pinned).await.is_err());
    let mut lossy = pinned.clone();
    lossy.local_path_is_lossy = true;
    assert!(adapter.pin_move_source(&lossy).await.is_err());
    let repinned = adapter.pin_move_source(&pinned).await.expect("re-pin");
    assert!(std::sync::Arc::ptr_eq(
        &pin,
        local_move_pin(&repinned).unwrap()
    ));
    assert!(!pin.is_fully_released());
    assert_eq!(pin.chain_len(), 2, "root + intermediate are retained");
    assert!(
        pin.ancestor_len() > 0,
        "ancestors above the configured root must be retained"
    );
    assert!(!pin.is_ancestors_released());
    assert!(fs::rename(&sub, root.join("sub-moved")).is_err());
    adapter.release_move_source_pin(&pinned).await.unwrap();
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert!(pin.is_fully_released());
    assert_eq!(pin.chain_len(), 0);
    assert_eq!(pin.ancestor_len(), 0);
    assert!(pin.is_ancestors_released());
    assert!(adapter.read(&pinned, None).await.is_err());
    // Both root and intermediate names can move after release while the
    // ObjectRef/Arc remains alive.
    let moved_root = temp.path().join("moved-root");
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("sub").join("file")).unwrap(),
        b"release-bytes"
    );
    fs::rename(&moved_root, &root).unwrap();
    fs::rename(&sub, root.join("sub-moved")).unwrap();
    assert_eq!(
        fs::read(root.join("sub-moved").join("file")).unwrap(),
        b"release-bytes"
    );
    fs::rename(root.join("sub-moved"), &sub).unwrap();
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"release-bytes");
    drop(pin);
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"release-bytes");
}

#[test]
fn production_pin_rejects_intermediate_symlink_and_releases_chain() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("outside");
    let moved_root = temp.path().join("moved-root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(root.join("file"), b"inside").unwrap();
    fs::write(target.join("child"), b"outside root").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let link = root.join("link");
    if let Err(error) = symlink_dir(&target, &link) {
        match error.raw_os_error().map(|code| code as u32) {
            Some(
                ERROR_PRIVILEGE_NOT_HELD
                | ERROR_ACCESS_DENIED
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_FUNCTION,
            ) => {
                println!("synthetic directory symlink unavailable: {error}");
                return;
            }
            _ => panic!("create synthetic directory symlink: {error}"),
        }
    }
    // Production component-wise pin must reject traversal through the
    // intermediate symlink (final-path remainder mismatch or reparse check).
    assert!(prod::pin_ntfs_regular_file(
        &root,
        Path::new("link/child"),
        &expected,
        Some(&trusted_root)
    )
    .is_err());
    // Failure releases every retained handle, including the root: a root
    // rename succeeds after the failed pin.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("link").join("child")).unwrap(),
        b"outside root"
    );
    assert_eq!(fs::read(moved_root.join("file")).unwrap(), b"inside");
    fs::rename(&moved_root, &root).unwrap();
}

// ---------------------------------------------------------------------------
// Adapter lifecycle over the production pin exposed to local NTFS moves.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn adapter_pin_lifecycle_serves_reads_and_blocks_mutations() {
    use crate::localfs::adapter::LocalFsAdapter;
    use crate::localfs::move_pin::local_move_pin;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::options::{
        ConflictResolution, CopyOptions, DeleteMode, MoveOptions,
    };

    require_temp_volume_is_ntfs(&tempfile::tempdir().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let root_probe = pin(temp.path()).expect("probe volume");
    if volume_filesystem_name(&root_probe).unwrap() != "NTFS" {
        println!("adapter pin lifecycle requires NTFS; skipping");
        return;
    }
    drop(root_probe);

    let backend_id = BackendId("adapter-pin".to_string());
    let adapter = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id.clone());
    let name = "source.txt";
    fs::write(temp.path().join(name), b"pinned-bytes").unwrap();
    let native = super::stable_id::get_stable_id(&temp.path().join(name)).unwrap();
    let path_key = StableId(iris_platform_integration::staging::encode_path(
        &temp.path().join(name),
    ));
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(native.clone())),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: path_key.clone(),
        },
        parent_stable_id: None,
        display_path: name.to_string(),
    };

    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    assert!(local_move_pin(&pinned).is_some());
    // The listed ref keeps a path-encoded entry key and leaves native
    // context absent; the pin source above supplies its identity explicitly.
    let listed = adapter
        .list_names(
            &iris_core_domain::types::object::ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: iris_core_domain::types::object::ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: super::stable_id::get_stable_id(temp.path()).unwrap(),
                },
                parent_stable_id: None,
                display_path: String::new(),
            },
            None,
        )
        .await
        .unwrap();
    let listed_source = listed
        .entries
        .iter()
        .find(|e| e.name().name == name)
        .expect("listed source")
        .name()
        .object_ref
        .clone();
    assert_eq!(
        listed_source.key.stable_id, path_key,
        "Windows list must use the path-encoded entry key"
    );
    assert!(
        super::move_pin::native_file_id(&listed_source).is_none(),
        "Windows list must leave native context absent in the name-only fast path"
    );
    // Stat/metadata/reads address the pinned handle.
    let stat = adapter.stat(&pinned).await.unwrap();
    assert_eq!(stat.size, Some(b"pinned-bytes".len() as u64));
    let metadata = adapter
        .get_metadata(
            &pinned,
            iris_core_domain::types::metadata::MetadataLevel::L1,
        )
        .await
        .unwrap();
    assert_eq!(metadata.size, Some(b"pinned-bytes".len() as u64));
    assert_eq!(adapter.get_stable_id(&pinned).await.unwrap(), native);
    // Full, range, sequential and concurrent streams are consumed with exact
    // bytes/lengths; positional reads give each stream an independent offset.
    {
        use tokio::io::AsyncReadExt;
        let mut full = adapter.read(&pinned, None).await.unwrap();
        assert_eq!(full.content_length, Some(b"pinned-bytes".len() as u64));
        assert!(full.content_range.is_none());
        let mut full_bytes = Vec::new();
        full.stream.read_to_end(&mut full_bytes).await.unwrap();
        assert_eq!(full_bytes, b"pinned-bytes");
        assert_eq!(full_bytes.len() as u64, full.content_length.unwrap());
    }
    {
        use tokio::io::AsyncReadExt;
        let mut ranged = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 1,
                    length: Some(2),
                }),
            )
            .await
            .unwrap();
        assert_eq!(ranged.content_length, Some(2));
        let content_range = ranged.content_range.as_ref().expect("reported range");
        assert_eq!(content_range.offset, 1);
        assert_eq!(content_range.length, Some(2));
        let mut range_bytes = Vec::new();
        ranged.stream.read_to_end(&mut range_bytes).await.unwrap();
        assert_eq!(range_bytes, b"inned-bytes"[..2]);
        assert_eq!(range_bytes.len() as u64, 2);
    }
    {
        use tokio::io::AsyncReadExt;
        let mut tail = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 10,
                    length: Some(8),
                }),
            )
            .await
            .unwrap();
        assert_eq!(tail.content_length, Some(2));
        let mut tail_bytes = Vec::new();
        tail.stream.read_to_end(&mut tail_bytes).await.unwrap();
        assert_eq!(tail_bytes, b"es");
    }
    {
        use tokio::io::AsyncReadExt;
        // The same pin shares a cursor, but its lock preserves independent offsets.
        let mut first = adapter.read(&pinned, None).await.unwrap();
        let mut second = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 7,
                    length: Some(5),
                }),
            )
            .await
            .unwrap();
        let mut a = Vec::new();
        let mut b = Vec::new();
        first.stream.read_to_end(&mut a).await.unwrap();
        second.stream.read_to_end(&mut b).await.unwrap();
        assert_eq!(a, b"pinned-bytes");
        assert_eq!(b, b"bytes");
    }
    {
        use tokio::io::AsyncReadExt;
        // Concurrent streams have independent offsets.
        let mut left = adapter.read(&pinned, None).await.unwrap();
        let mut right = adapter
            .read(
                &pinned,
                Some(iris_core_domain::types::progress::ByteRange {
                    offset: 0,
                    length: Some(6),
                }),
            )
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            async {
                let mut v = Vec::new();
                left.stream.read_to_end(&mut v).await.unwrap();
                v
            },
            async {
                let mut v = Vec::new();
                right.stream.read_to_end(&mut v).await.unwrap();
                v
            }
        );
        assert_eq!(a, b"pinned-bytes");
        assert_eq!(b, b"pinned");
    }

    // Mutable path operations on the pin fail closed.
    assert!(adapter
        .delete(&pinned, DeleteMode::Permanent)
        .await
        .is_err());
    assert!(adapter
        .write_object(&pinned, b"x".to_vec(), ConflictResolution::Overwrite)
        .await
        .is_err());
    let dst = ObjectRef {
        display_path: "dst.txt".to_string(),
        ..source.clone()
    };
    assert!(adapter
        .copy(
            &pinned,
            &dst,
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            }
        )
        .await
        .is_err());
    assert!(adapter
        .move_object(
            &pinned,
            &dst,
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            }
        )
        .await
        .is_err());
    assert!(adapter
        .set_mtime(&pinned, std::time::SystemTime::now())
        .await
        .is_err());

    // Release is idempotent; the live name is untouched.
    adapter.release_move_source_pin(&pinned).await.unwrap();
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert_eq!(fs::read(temp.path().join(name)).unwrap(), b"pinned-bytes");

    // Re-pin and delete only the pinned link after verification. POSIX
    // disposition removes the pinned link while a late hard link stays intact.
    let repinned = adapter.pin_move_source(&source).await.expect("re-pin");
    let alias = temp.path().join("late-alias");
    let hardlink_allowed = fs::hard_link(temp.path().join(name), &alias).is_ok();
    if hardlink_allowed {
        adapter
            .delete_pinned_move_source(&repinned)
            .await
            .expect("POSIX deletion removes only the pinned link");
        assert!(
            !temp.path().join(name).try_exists().unwrap(),
            "the pinned link should be removed"
        );
        assert_eq!(
            fs::read(&alias).unwrap(),
            b"pinned-bytes",
            "the concurrently created hard link must remain intact"
        );
        fs::remove_file(&alias).unwrap();
    } else {
        println!("late hard link creation was denied while pinned");
        adapter.delete_pinned_move_source(&repinned).await.unwrap();
        assert!(!temp.path().join(name).try_exists().unwrap());
    }
    // NTFS roots expose the pin lifecycle to cross-backend Move.
    assert!(adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);
}

#[tokio::test]
async fn adapter_pin_rejects_traversal_directories_and_wrong_backend() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let temp = tempfile::tempdir().unwrap();
    let root_probe = pin(temp.path()).expect("probe volume");
    if volume_filesystem_name(&root_probe).unwrap() != "NTFS" {
        println!("adapter pin rejection requires NTFS; skipping");
        return;
    }
    drop(root_probe);

    let backend_id = BackendId("adapter-pin-reject".to_string());
    let adapter = LocalFsAdapter::new(temp.path().to_path_buf(), backend_id.clone());
    fs::write(temp.path().join("file"), b"data").unwrap();
    fs::create_dir(temp.path().join("dir")).unwrap();
    let file_id = super::stable_id::get_stable_id(&temp.path().join("file")).unwrap();
    let dir_id = super::stable_id::get_stable_id(&temp.path().join("dir")).unwrap();
    let mk = |display: &str, stable: StableId| ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: stable,
        },
        parent_stable_id: None,
        display_path: display.to_string(),
    };
    // Traversal never reaches the handle.
    assert!(adapter
        .pin_move_source(&mk("../outside", file_id.clone()))
        .await
        .is_err());
    // Directories are not regular-file sources.
    assert!(adapter.pin_move_source(&mk("dir", dir_id)).await.is_err());
    // Wrong backend and lossy refs fail closed.
    let mut foreign = mk("file", file_id.clone());
    foreign.key.backend_id = BackendId("other".to_string());
    assert!(adapter.pin_move_source(&foreign).await.is_err());
    let mut lossy = mk("file", file_id);
    lossy.local_path_is_lossy = true;
    assert!(adapter.pin_move_source(&lossy).await.is_err());
    assert!(adapter.capabilities().can_pin_move_source);
}

#[tokio::test]
async fn adapter_pin_drop_releases_handles_without_explicit_release() {
    use crate::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let root = parent.join("root");
    let mid = root.join("mid");
    fs::create_dir_all(&mid).unwrap();
    let file = mid.join("file.txt");
    fs::write(&file, b"drop-cleanup").unwrap();

    let backend_id = BackendId("adapter-pin-drop-cleanup".to_string());
    let adapter = LocalFsAdapter::new(root.clone(), backend_id.clone());
    assert!(adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    let native = super::stable_id::get_stable_id(&file).unwrap();
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(native)),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: iris_core_domain::types::object::StableId(
                iris_platform_integration::staging::encode_path(&file),
            ),
        },
        parent_stable_id: None,
        display_path: "mid/file.txt".to_string(),
    };

    let pinned = adapter.pin_move_source(&source).await.expect("pin");
    assert!(adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);

    let file_moved = mid.join("file-moved.txt");
    let mid_moved = root.join("mid-moved");
    let moved_root = parent.join("moved-root");
    let parent_moved = temp.path().join("parent-moved");

    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&file, &file_moved).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned intermediate directory",
        fs::rename(&mid, &mid_moved).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned root",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned ancestor",
        fs::rename(&parent, &parent_moved).unwrap_err(),
    );
    assert!(!file_moved.try_exists().unwrap());
    assert!(!mid_moved.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!parent_moved.try_exists().unwrap());
    assert_eq!(fs::read(&file).unwrap(), b"drop-cleanup");

    // RAII cleanup: drop the pinned ref without an explicit release call.
    drop(pinned);

    fs::rename(&file, &file_moved).unwrap();
    assert_eq!(fs::read(&file_moved).unwrap(), b"drop-cleanup");
    fs::rename(&file_moved, &file).unwrap();

    fs::rename(&mid, &mid_moved).unwrap();
    assert!(mid_moved.join("file.txt").try_exists().unwrap());
    fs::rename(&mid_moved, &mid).unwrap();

    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("mid/file.txt")).unwrap(),
        b"drop-cleanup"
    );
    fs::rename(&moved_root, &root).unwrap();

    fs::rename(&parent, &parent_moved).unwrap();
    assert_eq!(
        fs::read(parent_moved.join("root/mid/file.txt")).unwrap(),
        b"drop-cleanup"
    );
    fs::rename(&parent_moved, &parent).unwrap();

    assert_eq!(fs::read(&file).unwrap(), b"drop-cleanup");
    assert!(!file_moved.try_exists().unwrap());
    assert!(!mid_moved.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!parent_moved.try_exists().unwrap());
    assert!(adapter.capabilities().can_pin_move_source);
    assert!(!adapter.capabilities().can_conditional_trash);
}
