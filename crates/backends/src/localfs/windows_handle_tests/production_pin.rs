use super::*;

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Production NTFS move-source pin: open-then-validate by handle.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn production_pin(root: &Path, relative: &str) -> (Vec<File>, Vec<File>, File) {
    let relative_path = Path::new(relative);
    let full = relative_path
        .components()
        .fold(root.to_path_buf(), |mut acc, c| {
            if let Component::Normal(name) = c {
                acc.push(name);
            }
            acc
        });
    let expected = super::stable_id::get_stable_id(&full).expect("stable id of fixture");
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    prod::pin_ntfs_regular_file(root, relative_path, &expected, Some(&trusted_root))
        .expect("production pin")
}

#[allow(dead_code)]
fn production_pin_with_root(
    root: &Path,
    relative: &Path,
    expected: &iris_core_domain::types::object::StableId,
    expected_root: Option<&iris_core_domain::types::object::StableId>,
) -> (Vec<File>, Vec<File>, File) {
    prod::pin_ntfs_regular_file(root, relative, expected, expected_root).expect("production pin")
}

#[test]
fn production_pin_binds_identity_and_serves_handle_reads() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let relative = "sub/file.txt";
    let full = root.join("sub").join("file.txt");
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(&full, b"pinned-content").unwrap();

    let expected = super::stable_id::get_stable_id(&full).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(root, Path::new(relative), &expected, Some(&trusted_root))
            .expect("production pin must succeed");
    assert!(!chain.is_empty(), "component chain retains root");
    // Identity is bound at pin time.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    // Handle reads serve the pinned revision.
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"pinned-content");
    // Final-path containment holds inside the validated root.
    let root_final = prod::final_path_by_handle(&chain[0]).unwrap();
    let volume = prod::final_path_by_handle(&ancestors[0]).unwrap();
    assert!(volume.starts_with(r"\\?\Volume{") && volume.ends_with(r"}\"));
    assert!(root_final.starts_with(&volume));
    let file_final = prod::final_path_by_handle(&file_pin).unwrap();
    let remainder = super::move_pin::final_path_remainder(&root_final, &file_final)
        .expect("pinned file inside root");
    assert!(super::move_pin::remainder_matches_relative(
        remainder,
        Path::new(relative)
    ));
    drop((file_pin, chain, ancestors));
    assert_eq!(fs::read(&full).unwrap(), b"pinned-content");
}

#[test]
fn production_pin_renames_verified_file_without_replacing_either_name() {
    use super::stable_id::get_stable_id;
    use crate::common::WindowsRenameTarget;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    let source = root.join("source");
    let destination = target.join("x");
    fs::write(&source, b"original").unwrap();
    fs::write(&destination, b"occupied").unwrap();
    let expected = get_stable_id(&source).unwrap();
    let target_id = get_stable_id(&target).unwrap();
    let leaf = Path::new("x");
    let retain = |path: &Path| {
        OpenOptions::new()
            .access_mode(FILE_ADD_FILE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    };
    let parent = retain(root);
    let target_handle = retain(&target);
    let physical = prod::final_path_by_handle(&target_handle).unwrap();
    let physical = Path::new(&physical);
    let recover = || prod::hold_recovery_file(physical, leaf, &target_id, &expected);
    let (_ancestors, _chain, pin) = production_pin(root, "source");
    let mut verified = Vec::new();
    (&pin).read_to_end(&mut verified).unwrap();
    assert_eq!(verified, b"original");

    let rename = |dir: &File, path: &Path| {
        WindowsRenameTarget::new(path.file_name().unwrap())
            .unwrap()
            .rename_no_replace(pin.as_handle(), dir.as_handle())
    };
    assert_eq!(
        rename(&target_handle, &destination).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&source).unwrap(), verified);
    assert_eq!(fs::read(&destination).unwrap(), b"occupied");
    fs::remove_file(&destination).unwrap();

    // Joining "x:extra" would discard the directory as X: is a drive prefix.
    let stream = |file: &Path| {
        let mut path = file.as_os_str().to_owned();
        path.push(":extra");
        path
    };
    let late = fs::write(stream(&source), b"late");
    rename(&target_handle, &destination).unwrap();
    assert!(!source.try_exists().unwrap());
    assert_eq!(get_stable_id(&destination).unwrap(), expected);
    fs::write(&source, b"replacement").unwrap();
    assert_eq!(
        rename(&parent, &source).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(recover().is_err(), "live owner must exclude recovery");
    // Simulate restart: no original file or directory reservations survive.
    drop((pin, _chain, _ancestors, parent, target_handle));
    assert_eq!(fs::read(&source).unwrap(), b"replacement");
    assert_eq!(fs::read(&destination).unwrap(), verified);
    if let Err(error) = late {
        assert_mutation_denied("create named stream", error);
        fs::write(stream(&destination), b"late").unwrap();
    }
    assert_eq!(fs::read(stream(&destination)).unwrap(), b"late");
    assert!(prod::pin_ntfs_regular_file(&target, leaf, &expected, Some(&target_id)).is_err());
    let wrong_parent = get_stable_id(root).unwrap();
    assert!(prod::hold_recovery_file(physical, leaf, &wrong_parent, &expected).is_err());
    assert!(prod::hold_recovery_file(&target, leaf, &target_id, &expected).is_err());
    let alias = physical.with_file_name("TARGET");
    assert!(prod::hold_recovery_file(&alias, leaf, &target_id, &expected).is_err());
    for invalid in ["X", "x/.", r".\x", "../target/x", "x:extra", "x::$DATA"] {
        assert!(
            prod::hold_recovery_file(physical, Path::new(invalid), &target_id, &expected).is_err()
        );
    }
    let proof = recover().unwrap();
    assert!(recover().is_err());
    drop(proof);
    let preserved = target.join("preserved");
    fs::rename(&destination, &preserved).unwrap();
    fs::write(&destination, &verified).unwrap();
    assert!(recover().is_err(), "same bytes but different identity");
    assert_eq!(fs::read(stream(&preserved)).unwrap(), b"late");
}

#[test]
fn production_pin_rejects_traversal_absolute_and_reparse() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), b"outside").unwrap();
    fs::write(root.join("file"), b"inside").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let trusted_temp = super::stable_id::get_stable_id(temp.path()).unwrap();

    for spelling in [
        "../outside/secret",
        r"C:\outside\file",
        "",
        "file/",
        r"file\",
        "file/.",
        r"file\.",
        r"file/\.",
        r"dir\file./.",
        "file:stream",
        "dir:stream/file",
    ] {
        let path = Path::new(spelling);
        assert_eq!(
            validate_relative_components(path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(prod::pin_ntfs_regular_file(&root, path, &expected, Some(&trusted_root)).is_err());
    }
    assert!(validate_relative_components(Path::new(r"dir/./file.")).is_ok());

    // Symlink file and symlink component are rejected by handle reparse check
    // or by the final-path remainder mismatch.
    let target = temp.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("child"), b"via-link").unwrap();
    let link = root.join("link");
    let file_link = root.join("file-link");
    let mut skipped = 0;
    match symlink_dir(&target, &link) {
        Ok(()) => {
            assert!(prod::pin_ntfs_regular_file(
                &root,
                Path::new("link/child"),
                &expected,
                Some(&trusted_root)
            )
            .is_err());
        }
        Err(error)
            if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(
                    ERROR_PRIVILEGE_NOT_HELD
                        | ERROR_ACCESS_DENIED
                        | ERROR_NOT_SUPPORTED
                        | ERROR_INVALID_FUNCTION
                )
            ) =>
        {
            println!("synthetic directory symlink unavailable: {error}");
            skipped += 1;
        }
        Err(error) => panic!("create synthetic directory symlink: {error}"),
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_file;
        match symlink_file(root.join("file"), &file_link) {
            Ok(()) => {
                assert!(prod::pin_ntfs_regular_file(
                    &root,
                    Path::new("file-link"),
                    &expected,
                    Some(&trusted_root)
                )
                .is_err());
            }
            Err(error)
                if matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(
                        ERROR_PRIVILEGE_NOT_HELD
                            | ERROR_ACCESS_DENIED
                            | ERROR_NOT_SUPPORTED
                            | ERROR_INVALID_FUNCTION
                    )
                ) =>
            {
                println!("synthetic file symlink unavailable: {error}");
                skipped += 1;
            }
            Err(error) => panic!("create synthetic file symlink: {error}"),
        }
    }
    // Directories are not regular-file sources.
    assert!(
        prod::pin_ntfs_regular_file(&root, Path::new("."), &expected, Some(&trusted_root)).is_err()
    );
    let dir_expected = super::stable_id::get_stable_id(&root).unwrap();
    assert!(prod::pin_ntfs_regular_file(
        temp.path(),
        Path::new("root"),
        &dir_expected,
        Some(&trusted_temp)
    )
    .is_err());
    println!("reparse skips: {skipped}");

    // Failed pins leak no handles: the live names remain usable.
    assert_eq!(fs::read(root.join("file")).unwrap(), b"inside");
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
}

#[test]
fn production_pin_rejects_identity_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    fs::write(root.join("a"), b"a").unwrap();
    fs::write(root.join("b"), b"b").unwrap();
    let wrong = super::stable_id::get_stable_id(&root.join("b")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    // Requesting `a` with `b`'s identity must fail closed.
    assert!(
        prod::pin_ntfs_regular_file(root, Path::new("a"), &wrong, Some(&trusted_root)).is_err()
    );
    assert_eq!(fs::read(root.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"b");
}

#[test]
fn production_pin_concurrent_component_replacement_is_safe() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&file).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();

    // Hold the production pin while another thread hammers the namespace.
    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("sub/file"), &expected, Some(&trusted_root))
            .unwrap();
    // Component-wise pin retains root + `sub`: intermediate renames are blocked.
    assert_eq!(chain.len(), 2, "root + one intermediate");
    // The retained intermediate handle blocks its own rename while held.
    assert!(
        fs::rename(&sub, root.join("sub-moved")).is_err(),
        "retained intermediate must block rename"
    );
    assert!(!root.join("sub-moved").try_exists().unwrap());
    let attacker = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Concurrent replacement attempts after the direct check: all must
            // either fail or leave the pinned revision intact.
            let _ = fs::rename(&sub, root.join("sub-moved"));
            let _ = fs::create_dir(root.join("sub"));
            let _ = fs::write(root.join("sub").join("file"), b"replacement");
            let _ = fs::hard_link(&file, root.join("late-alias"));
        });
        // Pinned reads stay immutable while the namespace churns.
        let dup = file_pin.try_clone().unwrap();
        let mut positional = super::move_pin::PinnedPositionalReader::new(
            dup,
            0,
            b"original".len() as u64,
            std::sync::Arc::new(std::sync::Mutex::new(())),
        );
        let mut bytes = Vec::new();
        {
            use std::io::Read;
            positional.read_to_end(&mut bytes).unwrap();
        }
        bytes
    });
    assert_eq!(attacker, b"original");
    // The pin still refers to the original revision by handle.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    drop((file_pin, chain, _ancestors));
    // No data was lost: at least the original bytes survive somewhere.
    let mut survivors = Vec::new();
    for candidate in [
        root.join("sub").join("file"),
        root.join("sub-moved").join("file"),
    ] {
        if let Ok(bytes) = fs::read(&candidate) {
            survivors.push(bytes);
        }
    }
    assert!(
        survivors.iter().any(|bytes| bytes == b"original"),
        "original content must survive concurrent replacement"
    );
}

#[test]
fn production_pin_ancestor_rename_is_blocked_during_seam() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let parent = temp.path().join("parent");
    let root = parent.join("root");
    let sub = root.join("sub");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&root).unwrap();
    fs::create_dir(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&file).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let parent_moved = temp.path().join("parent-moved");

    // The seam runs after ancestors + root are retained but before any
    // descendant opens, while ancestor share reservations are held.
    // Attempting to rename a retained ancestor must be denied
    // deterministically: the vulnerable replacement window is closed.
    let seam_parent = parent.clone();
    let seam_moved = parent_moved.clone();
    let seam = || {
        let result = fs::rename(&seam_parent, &seam_moved);
        match result {
            Err(error) => assert_mutation_denied("rename retained ancestor in seam", error),
            Ok(()) => panic!("ancestor rename must be denied while pin retains it"),
        }
        assert!(!seam_moved.try_exists().unwrap());
        assert!(seam_parent.try_exists().unwrap());
    };

    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file_with_seam(
        &root,
        Path::new("sub/file"),
        &expected,
        Some(&trusted_root),
        Some(&seam as &dyn Fn()),
    )
    .unwrap();

    // Retained ancestry: at least the parent, chain: root + one intermediate.
    assert!(
        !ancestors.is_empty(),
        "ancestors above the root must be retained"
    );
    assert_eq!(chain.len(), 2, "root + one intermediate");
    // The ancestor rename remains blocked while the pin is active.
    assert_mutation_denied(
        "rename retained ancestor while pinned",
        fs::rename(&parent, &parent_moved).unwrap_err(),
    );
    assert!(!parent_moved.try_exists().unwrap());

    // Pinned-file behavior: the handle still serves the pinned revision.
    let actual = super::stable_id::get_stable_id_from_handle(file_pin.as_handle()).unwrap();
    assert_eq!(actual, expected);
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");

    // The pin struct owns and releases ancestor handles: build it, verify the
    // retained counts, release, and prove the blocked rename proceeds only
    // after release while the pinned ref stays alive.
    let key = iris_core_domain::types::object::ObjectKey {
        backend_id: iris_core_domain::types::object::BackendId("seam-ancestor".to_string()),
        stable_id: iris_core_domain::types::object::StableId(
            iris_platform_integration::staging::encode_path(&file),
        ),
    };
    let pin = prod::create_pin(key, expected.clone(), ancestors, chain, file_pin);
    assert_eq!(pin.chain_len(), 2, "root + one intermediate are retained");
    assert!(
        pin.ancestor_len() > 0,
        "ancestors above the root must be retained"
    );
    assert!(!pin.is_ancestors_released());
    assert!(!pin.is_fully_released());
    pin.release_all();
    assert!(pin.is_fully_released());
    assert_eq!(pin.chain_len(), 0);
    assert_eq!(pin.ancestor_len(), 0);
    assert!(pin.is_ancestors_released());
    drop(pin);

    // Cleanup and release: the previously blocked ancestor rename now
    // proceeds, the pinned bytes survive the move, and the namespace is
    // restored for TempDir cleanup.
    fs::rename(&parent, &parent_moved).unwrap();
    assert_eq!(
        fs::read(parent_moved.join("root/sub/file")).unwrap(),
        b"original"
    );
    fs::rename(&parent_moved, &parent).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"original");
}

#[test]
fn production_pin_validates_retained_root_identity() {
    use iris_core_domain::types::object::StableId;
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    // Simulate the adapter-selected root identity: the native id at setup.
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let wrong_root = StableId("0:0".to_string());
    // Correct root identity passes and retains root + file.
    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1);
    drop(file_pin);
    drop(chain);
    // Wrong root identity fails closed without leaking handles.
    assert!(
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&wrong_root))
            .is_err()
    );
    // Failed validation releases every handle: the live names stay usable.
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
    assert_eq!(fs::read(root.join("file")).unwrap(), b"original");
}

#[test]
fn production_pin_uses_physical_ancestry_below_junction_and_rejects_retargeted_root() {
    use iris_core_domain::types::object::StableId;

    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let physical_parent = temp.path().join("physical");
    let replacement_parent = temp.path().join("replacement");
    let physical_root = physical_parent.join("real-root");
    let replacement_root = replacement_parent.join("real-root");
    fs::create_dir_all(&physical_root).unwrap();
    fs::create_dir_all(&replacement_root).unwrap();
    fs::write(physical_root.join("source.bin"), b"original source").unwrap();
    fs::write(replacement_root.join("source.bin"), b"replacement source").unwrap();

    create_junction(&temp, "root-alias", "physical").expect("create synthetic NTFS junction");
    let configured_root = temp.path().join("root-alias").join("real-root");

    // Capture the adapter's setup identities and the expected physical parent
    // before pinning through the lexical junction path.
    let file_probe = pin(&physical_root.join("source.bin")).unwrap();
    let expected_file = StableId(prod::stable_id_string(&file_probe).unwrap());
    drop(file_probe);
    let root_probe = pin(&physical_root).unwrap();
    let trusted_root = StableId(prod::stable_id_string(&root_probe).unwrap());
    let physical_root_final = prod::final_path_by_handle(&root_probe).unwrap();
    drop(root_probe);
    let parent_probe = pin(&physical_parent).unwrap();
    let physical_parent_final = prod::final_path_by_handle(&parent_probe).unwrap();
    drop(parent_probe);

    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        &configured_root,
        Path::new("source.bin"),
        &expected_file,
        Some(&trusted_root),
    )
    .expect("production pin should follow a junction only to the validated root");
    assert_eq!(prod::stable_id_string(&file_pin).unwrap(), expected_file.0);
    let retained_root = chain.first().expect("retained root handle");
    assert_eq!(
        prod::stable_id_string(retained_root).unwrap(),
        trusted_root.0
    );
    assert!(
        prod::final_path_by_handle(retained_root)
            .unwrap()
            .eq_ignore_ascii_case(&physical_root_final),
        "retained root handle should be the physical configured root"
    );
    let retained_parent = ancestors.last().expect("retained physical parent");
    assert!(
        prod::final_path_by_handle(retained_parent)
            .unwrap()
            .eq_ignore_ascii_case(&physical_parent_final),
        "retained ancestry should follow the physical root, not the junction path"
    );
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original source");
    drop(file_pin);
    drop(chain);
    drop(ancestors);

    // Retarget the same configured lexical root to a different directory.
    // The old trusted root identity must fail before the replacement file is
    // accepted, and the failed probe must leave the junction removable.
    let replacement_probe = pin(&replacement_root).unwrap();
    let replacement_id = StableId(prod::stable_id_string(&replacement_probe).unwrap());
    drop(replacement_probe);
    assert_ne!(replacement_id, trusted_root);
    let junction = temp.path().join("root-alias");
    fs::remove_dir(&junction).unwrap();
    create_junction(&temp, "root-alias", "replacement").expect("retarget synthetic NTFS junction");
    let error = prod::pin_ntfs_regular_file(
        &configured_root,
        Path::new("source.bin"),
        &expected_file,
        Some(&trusted_root),
    )
    .expect_err("retargeted root identity must be rejected");
    let iris_core_domain::types::error::BackendError::Internal(source) = error else {
        panic!("changed root identity must be an internal validation error");
    };
    assert_eq!(source.to_string(), "move source root identity changed");
    fs::remove_dir(&junction).expect("failed pin should not retain the junction");
    assert_eq!(
        fs::read(physical_root.join("source.bin")).unwrap(),
        b"original source"
    );
    assert_eq!(
        fs::read(replacement_root.join("source.bin")).unwrap(),
        b"replacement source"
    );
}

#[test]
fn production_pin_rejects_missing_trusted_root_identity() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    // Missing trusted root fails closed even when the live root and file are valid.
    assert!(prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, None).is_err());
    // Failed pin leaks no handles: the live names stay usable.
    assert_eq!(fs::read(root.join("file")).unwrap(), b"original");
    fs::rename(root.join("file"), root.join("file2")).unwrap();
    fs::rename(root.join("file2"), root.join("file")).unwrap();
}

fn try_production_move_pin(
    path: &Path,
) -> Result<
    std::sync::Arc<super::move_pin::LocalMoveSourcePin>,
    iris_core_domain::types::error::BackendError,
> {
    let root = path.parent().unwrap();
    let expected = super::stable_id::get_stable_id(path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        root,
        Path::new(path.file_name().unwrap()),
        &expected,
        Some(&trusted_root),
    )?;
    // Build the production pin struct so deletion goes through the pinned path.
    // The key is the directory entry; the native identity is the pin's stable id.
    let key = iris_core_domain::types::object::ObjectKey {
        backend_id: iris_core_domain::types::object::BackendId("test".to_string()),
        stable_id: iris_core_domain::types::object::StableId(
            iris_platform_integration::staging::encode_path(path),
        ),
    };
    Ok(prod::create_pin(key, expected, ancestors, chain, file_pin))
}

#[test]
fn production_pin_refuses_named_streams_at_acquisition_and_deletion() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let path = temp.path().join("source");
    let stream = temp.path().join("source:extra");
    fs::write(&path, b"primary").unwrap();
    fs::write(&stream, b"existing").unwrap();
    assert!(try_production_move_pin(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"primary");
    assert_eq!(fs::read(&stream).unwrap(), b"existing");

    fs::remove_file(&stream).unwrap();
    let pin = try_production_move_pin(&path).expect("retry after removing named stream");
    let late = fs::write(&stream, b"late");
    println!("named stream write while pinned: {late:?}");
    if late.is_ok() {
        assert!(prod::mark_pinned_for_deletion(&pin).is_err());
        assert!(!pin.is_released());
    }
    drop(pin);
    assert_eq!(fs::read(&path).unwrap(), b"primary");
    match late {
        Ok(()) => assert_eq!(fs::read(&stream).unwrap(), b"late"),
        Err(error) => assert_mutation_denied("create named stream", error),
    }
}

#[test]
fn production_pin_late_hardlink_preserved_by_posix_pinned_deletion() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("original");
    let alias = root.join("late-alias");
    fs::write(&path, b"linked").unwrap();
    let pin = try_production_move_pin(&path).unwrap();
    assert_eq!(pin.chain_len(), 1, "single-level chain");
    assert!(
        !pin.is_ancestors_released(),
        "ancestors above the root must be retained"
    );
    // Late hard link after pinning is allowed on some builds; POSIX deletion
    // must then remove only the pinned link.
    fs::hard_link(&path, &alias).unwrap();
    prod::mark_pinned_for_deletion(&pin).unwrap();
    assert!(
        !path.try_exists().unwrap(),
        "the pinned link should be removed"
    );
    assert_eq!(
        fs::read(&alias).unwrap(),
        b"linked",
        "the concurrently created hard link must remain intact"
    );
    // Pin is released and the chain still drops cleanly.
    assert!(pin.is_released());
    assert!(
        !pin.is_ancestors_released(),
        "ancestors stay retained until the pin drops"
    );
    assert!(!pin.is_fully_released());
    drop(pin);
    fs::remove_file(&alias).unwrap();
}

#[test]
fn production_pin_positional_reads_have_independent_offsets() {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::windows::fs::FileExt;
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("offsets.bin");
    let bytes: Vec<u8> = (0u8..=255).cycle().take(2048).collect();
    fs::write(&path, &bytes).unwrap();
    let expected = super::stable_id::get_stable_id(&path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();
    let (_ancestors, chain, file_pin) = prod::pin_ntfs_regular_file(
        root,
        Path::new("offsets.bin"),
        &expected,
        Some(&trusted_root),
    )
    .unwrap();
    // Full read with exact bytes/length.
    let read_cursor_lock = std::sync::Arc::new(std::sync::Mutex::new(()));
    let dup = file_pin.try_clone().unwrap();
    let mut full = super::move_pin::PinnedPositionalReader::new(
        dup,
        0,
        bytes.len() as u64,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut full_bytes = Vec::new();
    full.read_to_end(&mut full_bytes).unwrap();
    assert_eq!(full_bytes, bytes);
    // Range read with exact bytes/length.
    let dup = file_pin.try_clone().unwrap();
    let mut ranged = super::move_pin::PinnedPositionalReader::new(
        dup,
        100,
        50,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut part = Vec::new();
    ranged.read_to_end(&mut part).unwrap();
    assert_eq!(part, bytes[100..150]);
    // Cloned handles share Windows' cursor; a shared lock preserves independent offsets.
    let a_clone = file_pin.try_clone().unwrap();
    let b_clone = file_pin.try_clone().unwrap();
    let mut a = super::move_pin::PinnedPositionalReader::new(
        a_clone,
        0,
        16,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut b = super::move_pin::PinnedPositionalReader::new(
        b_clone,
        16,
        16,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut a_bytes = Vec::new();
    let mut b_bytes = Vec::new();
    a.read_to_end(&mut a_bytes).unwrap();
    b.read_to_end(&mut b_bytes).unwrap();
    assert_eq!(a_bytes, bytes[..16]);
    assert_eq!(b_bytes, bytes[16..32]);
    // Interleaved reads advance independently.
    let c_clone = file_pin.try_clone().unwrap();
    let d_clone = file_pin.try_clone().unwrap();
    let mut c = super::move_pin::PinnedPositionalReader::new(
        c_clone,
        0,
        8,
        std::sync::Arc::clone(&read_cursor_lock),
    );
    let mut d = super::move_pin::PinnedPositionalReader::new(d_clone, 8, 8, read_cursor_lock);
    let mut buf_c = [0u8; 3];
    let mut buf_d = [0u8; 3];
    c.read_exact(&mut buf_c).unwrap();
    d.read_exact(&mut buf_d).unwrap();
    assert_eq!(&buf_c, &bytes[..3]);
    assert_eq!(&buf_d, &bytes[8..11]);
    // Windows seek_read moves the shared cursor visible through cloned handles.
    let mut cursor_probe = file_pin.try_clone().unwrap();
    cursor_probe.seek(SeekFrom::Start(10)).unwrap();
    let mut direct = [0u8; 4];
    file_pin.seek_read(&mut direct, 2).unwrap();
    assert_eq!(&direct, &bytes[2..6]);
    let mut cursor_buf = [0u8; 1];
    cursor_probe.read_exact(&mut cursor_buf).unwrap();
    assert_eq!(&cursor_buf, &bytes[6..7]);
    drop(file_pin);
    drop(chain);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn production_pin_root_replacement_is_blocked_while_held() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let moved_root = temp.path().join("moved-root");

    let (ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1, "file directly under root retains only root");
    // The retained root handle blocks its own rename for the pin lifetime.
    assert_mutation_denied(
        "rename pinned root",
        fs::rename(&root, &moved_root).unwrap_err(),
    );
    let mut bytes = Vec::new();
    (&file_pin).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");
    drop(file_pin);
    drop(chain);
    drop(ancestors);
    // After cleanup the namespace is usable again.
    fs::rename(&root, &moved_root).unwrap();
    assert_eq!(fs::read(moved_root.join("file")).unwrap(), b"original");
    fs::rename(&moved_root, &root).unwrap();
}

#[test]
fn production_pin_same_handle_deletion_preserves_path_replacement() {
    let temp = tempfile::tempdir().unwrap();
    require_temp_volume_is_ntfs(&temp);
    let root = temp.path();
    let path = root.join("original");
    fs::write(&path, b"original").unwrap();
    let expected = super::stable_id::get_stable_id(&path).unwrap();
    let trusted_root = super::stable_id::get_stable_id(root).unwrap();

    let (_ancestors, chain, file_pin) =
        prod::pin_ntfs_regular_file(root, Path::new("original"), &expected, Some(&trusted_root))
            .unwrap();
    assert_eq!(chain.len(), 1);
    // Writers, rename and unlink are blocked while pinned.
    assert_mutation_denied(
        "rename pinned file",
        fs::rename(&path, root.join("moved")).unwrap_err(),
    );
    assert_mutation_denied("unlink pinned file", fs::remove_file(&path).unwrap_err());
    // Simulate a verified copy, then delete only the pinned revision by handle
    // with link-specific POSIX disposition.
    prod::mark_for_posix_deletion(&file_pin).unwrap();
    drop((file_pin, chain, _ancestors));
    assert!(!path.try_exists().unwrap());
    // The freed name is reusable and independent of the deleted revision.
    fs::write(&path, b"replacement").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[test]
fn production_pin_unsupported_volume_and_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let probe = pin(temp.path()).expect("open temp fixture");
    let name = volume_filesystem_name(&probe).expect("volume name");
    // The gate is active: NTFS passes, everything else is refused.
    assert!(is_ntfs_filesystem_name(&name));
    assert!(!is_ntfs_filesystem_name("FAT32"));
    prod::require_ntfs_volume(&probe).expect("NTFS fixture must pass");
    drop(probe);

    // Dropped pins release their shares: a rename blocked while held succeeds
    // after the handles close (success, error and cancellation paths).
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let expected = super::stable_id::get_stable_id(&root.join("file")).unwrap();
    let trusted_root = super::stable_id::get_stable_id(&root).unwrap();
    let moved_root = temp.path().join("moved-root");
    {
        let (_ancestors, _chain, _file_pin) =
            prod::pin_ntfs_regular_file(&root, Path::new("file"), &expected, Some(&trusted_root))
                .unwrap();
        assert_mutation_denied(
            "rename pinned root",
            fs::rename(&root, &moved_root).unwrap_err(),
        );
        // Early drop: both handles close here.
    }
    fs::rename(&root, &moved_root).unwrap();
    assert!(moved_root.join("file").try_exists().unwrap());
}
