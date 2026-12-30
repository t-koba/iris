use super::*;

#[test]
fn destination_reservation_holds_only_physical_ancestry_until_drop() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::types::object::BackendId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let ancestor = temp.path().join("ancestor");
    let root = ancestor.join("root");
    let parent = root.join("Parent");
    fs::create_dir_all(&parent).unwrap();
    let adapter = LocalFsAdapter::new(root.clone(), BackendId("destination".into()));
    let held = adapter
        .reserve_move_destination(Path::new("Parent/new.txt"))
        .unwrap();
    let physical = prod::final_path_by_handle(&prod::pin_directory(&parent).unwrap()).unwrap();
    assert!(physical.starts_with(r"\\?\Volume{"));
    assert_eq!(
        held.physical_path().as_os_str(),
        Path::new(&physical).join("new.txt").as_os_str()
    );
    let (_, dst) = held.relay_target();
    assert_eq!(dst.display_path, "new.txt");
    assert_eq!(dst.key.backend_id, BackendId("destination".into()));
    assert_eq!(
        dst.key.stable_id.0,
        iris_platform_integration::staging::encode_path(held.physical_path())
    );
    assert!(fs::read_dir(&parent).unwrap().next().is_none());
    for dir in [&ancestor, &root, &parent] {
        assert_mutation_denied(
            "rename reserved destination ancestor",
            fs::rename(dir, dir.with_extension("moved")).unwrap_err(),
        );
    }
    drop(held);
    for dir in [&parent, &root, &ancestor] {
        fs::rename(dir, dir.with_extension("moved")).unwrap();
    }
}

#[test]
fn destination_reservation_rejects_untrusted_roots_and_invalid_paths() {
    use super::adapter::LocalFsAdapter;
    use iris_core_domain::types::object::BackendId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let id = BackendId("destination".into());
    let missing = LocalFsAdapter::new(root.clone(), id.clone());
    fs::create_dir(&root).unwrap();
    let leaf = Path::new("new");
    assert!(missing.reserve_move_destination(leaf).is_err());
    assert!(LocalFsAdapter::network_mount(root.clone(), id.clone())
        .reserve_move_destination(leaf)
        .is_err());
    let adapter = LocalFsAdapter::new(root.clone(), id);
    fs::create_dir(temp.path().join("outside")).unwrap();
    create_junction(&temp, r"root\alias", "outside").unwrap();
    for invalid in [
        "",
        "..",
        "../new",
        r"C:\new",
        "new:stream",
        "new/",
        "new\\",
        "new/.",
        "new.",
        "new ",
        "*",
        "alias/new",
        "missing/new",
    ] {
        assert!(
            adapter
                .reserve_move_destination(Path::new(invalid))
                .is_err(),
            "accepted {invalid:?}"
        );
    }
    fs::remove_dir(root.join("alias")).unwrap();
    fs::rename(&root, temp.path().join("original")).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(adapter.reserve_move_destination(leaf).is_err());
}

#[test]
fn recovery_sibling_discard_removes_the_empty_created_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-empty";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    assert!(directory.is_dir());
    assert!(prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected).unwrap());
    assert!(!directory.try_exists().unwrap());
}

#[test]
fn recovery_sibling_discard_preserves_a_substituted_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-substituted";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    fs::remove_dir(&directory).unwrap();
    fs::create_dir(&directory).unwrap();
    let result = prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected);
    assert!(result.is_err());
    assert!(directory.is_dir());
}

#[test]
fn recovery_sibling_discard_preserves_a_nonempty_directory() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = prod::pin_directory(temp.path()).unwrap();
    let leaf = "iris-discard-nonempty";
    let expected = prod::RecoverySibling::create_directory(&parent, leaf).unwrap();
    let directory = temp.path().join(leaf);
    fs::write(directory.join("keep.txt"), b"keep").unwrap();
    assert!(!prod::RecoverySibling::discard_if_empty(&parent, Path::new(leaf), &expected).unwrap());
    assert_eq!(
        fs::read(directory.join("keep.txt")).unwrap(),
        b"keep".to_vec()
    );
}

#[test]
fn recovery_discard_removes_the_pinned_file_but_keeps_the_sibling() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let discarded =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id)
            .unwrap();
    let proof = match discarded {
        prod::RecoveryDiscard::Discarded(proof) => proof,
        prod::RecoveryDiscard::Absent => panic!("expected the retained file to be discarded"),
    };
    drop(proof);
    assert!(!retained.try_exists().unwrap());
    assert_eq!(fs::read(&other).unwrap(), b"other");
    assert!(temp.path().is_dir());
}

#[test]
fn recovery_discard_reports_absent_for_a_missing_leaf() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "missing.bin";
    let missing = temp.path().join(leaf);
    fs::write(&missing, b"retained").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&missing).unwrap();
    fs::remove_file(&missing).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let discarded =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id)
            .unwrap();
    assert!(matches!(discarded, prod::RecoveryDiscard::Absent));
    assert!(!missing.try_exists().unwrap());
    assert!(temp.path().is_dir());
}

#[test]
fn recovery_discard_rejects_a_missing_parent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let sibling = temp.path().join("sibling");
    fs::create_dir(&sibling).unwrap();
    let leaf = "retained.bin";
    let retained = sibling.join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let parent_id = super::stable_id::get_stable_id(&sibling).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let missing_parent = Path::new(&physical).join("sibling");
    fs::remove_dir_all(&sibling).unwrap();
    // The parent chain was never verified: a missing parent is an error,
    // never `Absent`.
    let result =
        prod::discard_recovery_file(&missing_parent, Path::new(leaf), &parent_id, &file_id);
    assert!(matches!(result, Err(_)));
    assert!(!sibling.try_exists().unwrap());
}

#[test]
fn recovery_discard_rejects_a_replaced_parent_identity() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    // The path names the real parent but binds a different directory's
    // identity: the parent verification must fail before the leaf is read.
    let wrong_parent_id = super::stable_id::get_stable_id(&other).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let result = prod::discard_recovery_file(
        Path::new(&physical),
        Path::new(leaf),
        &wrong_parent_id,
        &file_id,
    );
    assert!(matches!(result, Err(_)));
    assert_eq!(fs::read(&retained).unwrap(), b"retained");
}

#[test]
fn recovery_discard_preserves_a_substituted_file() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    fs::remove_file(&retained).unwrap();
    fs::write(&retained, b"substitute").unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    let result =
        prod::discard_recovery_file(Path::new(&physical), Path::new(leaf), &parent_id, &file_id);
    assert!(result.is_err());
    assert_eq!(fs::read(&retained).unwrap(), b"substitute");
    assert_eq!(fs::read(&other).unwrap(), b"other");
}

#[test]
fn recovery_discard_seam_race_is_an_error_not_absent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // The parent holds the retained leaf plus an unrelated sibling directory.
    // The seam renames that sibling (proving the seam ran inside the single
    // walk after ancestors + root were retained) and substitutes the leaf
    // identity after the parent chain was verified in that same walk.
    let sibling = temp.path().join("sibling");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("keep.txt"), b"keep").unwrap();
    let leaf = "retained.bin";
    let retained = temp.path().join(leaf);
    fs::write(&retained, b"retained").unwrap();
    let other = temp.path().join("other.bin");
    fs::write(&other, b"other").unwrap();
    let parent_id = super::stable_id::get_stable_id(temp.path()).unwrap();
    let file_id = super::stable_id::get_stable_id(&retained).unwrap();
    let parent = prod::pin_directory(temp.path()).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();

    let seam_sibling = sibling.clone();
    let seam_sibling_moved = temp.path().join("sibling-moved");
    let seam_sibling_moved_check = seam_sibling_moved.clone();
    let seam_keep_moved = seam_sibling_moved.join("keep.txt");
    let seam_retained = retained.clone();
    let seam_moved = temp.path().join("retained-moved.bin");
    let seam_moved_check = seam_moved.clone();
    let seam = || {
        // Unrelated children are never retained, so this rename must succeed
        // while the parent itself stays retained. It proves the seam ran
        // after ancestors + root were verified in the single walk.
        fs::rename(&seam_sibling, &seam_sibling_moved).unwrap();
        // Move the original aside so its survival is observable, then plant a
        // substitute identity at the recorded leaf path. The staged core must
        // fail closed on the identity mismatch (Err), never report the leaf
        // as absent.
        fs::rename(&seam_retained, &seam_moved).unwrap();
        fs::write(&seam_retained, b"substitute").unwrap();
    };

    let result = prod::discard_recovery_file_with_seam(
        Path::new(&physical),
        Path::new(leaf),
        &parent_id,
        &file_id,
        Some(&seam as &dyn Fn()),
    );
    // A parent-walk vs leaf-absence confusion would surface as `Absent` and
    // drop the journal without ever verifying the capture; the single-walk
    // core must fail closed instead.
    assert!(
        matches!(result, Err(_)),
        "seam race must be an error, never Absent or Discarded"
    );
    // The seam ran: the sibling directory moved with its child intact.
    assert!(!seam_sibling.try_exists().unwrap());
    assert!(seam_sibling_moved_check.is_dir());
    assert_eq!(fs::read(&seam_keep_moved).unwrap(), b"keep");
    // The moved original survives untouched; the substitute is preserved.
    assert_eq!(fs::read(&seam_moved_check).unwrap(), b"retained");
    assert_eq!(fs::read(&retained).unwrap(), b"substitute");
    assert_eq!(fs::read(&other).unwrap(), b"other");
    assert!(temp.path().is_dir());
}

#[test]
fn staged_capture_parent_walk_not_found_is_failed_not_absent() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    // Root holds one intermediate directory with the retained leaf. The seam
    // removes that intermediate after ancestors + root are retained but before
    // `sub` is opened, so the parent walk itself reports `NotFound`.
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file.txt");
    fs::write(&file, b"pinned").unwrap();
    let root_id = super::stable_id::get_stable_id(&root).unwrap();
    let file_id = super::stable_id::get_stable_id(&file).unwrap();
    let parent = prod::pin_directory(&root).unwrap();
    let physical = prod::final_path_by_handle(&parent).unwrap();
    drop(parent);

    let seam_file = file.clone();
    let seam_sub = sub.clone();
    let seam = || {
        // `sub` is not yet held at seam time, so removing the leaf and its
        // parent succeeds deterministically while the retained root stays held.
        fs::remove_file(&seam_file).unwrap();
        fs::remove_dir(&seam_sub).unwrap();
    };
    let outcome = prod::pin_ntfs_regular_file_capture_staged(
        Path::new(&physical),
        Path::new("sub/file.txt"),
        prod::PinPurpose::Recovery(&file_id),
        Some(&root_id),
        Some(&seam as &dyn Fn()),
    );
    // The seam ran: the intermediate is gone.
    assert!(!seam_sub.try_exists().unwrap());
    // A parent-walk `NotFound` is a failure, never leaf absence. Mapping it to
    // `LeafAbsent` would drop the journal without ever verifying the capture.
    match outcome {
        prod::CaptureOutcome::Failed(_) => {}
        prod::CaptureOutcome::LeafAbsent => {
            panic!("parent-walk NotFound must be Failed, never LeafAbsent")
        }
        prod::CaptureOutcome::Pinned(..) => {
            panic!("pin must fail after the seam removed the parent walk target")
        }
    }

    // Control: the same capture on a restored layout pins successfully,
    // proving the fixture itself is valid.
    fs::create_dir(&sub).unwrap();
    fs::write(&file, b"pinned").unwrap();
    let control_file_id = super::stable_id::get_stable_id(&file).unwrap();
    let control = prod::pin_ntfs_regular_file_capture_staged(
        Path::new(&physical),
        Path::new("sub/file.txt"),
        prod::PinPurpose::Recovery(&control_file_id),
        Some(&root_id),
        None,
    );
    assert!(
        matches!(control, prod::CaptureOutcome::Pinned(..)),
        "intact layout must pin"
    );
}
