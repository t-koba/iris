use super::*;
use std::fs;

#[tokio::test]
async fn overwrite_distinguishes_empty_files_from_folders() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty");
    fs::write(&path, []).unwrap();
    let runtime = app_runtime();
    let source = runtime
        .object_ref_for_path(&path, &runtime.resolve_backend(&path))
        .unwrap();
    let conflict = runtime
        .conflict_metadata(
            &source,
            dir.path().to_str().unwrap(),
            &runtime.backend_error_guidance(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (conflict.source_size, conflict.destination_size),
        (Some(0), None)
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn native_name_ui_listing_cache_and_operations_refuse_lossy_alias() {
    use std::os::unix::ffi::OsStringExt;
    let temp = tempfile::tempdir().unwrap();
    let native = temp
        .path()
        .join(std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec()));
    let alias = temp.path().join("native-\u{fffd}.txt");
    fs::write(&native, b"A").unwrap();
    fs::write(&alias, b"replacement sibling B").unwrap();
    let runtime = app_runtime();
    let root = temp.path().to_str().unwrap();
    // Exercise the progressive L0 listing and its persistent directory snapshot.
    let entries = crate::update::helpers::read_directory_task(root.to_owned().into(), true)
        .await
        .unwrap();
    let cached = runtime.cached_directory_entries(root, true);
    for entries in [&entries, &cached] {
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, entries[1].name);
        assert_ne!(entries[0].object_ref.key, entries[1].object_ref.key);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.object_ref.local_path_is_lossy)
                .count(),
            1
        );
    }
    // L1 runtime enumeration must preserve the same refusal, not just the L0 path.
    let l1 = local_list_entry(
        native.clone(),
        "native-\u{fffd}.txt".into(),
        &runtime.backend_id_for_path(temp.path()),
        &runtime.stable_id_for_path(temp.path()),
    )
    .await;
    assert!(l1.object_ref.local_path_is_lossy);
    for object in [
        l1.object_ref,
        cached
            .iter()
            .find(|entry| entry.object_ref.local_path_is_lossy)
            .unwrap()
            .object_ref
            .clone(),
    ] {
        let expected = "local path cannot be represented losslessly as Unicode";
        assert!(runtime
            .stat_object(&object, &runtime.backend_error_guidance())
            .await
            .unwrap_err()
            .contains(expected));
        let updates = runtime
            .stat_objects(vec![object.clone()], &runtime.backend_error_guidance())
            .await;
        assert!(updates[0].1.as_ref().unwrap_err().contains(expected));
        assert!(runtime
            .materialize_object_for_open(&object)
            .await
            .unwrap_err()
            .contains(expected));
        assert!(runtime
            .rename_object(&object, "renamed.txt", &runtime.backend_error_guidance())
            .await
            .unwrap_err()
            .contains(expected));
        assert!(runtime
            .delete_objects(
                std::slice::from_ref(&object),
                false,
                &runtime.backend_error_guidance()
            )
            .await
            .unwrap_err()
            .contains(expected));
        assert!(runtime
            .ensure_safe_transfer_destination(&object, &temp.path().join("copy.txt"))
            .await
            .unwrap_err()
            .contains(expected));
        for is_move in [false, true] {
            let error = Arc::clone(runtime)
                .apply_pending_item(
                    JobId(9_900_002),
                    0,
                    PendingFileItem::new(
                        object.clone(),
                        temp.path().join("copy.txt").to_str().unwrap().into(),
                    ),
                    is_move,
                    ConflictResolution::Overwrite,
                    0,
                )
                .await
                .unwrap_err();
            assert!(error.message().contains(expected));
        }
        let id = JobId(9_900_001);
        assert!(runtime
            .persist_pending_job(
                &id,
                "native path refusal",
                &[PendingFileItem::new(
                    object,
                    temp.path().join("copy.txt").to_str().unwrap().into()
                )],
                false,
                false,
            )
            .unwrap_err()
            .contains(expected));
        assert!(runtime.job_store.load_job(&id).unwrap().is_none());
    }
    assert!(!temp.path().join("renamed.txt").exists());
    assert!(!temp.path().join("copy.txt").exists());
    assert_eq!(fs::read(native).unwrap(), b"A");
    assert_eq!(fs::read(alias).unwrap(), b"replacement sibling B");
}

#[cfg(unix)]
#[tokio::test]
async fn rename_object_refuses_dangling_local_symlink_destination() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let src_path = temp.path().join("src.txt");
    let dst_path = temp.path().join("dangling");
    let missing_target = temp.path().join("missing-target");
    fs::write(&src_path, b"source").expect("write source");
    symlink(&missing_target, &dst_path).expect("create dangling symlink");

    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId("local".to_string()),
            stable_id: StableId("src".to_string()),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: src_path.to_string_lossy().to_string(),
    };

    let error = app_runtime()
        .rename_object(&source, "dangling", &app_runtime().backend_error_guidance())
        .await
        .expect_err("rename must not replace a dangling symlink");
    assert!(error.contains("destination already exists"));
    assert_eq!(fs::read(&src_path).expect("read source"), b"source");
    assert_eq!(
        fs::read_link(&dst_path).expect("read dangling symlink"),
        missing_target
    );

    app_runtime()
        .rename_object(
            &source,
            "renamed.txt",
            &app_runtime().backend_error_guidance(),
        )
        .await
        .expect("rename to an unused sibling should succeed");
    assert_eq!(
        fs::read(temp.path().join("renamed.txt")).expect("read renamed source"),
        b"source"
    );
}

#[tokio::test]
async fn open_cache_reservation_skips_existing_entries_without_following_links() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("video.mp4");
    fs::write(&base, b"already open").unwrap();
    #[cfg(unix)]
    let dangling = {
        let path = temp.path().join("video (1).mp4");
        std::os::unix::fs::symlink(temp.path().join("missing-target"), &path).unwrap();
        path
    };

    let (reserved, _file) = reserve_open_cache_file(&base).await.unwrap();

    let expected = if cfg!(unix) {
        "video (2).mp4"
    } else {
        "video (1).mp4"
    };
    assert_eq!(reserved, temp.path().join(expected));
    assert_eq!(fs::read(&base).unwrap(), b"already open");
    #[cfg(unix)]
    assert!(fs::symlink_metadata(&dangling).unwrap().is_symlink());
}

#[tokio::test]
async fn rename_object_refuses_existing_local_destination() {
    let temp = tempfile::tempdir().expect("tempdir");
    let src_path = temp.path().join("src.txt");
    let dst_path = temp.path().join("dst.txt");
    fs::write(&src_path, b"source").expect("write source");
    fs::write(&dst_path, b"existing").expect("write destination");

    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId("local".to_string()),
            stable_id: StableId("src".to_string()),
        },
        parent_stable_id: Some(StableId("root".to_string())),
        display_path: src_path.to_string_lossy().to_string(),
    };

    let error = app_runtime()
        .rename_object(&source, "dst.txt", &app_runtime().backend_error_guidance())
        .await
        .expect_err("rename should fail on conflict");

    assert!(error.contains("destination already exists"));
    assert_eq!(fs::read(&src_path).expect("read source"), b"source");
    assert_eq!(fs::read(&dst_path).expect("read destination"), b"existing");
}
#[tokio::test]
async fn local_created_directory_listing_resolves_root_relative_display_path() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    let path = temp.path().join("created");
    let resolved = runtime.resolve_backend(&path);
    let object = runtime
        .create_transfer_directory(
            &resolved,
            &path,
            &ConflictResolution::Fail,
            &runtime.backend_error_guidance(),
        )
        .await
        .unwrap()
        .expect("directory created");
    assert!(Path::new(&object.display_path).is_relative());
    // A competing directory must not turn create-only into a merge.
    assert!(runtime
        .create_transfer_directory(
            &resolved,
            &path,
            &ConflictResolution::Fail,
            &runtime.backend_error_guidance()
        )
        .await
        .is_err());
    fs::write(path.join("child.txt"), b"child").unwrap();

    let children = runtime
        .list_directory_children(&object, &resolved)
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].name, "child.txt");
    assert_eq!(fs::read(path.join("child.txt")).unwrap(), b"child");
}

#[test]
fn drive_separator_names_are_preserved_for_dnd_and_recursive_transfer() {
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let runtime = app_runtime();
    let temp = tempfile::tempdir().unwrap();
    let local_dir = temp.path();
    let drive_backend = BackendId("google-drive:0123456789abcdef0123456789abcdef".to_string());
    let drive_display =
        "/__iris_remote__/google-drive:0123456789abcdef0123456789abcdef/Folder/Sales%2FEMEA"
            .to_string();
    let drive_ref = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: drive_backend.clone(),
            stable_id: StableId("slash-id".to_string()),
        },
        parent_stable_id: Some(StableId("folder-id".to_string())),
        display_path: drive_display.clone(),
    };
    // DnD top-level entries and recursive directory children share the same
    // ListEntry shape: raw Drive name plus an encoded safe display component.
    let dnd_entry = ListEntry::new(drive_ref.clone(), "Sales/EMEA".to_string(), false);
    let child_entry = ListEntry::new(drive_ref.clone(), "Sales/EMEA".to_string(), false);
    for source in [&dnd_entry.object_ref, &child_entry.object_ref] {
        let destination = runtime
            .transfer_destination_for_source(local_dir, source)
            .expect("Drive slash name must keep its safe display component");
        assert_eq!(destination, local_dir.join("Sales%2FEMEA"));
    }
    // Deriving a native destination from the raw separator name must stay rejected.
    assert!(runtime
        .resolve_backend(local_dir)
        .transfer_destination_path(local_dir, "Sales/EMEA")
        .is_err());
    // A missing final component must fail closed instead of falling back to "unknown".
    let missing = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: drive_backend,
            stable_id: StableId("slash-id".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    };
    let error = runtime
        .transfer_destination_for_source(local_dir, &missing)
        .expect_err("missing source component must fail closed");
    assert!(
        error.contains("no valid final component"),
        "unexpected error: {error}"
    );
}

mod delete_folder_trash_contract {
    use super::*;
    use async_trait::async_trait;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::capability::CapabilitySet;
    use iris_core_domain::types::error::BackendError;
    use iris_core_domain::types::list::{EntryNameOnly, ListCursor, ListPage, ListedEntry};
    use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId};
    use iris_core_domain::types::options::{
        ConflictResolution, CopyOptions, DeleteMode, MoveOptions,
    };
    use iris_core_domain::types::progress::ByteRange;
    use iris_core_domain::types::read_handle::ReadHandle;
    use iris_core_domain::types::session::BackendSession;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct TrashFolderProbe {
        trash_disabled: std::sync::atomic::AtomicBool,
        list_calls: AtomicUsize,
        delete_calls: Mutex<Vec<(String, &'static str)>>,
    }

    fn unsupported<T>() -> Result<T, BackendError> {
        Err(BackendError::Unsupported {
            operation: "test probe",
        })
    }

    #[async_trait]
    impl BackendAdapter for TrashFolderProbe {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            unsupported()
        }

        async fn list_names(
            &self,
            dir: &ObjectRef,
            _: Option<ListCursor>,
        ) -> Result<ListPage, BackendError> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ListPage {
                entries: vec![ListedEntry::NameOnly(EntryNameOnly {
                    object_ref: ObjectRef {
                        key: ObjectKey {
                            backend_id: dir.key.backend_id.clone(),
                            stable_id: StableId("child".into()),
                        },
                        parent_stable_id: Some(dir.key.stable_id.clone()),
                        display_path: format!("{}/child", dir.display_path),
                        context: None,
                        local_path_is_lossy: false,
                    },
                    name: "child".into(),
                    is_dir: false,
                    is_symlink: false,
                    is_type_known: true,
                    is_inaccessible: false,
                })],
                next_cursor: None,
            })
        }

        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            Ok(MetadataResult {
                level: MetadataLevel::L1,
                is_dir: object.key.stable_id.0 == "folder",
                is_type_known: true,
                size: None,
                mtime: None,
                ctime: None,
                content_type: None,
                etag: None,
            })
        }

        async fn read(
            &self,
            _: &ObjectRef,
            _: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            unsupported()
        }

        async fn write_object(
            &self,
            _: &ObjectRef,
            _: Vec<u8>,
            _: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            unsupported()
        }

        async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
            unsupported()
        }

        async fn copy(
            &self,
            _: &ObjectRef,
            _: &ObjectRef,
            _: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            unsupported()
        }

        async fn move_object(
            &self,
            _: &ObjectRef,
            _: &ObjectRef,
            _: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            unsupported()
        }

        async fn delete(
            &self,
            object: &ObjectRef,
            mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            let mode = match mode {
                DeleteMode::Trash => "trash",
                DeleteMode::Permanent => "permanent",
            };
            self.delete_calls
                .lock()
                .unwrap()
                .push((object.key.stable_id.0.clone(), mode));
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Delete,
            })
        }

        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            self.stat(object).await.map(|mut metadata| {
                metadata.level = level;
                metadata
            })
        }

        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            Ok(object.key.stable_id.clone())
        }

        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet {
                can_trash: !self.trash_disabled.load(Ordering::SeqCst),
                can_permanently_delete: true,
                ..CapabilitySet::default()
            }
        }
    }

    #[tokio::test]
    async fn trashes_remote_folder_as_one_recoverable_backend_operation() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("onedrive:test-account".into());
        let root_path = virtual_root_path(&backend_id);
        let adapter = Arc::new(TrashFolderProbe::default());
        runtime
            .registry
            .lock()
            .unwrap()
            .register(backend_id.clone(), adapter.clone());
        runtime
            .registered_backends
            .lock()
            .unwrap()
            .push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id: backend_id.clone(),
                root_path: root_path.clone(),
                kind: VolumeKind::OtherNetwork,
                display_name: "OneDrive delete probe".into(),
                root_stable_id: StableId("root".into()),
            });
        let folder = ObjectRef {
            key: ObjectKey {
                backend_id,
                stable_id: StableId("folder".into()),
            },
            parent_stable_id: Some(StableId("root".into())),
            display_path: root_path.join("folder").to_string_lossy().into_owned(),
            context: None,
            local_path_is_lossy: false,
        };

        assert_eq!(
            runtime.delete_modes(std::slice::from_ref(&folder)).unwrap(),
            DeleteModes {
                can_trash: true,
                can_permanently_delete: true,
            }
        );
        let guidance = runtime.backend_error_guidance();
        runtime
            .delete_objects(std::slice::from_ref(&folder), true, &guidance)
            .await
            .unwrap();

        adapter.trash_disabled.store(true, Ordering::SeqCst);
        assert!(runtime
            .delete_objects(&[folder], true, &guidance)
            .await
            .is_err());
        assert_eq!(adapter.list_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *adapter.delete_calls.lock().unwrap(),
            vec![("folder".into(), "trash")]
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn verified_move_refuses_a_replaced_recursive_result() {
    use iris_backends::localfs::verified_move::VerifiedMove;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("selected");
    fs::write(&path, b"original").unwrap();
    let runtime = app_runtime();
    let entry = local_list_entry(
        path.clone(),
        "selected".into(),
        &runtime.backend_id_for_path(&path),
        &runtime.stable_id_for_path(temp.path()),
    )
    .await;
    let resolved = runtime.resolve_backend(&path);
    let selected = runtime
        .source_object_ref(&entry.object_ref, &resolved)
        .unwrap();
    let open = || VerifiedMove::open(&resolved.root_path, &selected, Default::default());
    open().unwrap();
    fs::rename(&path, temp.path().join("other")).unwrap();
    fs::write(&path, b"replaced").unwrap();
    assert!(open().is_err());
}
