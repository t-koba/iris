//! Unix and macOS staged-write tests.

use super::*;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn staged_overwrite_preserves_macos_acl() {
    use std::process::Command;

    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("document");
    std::fs::write(&path, b"old contents").expect("existing file");
    let acl = || {
        let listing = Command::new("/bin/ls")
            .current_dir(temp.path())
            .args(["-le", "document"])
            .output()
            .expect("read ACL");
        assert!(listing.status.success());
        // Skip the long-format file metadata; only compare the ACEs.
        std::str::from_utf8(&listing.stdout)
            .expect("listing")
            .lines()
            .skip(1)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert!(Command::new("/bin/chmod")
        .args(["+a", "everyone deny execute"])
        .arg(&path)
        .output()
        .expect("set ACL")
        .status
        .success());
    let before = acl();
    assert!(before
        .iter()
        .any(|ace| ace.ends_with("everyone deny execute")));

    let id = BackendId("overwrite-acl-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), id.clone());
    adapter
        .write_from_reader(
            &file_ref(&id, "document"),
            Box::pin(std::io::Cursor::new(b"new")),
            None,
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    assert_eq!(std::fs::read(&path).expect("contents"), b"new");
    assert!(acl() == before, "overwrite changed ACL entries");
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_preserves_executable_bits() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-exec-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "run.sh");
    let destination_path = temp.path().join("run.sh");
    std::fs::write(&destination_path, b"#!/bin/sh\necho old\n").expect("existing");
    std::fs::set_permissions(&destination_path, std::fs::Permissions::from_mode(0o755))
        .expect("executable mode");
    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"#!/bin/sh\necho new\n")),
            None,
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    let metadata = std::fs::metadata(&destination_path).expect("metadata");
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o755,
        "staged overwrite must preserve executable bits"
    );
    assert!(std::fs::read(&destination_path)
        .expect("contents")
        .starts_with(b"#!/bin/sh\necho new"));
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_absent_racer_keeps_racer_metadata() {
    use std::os::unix::fs::PermissionsExt;
    struct CreatingReader {
        destination: PathBuf,
        read: bool,
    }
    impl AsyncRead for CreatingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.read {
                // Concurrent creator wins between selection (absent) and commit.
                std::fs::write(&self.destination, b"racer bytes").expect("racer");
                std::fs::set_permissions(&self.destination, std::fs::Permissions::from_mode(0o600))
                    .expect("racer mode");
                buffer.put_slice(b"ours");
                self.read = true;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-absent-racer-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    assert!(!destination_path.exists());
    let reader = CreatingReader {
        destination: destination_path.clone(),
        read: false,
    };
    adapter
        .write_from_reader(
            &dst,
            Box::pin(reader),
            Some(4),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("overwrite commits in place over the racer");
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"ours",
        "overwrite bytes still win, but metadata must not"
    );
    assert_eq!(
        std::fs::metadata(&destination_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "must not clobber the concurrently created file with staged umask metadata"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "commit must remove its staging directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn staged_overwrite_refuses_symlink_swap_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let destination_path = temp.path().join("dst.txt");
    let target_path = temp.path().join("target.txt");
    std::fs::write(&destination_path, b"original bytes").expect("destination");
    std::fs::write(&target_path, b"target bytes").expect("target");
    // Stage through the adapter selection path, then swap the destination for
    // a symlink before commit to simulate a replacement race.
    let target = WriteDestination::new_staged(&destination_path).expect("stage");
    std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
    std::fs::remove_file(&destination_path).expect("remove for swap");
    std::os::unix::fs::symlink("target.txt", &destination_path).expect("swap to link");
    let install_path = destination_path.clone();
    let result = tokio::task::spawn_blocking(move || {
        target.install(&install_path, &ConflictResolution::Overwrite)
    })
    .await
    .expect("worker")
    .map(|_| ());
    assert!(
        result.is_err(),
        "staged commit over a swapped-in symlink must fail closed"
    );
    assert!(
        std::fs::symlink_metadata(&destination_path)
            .expect("link")
            .file_type()
            .is_symlink(),
        "failed commit must leave the swapped link in place"
    );
    assert_eq!(
        std::fs::read(&target_path).expect("target"),
        b"target bytes",
        "failed commit must not follow the link into its target"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        2,
        "failed commit must clean staging but keep link and target"
    );
}

#[tokio::test]
async fn staged_overwrite_absent_installs_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-absent-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let dst = file_ref(&backend_id, "new.txt");
    let destination_path = temp.path().join("new.txt");
    assert!(!destination_path.exists());
    adapter
        .write_from_reader(
            &dst,
            Box::pin(std::io::Cursor::new(b"fresh bytes")),
            Some(11),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("create absent destination");
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"fresh bytes"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "absent install must remove its staging directory"
    );
}

#[tokio::test]
async fn staged_overwrite_refuses_directory_swap_and_cleans_staging() {
    let temp = TempDir::new().expect("tempdir");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"staged-bytes-source").expect("seed");
    let target = WriteDestination::new_staged(&destination_path).expect("stage");
    std::fs::write(target.path(), b"replacement bytes").expect("staged bytes");
    std::fs::remove_file(&destination_path).expect("remove for swap");
    std::fs::create_dir(&destination_path).expect("swap to directory");
    let result = target.install(&destination_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "staged commit over a directory must fail closed"
    );
    assert!(
        std::fs::symlink_metadata(&destination_path)
            .expect("dir")
            .file_type()
            .is_dir(),
        "failed commit must leave the directory in place"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).expect("list").count(),
        1,
        "failed commit must clean its staging directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_overwrite_refuses_existing_symlink() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-symlink-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    let target_path = temp.path().join("target.txt");
    std::fs::write(&target_path, b"original bytes").expect("target");
    std::os::unix::fs::symlink("target.txt", &destination_path).expect("destination link");

    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"replacement bytes")),
            Some(17),
            ConflictResolution::Overwrite,
        )
        .await
        .expect_err("must not overwrite the linked target");

    assert!(std::fs::symlink_metadata(&destination_path)
        .expect("destination metadata")
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_link(&destination_path).expect("destination link"),
        Path::new("target.txt")
    );
    assert_eq!(
        std::fs::read(&target_path).expect("linked target contents"),
        b"original bytes"
    );
}

#[tokio::test]
async fn nfs_publishes_only_complete_staged_files_without_replacement() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("nfs-conflict-test".into());
    let adapter = LocalFsAdapter::nfs_mount(temp.path().into(), backend_id.clone());
    let src = file_ref(&backend_id, "src");
    let dst = file_ref(&backend_id, "dst");
    std::fs::write(temp.path().join("src"), b"source").expect("source");
    let path = temp.path().join("dst");
    let stage = WriteDestination::new(&path, &ConflictResolution::Fail).unwrap();
    std::fs::write(stage.path(), b"late").unwrap();
    adapter
        .write_object(&dst, b"first".to_vec(), ConflictResolution::Fail)
        .await
        .unwrap();
    assert!(matches!(
        stage.install_stream(&path, &ConflictResolution::Fail, true),
        Err(BackendError::Conflict { .. })
    ));
    drop(stage);
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        adapter
            .write_object(&dst, b"new".to_vec(), ConflictResolution::Rename)
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    for mode in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Rename,
    ] {
        assert!(matches!(
            adapter
                .copy(
                    &src,
                    &dst,
                    CopyOptions {
                        on_conflict: mode.clone()
                    }
                )
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            adapter
                .move_object(&src, &dst, MoveOptions { on_conflict: mode })
                .await,
            Err(BackendError::Unsupported { .. })
        ));
    }
    assert_eq!(std::fs::read_dir(temp.path()).expect("list").count(), 1);
    adapter
        .write_object(&dst, b"allowed".to_vec(), ConflictResolution::Overwrite)
        .await
        .expect("overwrite is still available");
    assert_eq!(
        std::fs::read(temp.path().join("dst")).expect("read"),
        b"allowed"
    );
}
