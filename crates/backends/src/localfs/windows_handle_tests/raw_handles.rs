use super::*;

#[test]
fn temp_fixture_volume_is_ntfs() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
}

#[tokio::test]
async fn writable_mapping_after_origin_handle_close_refuses_file_pin() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::error::BackendError;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let assert_denied = |operation: &str, result: Result<ObjectRef, BackendError>| {
        let error = match result {
            Err(BackendError::Internal(error)) => error.downcast::<io::Error>().unwrap(),
            Err(error) => panic!("{operation}: unexpected error: {error}"),
            Ok(_) => panic!("{operation}: pin unexpectedly succeeded"),
        };
        assert_mutation_denied(operation, *error);
    };

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("mapped-source");
    let initial = b"original-content";
    fs::write(&path, initial).unwrap();

    let backend_id = BackendId("mapped-source".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let source = ObjectRef {
        context: Some(super::move_pin::native_file_context(
            super::stable_id::get_stable_id(&path).unwrap(),
        )),
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id,
            stable_id: StableId(iris_platform_integration::staging::encode_path(&path)),
        },
        parent_stable_id: None,
        display_path: "mapped-source".into(),
    };
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    assert_denied(
        "pin source with a share-all writer",
        adapter.pin_move_source(&source).await,
    );

    let mapping = WritableMapping::new(&writer, initial.len()).unwrap();
    drop(writer);
    assert_denied(
        "pin source with only a live writable mapping",
        adapter.pin_move_source(&source).await,
    );

    // Prove the mapping remains a real writer after the source handle closes and
    // after the pin attempt; no source removal is requested by this probe.
    mapping.overwrite(b"mapped---content").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"mapped---content");
    drop(mapping);

    let pinned = adapter
        .pin_move_source(&source)
        .await
        .expect("pin after unmap");
    adapter.release_move_source_pin(&pinned).await.unwrap();
    assert!(super::move_pin::local_move_pin(&pinned)
        .unwrap()
        .is_fully_released());
    assert!(path.try_exists().unwrap());
}

#[test]
fn file_pin_excludes_writers_rename_and_unlink() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let renamed = temp.path().join("renamed");
    fs::write(&path, b"original").unwrap();

    // The writer grants all sharing, so the conflict is with the pin's FILE_SHARE_READ.
    let writer = || {
        OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)
    };
    let existing_writer = writer().unwrap();
    assert_win32_error(pin(&path).unwrap_err(), ERROR_SHARING_VIOLATION);
    drop(existing_writer);

    let held = pin(&path).unwrap();
    let tag = attribute_tag(&held);
    assert_eq!(
        tag.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY),
        0
    );
    assert_eq!(tag.ReparseTag, 0);
    assert_win32_error(writer().unwrap_err(), ERROR_SHARING_VIOLATION);
    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&path, &renamed).unwrap_err(),
    );
    assert!(!renamed.try_exists().unwrap());
    assert_mutation_denied("unlink pinned file", fs::remove_file(&path).unwrap_err());
    mark_file_for_deletion(&held).unwrap();
    drop(held); // FileDispositionInfo takes effect on close.
    assert!(!path.try_exists().unwrap());
}

#[test]
fn file_disposition_does_not_follow_a_reused_path() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let moved = temp.path().join("moved");
    fs::write(&path, b"original").unwrap();

    // Unlike the strict pin, this control handle shares DELETE so the original
    // can move and its old name can be reused before requesting disposition.
    let mut held = open_for_disposition(&path, FILE_SHARE_READ | FILE_SHARE_DELETE).unwrap();
    fs::rename(&path, &moved).unwrap();
    File::create_new(&path)
        .unwrap()
        .write_all(b"replacement")
        .unwrap();
    let mut bytes = Vec::new();
    held.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");

    mark_file_for_deletion(&held).unwrap();
    drop(held);
    assert!(!moved.try_exists().unwrap());
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[test]
fn existing_hard_links_are_visible_by_handle_and_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let alias = temp.path().join("alias");
    fs::write(&path, b"linked").unwrap();
    fs::hard_link(&path, &alias).unwrap();

    let held = pin(&path).unwrap();
    let links = link_count(&held);
    assert_eq!(links, 2);
    assert_eq!(
        require_single_link(links).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    drop(held); // Never request disposition on this fixture.
    assert_eq!(fs::read(&path).unwrap(), b"linked");
    assert_eq!(fs::read(&alias).unwrap(), b"linked");
}

#[test]
fn hard_link_creation_while_pinned_is_observable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    let alias = temp.path().join("late-alias");
    fs::write(&path, b"linked").unwrap();

    let held = pin(&path).unwrap();
    require_single_link(link_count(&held)).unwrap();
    match fs::hard_link(&path, &alias) {
        Ok(()) => {
            println!("hard link creation while pinned was allowed");
            let links = link_count(&held);
            assert_eq!(links, 2);
            assert_eq!(
                require_single_link(links).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        Err(error) => {
            println!("hard link creation while pinned was denied: {error}");
            assert_mutation_denied("create hard link", error);
            assert!(!alias.try_exists().unwrap());
            require_single_link(link_count(&held)).unwrap();
            drop(held);
            fs::hard_link(&path, &alias).unwrap();
        }
    }
    assert_eq!(fs::read(&alias).unwrap(), b"linked");
}

#[test]
fn posix_disposition_removes_only_pinned_link_after_late_hard_link() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("original");
    let alias = temp.path().join("late-alias");
    fs::write(&path, b"linked").unwrap();

    let held = pin(&path).unwrap();
    require_single_link(link_count(&held)).unwrap();
    fs::hard_link(&path, &alias).unwrap();
    assert_eq!(link_count(&held), 2);

    mark_for_posix_deletion(&held).unwrap();
    drop(held);

    assert!(
        !path.try_exists().unwrap(),
        "the pinned link should be removed"
    );
    assert_eq!(
        fs::read(&alias).unwrap(),
        b"linked",
        "the concurrently created hard link must remain intact"
    );
}

#[test]
fn directory_pin_preserves_children_during_rename_and_disposition() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let nested = parent.join("nested");
    let child = nested.join("child");
    let renamed = nested.join("renamed");
    fs::create_dir_all(&nested).unwrap();
    fs::write(&child, b"child").unwrap();

    let parent_pin = pin(&parent).unwrap();
    let nested_pin = pin(&nested).unwrap();
    let tag = attribute_tag(&nested_pin);
    assert_eq!(
        tag.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT),
        FILE_ATTRIBUTE_DIRECTORY
    );
    assert_eq!(tag.ReparseTag, 0);

    // The pins grant only FILE_SHARE_READ, so the child rename may be blocked
    // on some builds and allowed on others. Either outcome must leave the
    // child intact; only its path may differ.
    match fs::rename(&child, &renamed) {
        Ok(()) => {
            println!("child rename while the directory was pinned was allowed");
            assert!(!child.try_exists().unwrap());
            assert_eq!(fs::read(&renamed).unwrap(), b"child");
            // Reusing the old child name must not give the directory handle a
            // path to delete replacement content.
            let replacement_live = match File::create_new(&child) {
                Ok(mut file) => {
                    println!("replacement creation after rename was allowed");
                    file.write_all(b"replacement").unwrap();
                    drop(file);
                    true
                }
                Err(error) => {
                    println!("replacement creation after rename was denied: {error}");
                    assert_mutation_denied("create replacement child", error);
                    assert!(!child.try_exists().unwrap());
                    false
                }
            };
            log_nonempty_disposition_attempt("renamed child", &nested_pin);
            drop(nested_pin);
            drop(parent_pin);
            assert_eq!(
                fs::read(&renamed).unwrap(),
                b"child",
                "handle disposition must not discard the moved child"
            );
            if replacement_live {
                assert_eq!(
                    fs::read(&child).unwrap(),
                    b"replacement",
                    "handle disposition must not discard replacement content"
                );
                fs::remove_file(&child).unwrap();
            }
            assert!(
                nested.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            assert!(parent.try_exists().unwrap());
            fs::remove_file(&renamed).unwrap();
        }
        Err(error) => {
            println!("child rename while the directory was pinned was denied: {error}");
            assert_mutation_denied("rename child while directory is pinned", error);
            assert!(!renamed.try_exists().unwrap());
            assert_eq!(fs::read(&child).unwrap(), b"child");
            log_nonempty_disposition_attempt("blocked rename", &nested_pin);
            drop(nested_pin);
            drop(parent_pin);
            assert_eq!(
                fs::read(&child).unwrap(),
                b"child",
                "blocked rename must leave child data in place"
            );
            assert!(
                nested.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            fs::remove_file(&child).unwrap();
        }
    }
    assert!(!child.try_exists().unwrap());
    assert!(!renamed.try_exists().unwrap());
}

#[test]
fn empty_directories_can_be_disposed_bottom_up_by_handle() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let nested = parent.join("nested");
    fs::create_dir_all(&nested).unwrap();

    let nested_pin = pin(&nested).unwrap();
    mark_for_deletion(&nested_pin).unwrap();
    drop(nested_pin);
    assert!(!nested.try_exists().unwrap());

    let parent_pin = pin(&parent).unwrap();
    mark_for_deletion(&parent_pin).unwrap();
    drop(parent_pin);
    assert!(!parent.try_exists().unwrap());
}

#[test]
fn late_child_creation_cannot_be_lost_to_directory_disposition() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("directory");
    let child = path.join("late-child");
    fs::create_dir(&path).unwrap();

    let held = pin(&path).unwrap();
    match File::create_new(&child) {
        Ok(mut file) => {
            println!("child creation while the directory was pinned was allowed");
            file.write_all(b"late child").unwrap();
            drop(file);
            log_nonempty_disposition_attempt("late child", &held);
            drop(held);
            assert_eq!(
                fs::read(&child).unwrap(),
                b"late child",
                "handle disposition must not discard a late child"
            );
            assert!(
                path.try_exists().unwrap(),
                "handle disposition must not remove a nonempty directory"
            );
            // Leave fixture cleanup to TempDir: a successful disposition may
            // have made the directory delete-pending until the child is gone.
        }
        Err(error) => {
            println!("child creation while the directory was pinned was denied: {error}");
            assert_mutation_denied("create child", error);
            assert!(!child.try_exists().unwrap());
            drop(held);
            assert!(path.try_exists().unwrap());
        }
    }
}

#[test]
fn pinned_directory_chain_blocks_renaming_its_path_components() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let nested = root.join("nested");
    let moved_root = temp.path().join("moved-root");
    let moved_nested = root.join("moved-nested");
    fs::create_dir_all(&nested).unwrap();

    let expected_root = super::stable_id::get_stable_id(&root).unwrap();
    let expected_nested = super::stable_id::get_stable_id(&nested).unwrap();
    let pins = pin_directory_chain(&root, Path::new("nested")).unwrap();
    assert_eq!(
        super::stable_id::get_stable_id_from_handle(pins[0].as_handle()).unwrap(),
        expected_root
    );
    assert_eq!(
        super::stable_id::get_stable_id_from_handle(pins[1].as_handle()).unwrap(),
        expected_nested
    );
    assert_mutation_denied(
        "rename pinned root directory",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    assert_mutation_denied(
        "rename pinned nested directory",
        fs::rename(&nested, &moved_nested).unwrap_err(),
    );
    assert!(root.try_exists().unwrap());
    assert!(nested.try_exists().unwrap());
    assert!(!moved_root.try_exists().unwrap());
    assert!(!moved_nested.try_exists().unwrap());

    drop(pins);
    fs::rename(&nested, &moved_nested).unwrap();
    fs::rename(&root, &moved_root).unwrap();
    assert!(moved_root.join("moved-nested").try_exists().unwrap());
}

#[test]
fn component_walk_rejects_intermediate_symlink_and_releases_parent_pins() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("outside");
    let moved_root = temp.path().join("moved-root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), b"outside root").unwrap();
    if let Err(error) = symlink_dir(&target, root.join("link")) {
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

    let error = pin_directory_chain(&root, Path::new("link/child")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        fs::read(root.join("link").join("child")).unwrap(),
        b"outside root"
    );

    // Returning the reparse-point error drops every acquired ancestor handle.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(
        fs::read(moved_root.join("link").join("child")).unwrap(),
        b"outside root"
    );
}

#[test]
fn directory_pin_opens_the_reparse_point_not_its_target() {
    // The symlink tag is declared in Win32_System_SystemServices, not enabled here.
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let link = temp.path().join("link");
    fs::create_dir(&target).unwrap();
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

    let held = pin(&link).unwrap();
    let tag = attribute_tag(&held);
    assert_ne!(tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
    assert_eq!(tag.ReparseTag, IO_REPARSE_TAG_SYMLINK);
}

#[test]
fn open_reparse_point_traverses_intermediate_directory_symlink() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let target = temp.path().join("target");
    let expected = b"via-intermediate-symlink";
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), expected).unwrap();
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

    // `pin` passes `FILE_FLAG_OPEN_REPARSE_POINT`, yet it must still open the
    // link itself here to report the reparse point.
    let held = pin(&link).unwrap();
    assert_ne!(
        attribute_tag(&held).FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT,
        0
    );
    drop(held);

    // The same flag applies only to the final component, so traversal through
    // the intermediate directory symlink must still reach the outside file.
    let mut through = pin(&link.join("child")).unwrap();
    assert_eq!(
        attribute_tag(&through).FileAttributes
            & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY),
        0
    );
    let mut bytes = Vec::new();
    through.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
}
