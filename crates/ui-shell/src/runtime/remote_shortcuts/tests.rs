use super::*;
fn mapping(root: &Path) -> crate::remote_transport::RemoteTransportMapping {
    crate::remote_transport::RemoteTransportMapping {
        id: "m1".into(),
        local_mount_path: root.to_string_lossy().to_string(),
        host: "nas.local".into(),
        ssh_port: 2222,
        ssh_username: "admin".into(),
        remote_base_path: "/volume1/data".into(),
        auth: crate::remote_transport::SshAuthKind::Agent,
        ssh_identity_file: String::new(),
        ssh_password: String::new(),
        enabled: true,
        auto_detected: false,
        notes: String::new(),
    }
}

#[test]
fn remote_transport_mapping_classifies_by_destination_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mount = temp.path().join("mount");
    let source = mount.join("album/source.txt");
    let destination = mount.join("album/copied.txt");
    let local_destination = temp.path().join("local/copied.txt");
    std::fs::create_dir_all(source.parent().expect("source parent")).unwrap();
    std::fs::create_dir_all(destination.parent().expect("destination parent")).unwrap();
    std::fs::create_dir_all(
        local_destination
            .parent()
            .expect("local destination parent"),
    )
    .unwrap();
    let runtime = AppRuntime::initialize();
    runtime.set_remote_transport_mappings(vec![mapping(&mount)]);

    assert!(runtime.has_remote_destination_transport_mapping(&source));
    assert!(runtime.has_remote_destination_transport_mapping(&destination));
    assert!(!runtime.has_remote_destination_transport_mapping(&local_destination));
}

#[tokio::test]
async fn failed_ssh_setup_is_shared_by_siblings_but_not_the_next_copy() {
    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().join("mount");
    std::fs::create_dir(&mount).unwrap();
    let src = mount.join("photo.jpg");
    std::fs::write(&src, b"jpeg").unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut map = mapping(&mount);
    map.host = "127.0.0.1".into();
    map.ssh_port = server.local_addr().unwrap().port();
    map.auth = crate::remote_transport::SshAuthKind::DefaultKey;
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    runtime
        .register_network_mount(&mount, NetworkMountProtocol::Nfs)
        .unwrap();
    runtime.set_remote_transport_mappings(vec![map]);
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let reject = async {
        loop {
            let (stream, _) = server.accept().await.unwrap();
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            drop(stream);
        }
    };
    let copy = async {
        let source = runtime.object_ref_for_drop_path(&src).unwrap();
        for job in [JobId(1), JobId(2)] {
            let copy_item = |index| {
                let dst = temp.path().join(format!("copy-{}-{index}.jpg", job.0));
                runtime.clone().apply_pending_item(
                    job.clone(),
                    index,
                    PendingFileItem::new(source.clone(), dst.to_string_lossy().into_owned()),
                    false,
                    ConflictResolution::Fail,
                    0,
                )
            };
            let (a, b) = tokio::join!(copy_item(0), copy_item(1));
            for result in [a, b, copy_item(2).await] {
                let outcome = result.unwrap();
                assert!(outcome.undoable && outcome.install_receipt.is_some());
                assert_eq!(
                    std::fs::read(outcome.installed_path.unwrap()).unwrap(),
                    b"jpeg"
                );
            }
            runtime.complete_job(&job);
        }
    };
    tokio::select! {
        _ = reject => unreachable!(),
        _ = copy => assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2),
    }
}

#[cfg(target_os = "linux")]
tokio::task_local! {
    pub(super) static SSH_READY: Box<dyn Fn(bool) + Send + Sync>;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "scripts/perf-transfer-containers.sh supplies the SSH server and isolated Trash"]
async fn mapped_ssh_container() {
    use std::{env, fs};
    let mount = PathBuf::from(env::var_os("IRIS_FIXTURE_MOUNT").unwrap());
    let mut map = mapping(&mount);
    map.host = "127.0.0.1".into();
    map.ssh_port = env::var("IRIS_FIXTURE_PORT").unwrap().parse().unwrap();
    map.remote_base_path = "/stages".into();
    map.auth = crate::remote_transport::SshAuthKind::Password;
    map.ssh_username = env::var("IRIS_FIXTURE_USER").unwrap();
    map.ssh_password = env::var("IRIS_FIXTURE_PASSWORD").unwrap();
    let local = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&local.path().join("runtime"));
    runtime
        .register_network_mount(&mount, NetworkMountProtocol::Nfs)
        .unwrap();
    runtime.set_remote_transport_mappings(vec![map.clone()]);
    let source = local.path().join("original");
    let payload: Vec<_> = (0u32..600_000).flat_map(u32::to_le_bytes).collect();
    fs::write(&source, &payload).unwrap();
    let remote = mount.join("uploaded");
    let download = local.path().join("downloaded");
    let copy = |job, src: &Path, dst: &Path, index| {
        let object = runtime.object_ref_for_drop_path(src).unwrap();
        runtime.clone().apply_pending_item(
            JobId(job),
            index,
            PendingFileItem::new(object, dst.to_string_lossy().into_owned()),
            false,
            ConflictResolution::Fail,
            0,
        )
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let undoable = SSH_READY
        .scope(Box::new(move |upload| tx.send(upload).unwrap()), async {
            let uploaded = copy(1, &source, &remote, 0).await.unwrap();
            assert!(
                rx.try_recv().unwrap(),
                "mount fallback instead of SSH upload"
            );
            assert!(uploaded.applied);
            assert_eq!(fs::read(&remote).unwrap(), payload);
            let downloaded = copy(1, &remote, &download, 1).await.unwrap();
            assert!(
                !rx.try_recv().unwrap(),
                "mount fallback instead of SSH download"
            );
            assert_eq!(fs::read(&download).unwrap(), payload);
            assert!(downloaded.undoable);
            runtime
                .delete_copy_revision(
                    &download,
                    &downloaded.install_receipt.unwrap(),
                    &runtime.backend_error_guidance(),
                )
                .await
                .unwrap();
            assert!(!download.exists());
            uploaded.undoable
        })
        .await;
    // Force a competing creator after SSH CLOSE, before mounted publication.
    let late = mount.join("late");
    let competing = late.clone();
    let result = SSH_READY
        .scope(
            Box::new(move |_| fs::write(&competing, b"winner").unwrap()),
            copy(1, &source, &late, 2),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(fs::read(&late).unwrap(), b"winner");
    assert_eq!(fs::read_dir(&mount).unwrap().count(), 2);
    let cancel = runtime.clone();
    let interrupted = mount.join("interrupted");
    let result = SSH_READY
        .scope(
            Box::new(move |_| cancel.cancel_job(&JobId(1))),
            copy(1, &source, &interrupted, 3),
        )
        .await;
    assert!(result.is_err());
    assert!(!interrupted.exists());
    assert_eq!(fs::read_dir(&mount).unwrap().count(), 2);
    // Move and replay the reverse operation using the actual install receipt.
    let move_file = |job, from: &Path, to: &Path, replay| {
        let mut item = PendingFileItem::new(
            runtime.object_ref_for_drop_path(from).unwrap(),
            to.to_string_lossy().into_owned(),
        );
        item.replay_source = replay;
        runtime
            .clone()
            .apply_pending_item(JobId(job), 0, item, true, ConflictResolution::Fail, 0)
    };
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
    let moved = mount.join("moved");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    SSH_READY
        .scope(Box::new(move |upload| tx.send(upload).unwrap()), async {
            let result = move_file(3, &source, &moved, None).await.unwrap();
            assert!(result.undoable && !source.exists() && rx.try_recv().unwrap());
            assert_eq!(fs::read(&moved).unwrap(), payload);
            assert_eq!(
                fs::metadata(&moved).unwrap().permissions().mode() & 0o7111,
                0o110
            );
            assert_eq!(fs::read_dir(&mount).unwrap().count(), 3);
            let Some(crate::undo::InstallReceipt::Local {
                source: receipt, ..
            }) = result.install_receipt
            else {
                panic!("no move receipt")
            };
            runtime.complete_job(&JobId(3));
            let reversed = move_file(4, &moved, &source, Some(receipt)).await.unwrap();
            assert!(reversed.undoable && !moved.exists() && !rx.try_recv().unwrap());
            assert_eq!(fs::read(&source).unwrap(), payload);
            assert_eq!(
                fs::metadata(&source).unwrap().permissions().mode() & 0o7111,
                0o110
            );
            runtime.complete_job(&JobId(4));
        })
        .await;
    // Equal size and second-resolution mtime are not evidence for removing a source.
    let wrong = mount.join("wrong");
    fs::create_dir(&wrong).unwrap();
    let decoy = wrong.join("uploaded");
    fs::write(&decoy, vec![0; payload.len()]).unwrap();
    fs::File::open(&decoy)
        .unwrap()
        .set_modified(remote.metadata().unwrap().modified().unwrap())
        .unwrap();
    map.remote_base_path = "/stages/wrong".into();
    runtime.set_remote_transport_mappings(vec![map.clone()]);
    assert!(move_file(5, &remote, &download, None).await.is_err());
    assert!(!download.exists());
    assert_eq!(fs::read(&remote).unwrap(), payload);
    runtime.complete_job(&JobId(5));
    map.remote_base_path = "/unmapped".into();
    runtime.set_remote_transport_mappings(vec![map]);
    let fallback = mount.join("fallback");
    let mounted = copy(2, &source, &fallback, 0).await.unwrap();
    assert_eq!(fs::read(&fallback).unwrap(), payload);
    assert_eq!(mounted.undoable, undoable);
    runtime.complete_job(&JobId(2));
}
