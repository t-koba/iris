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
fn mapped_native_copy_keeps_unix_trash_eligibility() {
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

    assert!(runtime.has_mapped_parent(&source));
    assert!(runtime.has_mapped_parent(&destination));
    assert!(!runtime.has_mapped_parent(&local_destination));
    assert!(runtime.can_undo_local_copy(&local_destination));
    assert_eq!(runtime.can_undo_local_copy(&destination), cfg!(unix));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn registered_smb_mount_keeps_unmapped_cross_backend_moves() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().join("share");
    let local = temp.path().join("local");
    fs::create_dir_all(&mount).unwrap();
    fs::create_dir_all(&local).unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    runtime
        .register_network_mount(&mount, NetworkMountProtocol::Smb)
        .unwrap();
    let share_path = mount.join("photo.jpg");
    let local_path = local.join("photo.jpg");
    let payload = b"ordinary mounted SMB move";
    fs::write(&share_path, payload).unwrap();

    let move_file = |job, source: &Path, destination: &Path| {
        runtime.clone().apply_pending_item(
            JobId(job),
            0,
            PendingFileItem::new(
                runtime.object_ref_for_drop_path(source).unwrap(),
                destination.to_string_lossy().into_owned(),
            ),
            true,
            ConflictResolution::Fail,
            0,
        )
    };
    let out = move_file(1, &share_path, &local_path).await.unwrap();
    assert!(out.applied && !share_path.exists());
    assert_eq!(fs::read(&local_path).unwrap(), payload);
    runtime.complete_job(&JobId(1));

    let returned = mount.join("returned.jpg");
    let out = move_file(2, &local_path, &returned).await.unwrap();
    assert!(out.applied && !local_path.exists());
    assert_eq!(fs::read(&returned).unwrap(), payload);
    runtime.complete_job(&JobId(2));
}

#[test]
fn mapped_smb_route_requires_a_mapping_on_the_share_side() {
    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().join("mount");
    let local = temp.path().join("local");
    std::fs::create_dir_all(&mount).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
    runtime.set_remote_transport_mappings(vec![mapping(&mount)]);

    assert!(runtime.has_mapped_smb_route(
        VolumeKind::Local,
        &local.join("source"),
        VolumeKind::Smb,
        &mount.join("destination"),
    ));
    assert!(runtime.has_mapped_smb_route(
        VolumeKind::Smb,
        &mount.join("source"),
        VolumeKind::Local,
        &local.join("destination"),
    ));
    assert!(!runtime.has_mapped_smb_route(
        VolumeKind::Local,
        &local.join("source"),
        VolumeKind::Smb,
        &local.join("destination"),
    ));
    assert!(!runtime.has_mapped_smb_route(
        VolumeKind::Smb,
        &local.join("source"),
        VolumeKind::Local,
        &local.join("destination"),
    ));

    let mut ambiguous = mapping(&local);
    ambiguous.id = "m2".into();
    runtime.set_remote_transport_mappings(vec![mapping(&mount), ambiguous]);
    assert!(!runtime.has_mapped_smb_route(
        VolumeKind::Local,
        &local.join("source"),
        VolumeKind::Smb,
        &mount.join("destination"),
    ));

    let mut invalid = mapping(&mount);
    invalid.remote_base_path = "relative".into();
    runtime.set_remote_transport_mappings(vec![invalid]);
    assert!(!runtime.has_mapped_smb_route(
        VolumeKind::Local,
        &local.join("source"),
        VolumeKind::Smb,
        &mount.join("destination"),
    ));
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::runtime) enum Route {
    Upload,
    Download,
    Mount,
}

#[cfg(target_os = "linux")]
tokio::task_local! {
    pub(super) static STAGE_READY: Box<dyn Fn(Route) + Send + Sync>;
}

// Ordinary Copy owns its reader. Observe the first in-flight progress
// between polls, without changing the route or racing a separate task.
#[cfg(target_os = "linux")]
pub(in crate::runtime) async fn observe_mount_copy<F: std::future::Future>(
    copy: F,
    progress: &watch::Sender<ProgressInfo>,
) -> F::Output {
    let mut copy = std::pin::pin!(copy);
    let mut observed = false;
    std::future::poll_fn(|cx| {
        let result = copy.as_mut().poll(cx);
        if !observed && result.is_pending() && progress.borrow().bytes_completed > 0 {
            observed = true;
            let _ = STAGE_READY.try_with(|hook| hook(Route::Mount));
        }
        result
    })
    .await
}

// Report actual EOF, not just admission: the local stage is still private.
#[cfg(target_os = "linux")]
pub(in crate::runtime) fn observe_eof(
    route: Route,
    mut handle: iris_core_domain::types::read_handle::ReadHandle,
) -> iris_core_domain::types::read_handle::ReadHandle {
    use tokio::io::AsyncReadExt;
    let end = futures_util::stream::poll_fn(move |_| {
        let _ = STAGE_READY.try_with(|hook| hook(route));
        std::task::Poll::Ready(None::<std::io::Result<std::io::Cursor<Vec<u8>>>>)
    });
    handle.stream = Box::pin(handle.stream.chain(tokio_util::io::StreamReader::new(end)));
    handle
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
    let undo_copy = async |path: &Path, result: crate::runtime::TransferItemOutcome| {
        assert!(result.applied && result.undoable && runtime.can_undo_local_copy(path));
        assert_eq!(fs::read(path).unwrap(), payload);
        runtime
            .delete_copy_revision(
                path,
                &result.install_receipt.unwrap(),
                &runtime.backend_error_guidance(),
            )
            .await
            .unwrap();
        assert!(!path.exists());
    };
    // Native mounts (including Linux CIFS) share the local backend ID. Use
    // another filesystem so only the device check distinguishes these ends.
    let tmpfs = tempfile::tempdir_in("/dev/shm").unwrap();
    let native = tmpfs.path().join("original");
    fs::write(&native, &payload).unwrap();
    for (job, route) in [(10, Route::Upload), (11, Route::Mount)] {
        runtime.set_remote_transport_mappings(if route == Route::Upload {
            vec![map.clone()]
        } else {
            Vec::new()
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let result = STAGE_READY
            .scope(
                Box::new(move |r| tx.send(r).unwrap()),
                copy(job, &native, &remote, 0),
            )
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), route);
        undo_copy(&remote, result).await;
        runtime.complete_job(&JobId(job));
    }
    assert_eq!(fs::read(&native).unwrap(), payload);
    runtime
        .register_network_mount(&mount, NetworkMountProtocol::Nfs)
        .unwrap();
    runtime.set_remote_transport_mappings(vec![map.clone()]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let undoable = STAGE_READY
        .scope(Box::new(move |route| tx.send(route).unwrap()), async {
            let uploaded = copy(1, &source, &remote, 0).await.unwrap();
            assert_eq!(rx.try_recv().unwrap(), Route::Upload);
            assert!(uploaded.applied);
            assert_eq!(fs::read(&remote).unwrap(), payload);
            // Windows reviews each selected Move under its own job ID.
            let connection = runtime.take_move_connection(&JobId(1)).unwrap();
            let previous = Arc::downgrade(&connection.1);
            runtime.complete_job(&JobId(1));
            runtime.resume_move_connection(&JobId(9001), connection);
            for (job, expected) in [(9001, Route::Download), (3, Route::Mount)] {
                if expected == Route::Mount {
                    runtime.set_remote_transport_mappings(Vec::new());
                }
                let downloaded = copy(job, &remote, &download, 0).await.unwrap();
                if job == 9001 {
                    assert!(previous.upgrade().is_some(), "reconnected between files");
                }
                assert_eq!(rx.try_recv().unwrap(), expected);
                undo_copy(&download, downloaded).await;
                runtime.complete_job(&JobId(job));
            }
            uploaded.undoable
        })
        .await;
    // Exercise both directions with the stage still private. Remove the isolated
    // destination directory to model loss of the stage before publication.
    let mut job = 100;
    for (upload, src, parent) in [
        (true, &source, mount.as_path()),
        (false, &remote, local.path()),
    ] {
        for (moving, ssh) in [(false, true), (false, false), (true, true), (true, false)] {
            runtime.set_remote_transport_mappings(if ssh { vec![map.clone()] } else { Vec::new() });
            let expected = match (ssh, upload) {
                (false, _) => Route::Mount,
                (true, true) => Route::Upload,
                (true, false) => Route::Download,
            };
            let faults = ["conflict", "cancel", "lost stage"]
                .into_iter()
                .chain((ssh && upload && moving).then_some("changed stage"));
            for fault in faults {
                job += 1;
                let dir = tempfile::tempdir_in(parent).unwrap();
                let dst = dir.path().join("target");
                let target = dst.clone();
                let cancel = runtime.clone();
                let (observed, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let result = STAGE_READY
                    .scope(
                        Box::new(move |direction| {
                            observed.send(direction).unwrap();
                            match fault {
                                "conflict" => fs::write(&target, b"winner").unwrap(),
                                "cancel" => cancel.cancel_job(&JobId(job)),
                                "changed stage" => {
                                    // A successful SSH readback must not authorize
                                    // publishing a later, equal-length replacement.
                                    let dir = fs::read_dir(target.parent().unwrap())
                                        .unwrap()
                                        .next()
                                        .unwrap()
                                        .unwrap();
                                    let data = dir.path().join("data");
                                    let len = fs::metadata(&data).unwrap().len();
                                    fs::write(data, vec![0; len as usize]).unwrap();
                                }
                                _ => fs::remove_dir_all(target.parent().unwrap()).unwrap(),
                            }
                        }),
                        runtime.clone().apply_pending_item(
                            JobId(job),
                            0,
                            PendingFileItem::new(
                                runtime.object_ref_for_drop_path(src).unwrap(),
                                dst.to_string_lossy().into_owned(),
                            ),
                            moving,
                            ConflictResolution::Fail,
                            0,
                        ),
                    )
                    .await;
                assert_eq!(rx.try_recv().unwrap(), expected);
                assert!(
                    result.is_err(),
                    "{fault}: upload={upload}, move={moving}, ssh={ssh}"
                );
                assert_eq!(fs::read(src).unwrap(), payload);
                if fault == "conflict" {
                    assert_eq!(fs::read(&dst).unwrap(), b"winner");
                    fs::remove_file(&dst).unwrap();
                }
                assert!(!dst.exists());
                if fault != "lost stage" {
                    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
                }
                if fault != "cancel" {
                    runtime.complete_job(&JobId(job));
                }
            }
        }
    }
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
    for (job, ssh) in [(30, true), (40, false)] {
        runtime.set_remote_transport_mappings(if ssh { vec![map.clone()] } else { Vec::new() });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        STAGE_READY
            .scope(Box::new(move |route| tx.send(route).unwrap()), async {
                let result = move_file(job, &source, &moved, None).await.unwrap();
                assert!(result.undoable && !source.exists());
                assert_eq!(
                    rx.try_recv().unwrap(),
                    if ssh { Route::Upload } else { Route::Mount }
                );
                assert_eq!(fs::read(&moved).unwrap(), payload);
                assert_eq!(
                    fs::metadata(&moved).unwrap().permissions().mode() & 0o7111,
                    0o110
                );
                assert_eq!(fs::read_dir(&mount).unwrap().count(), 2);
                let Some(crate::undo::InstallReceipt::Local {
                    source: receipt, ..
                }) = result.install_receipt
                else {
                    panic!("no move receipt")
                };
                runtime.complete_job(&JobId(job));
                // A replacement with the same size and mtime is not ours to undo.
                let original = mount.join("held");
                fs::rename(&moved, &original).unwrap();
                fs::copy(&original, &moved).unwrap();
                fs::File::open(&moved)
                    .unwrap()
                    .set_modified(original.metadata().unwrap().modified().unwrap())
                    .unwrap();
                assert!(move_file(job + 1, &moved, &source, Some(receipt.clone()))
                    .await
                    .is_err());
                runtime.complete_job(&JobId(job + 1));
                assert!(!source.exists());
                assert_eq!(fs::read(&moved).unwrap(), payload);
                fs::rename(&original, &moved).unwrap();
                let reversed = move_file(job + 2, &moved, &source, Some(receipt))
                    .await
                    .unwrap();
                assert!(reversed.undoable && !moved.exists());
                assert_eq!(
                    rx.try_recv().unwrap(),
                    if ssh { Route::Download } else { Route::Mount }
                );
                assert_eq!(fs::read(&source).unwrap(), payload);
                assert_eq!(
                    fs::metadata(&source).unwrap().permissions().mode() & 0o7111,
                    0o110
                );
                runtime.complete_job(&JobId(job + 2));
            })
            .await;
    }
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
    // The alias is absent on the mapped server. Ignore the decoy entirely
    // and move only the pinned mounted bytes, with the usual receipt.
    let result = STAGE_READY
        .scope(
            Box::new(|route| assert_eq!(route, Route::Mount)),
            move_file(5, &remote, &download, None),
        )
        .await
        .unwrap();
    assert!(result.undoable && !remote.exists());
    assert_eq!(fs::read(&download).unwrap(), payload);
    assert_eq!(fs::read(&decoy).unwrap(), vec![0; payload.len()]);
    runtime.complete_job(&JobId(5));
    map.remote_base_path = "/unmapped".into();
    runtime.set_remote_transport_mappings(vec![map]);
    let fallback = mount.join("fallback");
    let mounted = copy(2, &source, &fallback, 0).await.unwrap();
    assert_eq!(fs::read(&fallback).unwrap(), payload);
    assert_eq!(mounted.undoable, undoable);
    runtime.complete_job(&JobId(2));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "scripts/perf-transfer-containers.sh supplies the Samba/CIFS and SSH servers"]
async fn mapped_smb_container() {
    use std::{env, fs, os::unix::fs::PermissionsExt};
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
        .register_network_mount(&mount, NetworkMountProtocol::Smb)
        .unwrap();
    let source = local.path().join("source");
    let payload: Vec<_> = (0u32..600_000).flat_map(u32::to_le_bytes).collect();
    fs::write(&source, &payload).unwrap();
    // This CIFS fixture mounts files as mode 0600; verified moves preserve it.
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let remote = mount.join("remote-source");
    fs::write(&remote, &payload).unwrap();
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

    // The same mount route is observable when no mapping is configured.
    runtime.set_remote_transport_mappings(Vec::new());
    let fallback = mount.join("fallback");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mounted = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            copy(1, &source, &fallback, 0),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Mount);
    assert!(mounted.applied);
    assert_eq!(fs::read(&fallback).unwrap(), payload);
    fs::remove_file(&fallback).unwrap();
    runtime.complete_job(&JobId(1));
    let fallback_download = local.path().join("fallback-download");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mounted = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            copy(2, &remote, &fallback_download, 0),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Mount);
    assert!(mounted.applied);
    assert_eq!(fs::read(&fallback_download).unwrap(), payload);
    fs::remove_file(&fallback_download).unwrap();
    runtime.complete_job(&JobId(2));

    runtime.set_remote_transport_mappings(vec![map.clone()]);
    let uploaded = mount.join("uploaded-copy");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let copied = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            copy(3, &source, &uploaded, 0),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Upload);
    assert!(copied.applied);
    assert_eq!(fs::read(&uploaded).unwrap(), payload);
    assert_eq!(fs::read(&source).unwrap(), payload);
    fs::remove_file(&uploaded).unwrap();
    runtime.complete_job(&JobId(3));
    let downloaded = local.path().join("downloaded-copy");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let copied = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            copy(4, &remote, &downloaded, 0),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Download);
    assert!(copied.applied && copied.undoable && runtime.can_undo_local_copy(&downloaded));
    assert_eq!(fs::read(&downloaded).unwrap(), payload);
    runtime
        .delete_copy_revision(
            &downloaded,
            &copied.install_receipt.unwrap(),
            &runtime.backend_error_guidance(),
        )
        .await
        .unwrap();
    assert!(!downloaded.exists());
    runtime.complete_job(&JobId(4));

    // Conflicts and cancellation stay per-file after the SFTP route is selected.
    let mut job = 100;
    for (upload, src) in [(true, source.as_path()), (false, remote.as_path())] {
        for moving in [false, true] {
            for fault in ["conflict", "cancel"] {
                job += 1;
                let parent = if upload {
                    mount.as_path()
                } else {
                    local.path()
                };
                let dir = tempfile::tempdir_in(parent).unwrap();
                let dst = dir.path().join("target");
                let target = dst.clone();
                let cancel = runtime.clone();
                let (observed, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let result = STAGE_READY
                    .scope(
                        Box::new(move |direction| {
                            observed.send(direction).unwrap();
                            if fault == "conflict" {
                                fs::write(&target, b"winner").unwrap();
                            } else {
                                cancel.cancel_job(&JobId(job));
                            }
                        }),
                        runtime.clone().apply_pending_item(
                            JobId(job),
                            0,
                            PendingFileItem::new(
                                runtime.object_ref_for_drop_path(src).unwrap(),
                                dst.to_string_lossy().into_owned(),
                            ),
                            moving,
                            ConflictResolution::Fail,
                            0,
                        ),
                    )
                    .await;
                assert_eq!(
                    rx.try_recv().unwrap(),
                    if upload {
                        Route::Upload
                    } else {
                        Route::Download
                    },
                    "{fault}: upload={upload}, move={moving}"
                );
                assert!(result.is_err(), "{fault}: upload={upload}, move={moving}");
                assert_eq!(fs::read(src).unwrap(), payload);
                if fault == "conflict" {
                    assert_eq!(fs::read(&dst).unwrap(), b"winner");
                    fs::remove_file(&dst).unwrap();
                }
                assert!(!dst.exists());
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
                if fault != "cancel" {
                    runtime.complete_job(&JobId(job));
                }
            }
        }
    }

    // Move recovery uses the install receipt and refuses a replaced source.
    let moved = local.path().join("moved");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let result = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            move_file(200, &remote, &moved, None),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Download);
    assert!(result.applied && result.undoable && !remote.exists());
    assert_eq!(fs::read(&moved).unwrap(), payload);
    let Some(crate::undo::InstallReceipt::Local {
        source: receipt, ..
    }) = result.install_receipt
    else {
        panic!("no move receipt")
    };
    runtime.complete_job(&JobId(200));
    let held = local.path().join("held");
    fs::rename(&moved, &held).unwrap();
    fs::copy(&held, &moved).unwrap();
    fs::File::open(&moved)
        .unwrap()
        .set_modified(fs::metadata(&held).unwrap().modified().unwrap())
        .unwrap();
    assert!(move_file(201, &moved, &remote, Some(receipt.clone()))
        .await
        .is_err());
    runtime.complete_job(&JobId(201));
    assert!(moved.exists() && !remote.exists());
    fs::remove_file(&moved).unwrap();
    fs::rename(&held, &moved).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let reversed = STAGE_READY
        .scope(
            Box::new(move |route| tx.send(route).unwrap()),
            move_file(202, &moved, &remote, Some(receipt)),
        )
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), Route::Upload);
    assert!(reversed.applied && reversed.undoable && !moved.exists());
    assert_eq!(fs::read(&remote).unwrap(), payload);
    runtime.complete_job(&JobId(202));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "scripts/perf-transfer-containers.sh runs this report-only equal-result benchmark"]
async fn mapped_smb_application_benchmark() {
    use std::{
        env, fs,
        io::Read,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    fn median(values: &mut [Duration]) -> Duration {
        values.sort_unstable();
        values[values.len() / 2]
    }

    let mount = PathBuf::from(env::var_os("IRIS_FIXTURE_MOUNT").unwrap());
    let mut map = mapping(&mount);
    map.host = "127.0.0.1".into();
    map.ssh_port = env::var("IRIS_FIXTURE_PORT").unwrap().parse().unwrap();
    map.remote_base_path = "/stages".into();
    map.auth = crate::remote_transport::SshAuthKind::Password;
    map.ssh_username = env::var("IRIS_FIXTURE_USER").unwrap();
    map.ssh_password = env::var("IRIS_FIXTURE_PASSWORD").unwrap();

    let byte_count = env::var("IRIS_PERF_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(64 * 1024 * 1024);
    assert!(byte_count > 0);
    let mut payload = vec![0; byte_count];
    fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut payload)
        .unwrap();

    let local = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(&local.path().join("runtime"));
    runtime
        .register_network_mount(&mount, NetworkMountProtocol::Smb)
        .unwrap();
    let move_file = |job, from: &Path, to: &Path| {
        let item = PendingFileItem::new(
            runtime.object_ref_for_drop_path(from).unwrap(),
            to.to_string_lossy().into_owned(),
        );
        runtime
            .clone()
            .apply_pending_item(JobId(job), 0, item, true, ConflictResolution::Fail, 0)
    };

    let mut job = 300;
    for upload in [true, false] {
        let mut mount_times = Vec::new();
        let mut mapped_times = Vec::new();
        let mut mount_validation = Vec::new();
        let mut mapped_validation = Vec::new();
        for repeat in 0..3 {
            for mapped in if repeat % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                job += 1;
                runtime.set_remote_transport_mappings(if mapped {
                    vec![map.clone()]
                } else {
                    Vec::new()
                });
                let stem = format!(
                    "perf-{}-{mapped}-{repeat}",
                    if upload { "upload" } else { "download" }
                );
                let (source, destination) = if upload {
                    (
                        local.path().join(format!("{stem}-source")),
                        mount.join(format!("{stem}-destination")),
                    )
                } else {
                    (
                        mount.join(format!("{stem}-source")),
                        local.path().join(format!("{stem}-destination")),
                    )
                };
                fs::write(&source, &payload).unwrap();
                if upload {
                    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
                }

                let started = Instant::now();
                let (route_tx, mut route_rx) = tokio::sync::mpsc::unbounded_channel();
                let result = STAGE_READY
                    .scope(
                        Box::new(move |route| route_tx.send(route).unwrap()),
                        move_file(job, &source, &destination),
                    )
                    .await
                    .unwrap();
                let elapsed = started.elapsed();
                let expected_route = if mapped {
                    if upload {
                        Route::Upload
                    } else {
                        Route::Download
                    }
                } else {
                    Route::Mount
                };
                assert_eq!(route_rx.try_recv().unwrap(), expected_route);
                assert!(result.applied && result.undoable);
                assert!(!source.exists());

                let verify_started = Instant::now();
                assert_eq!(fs::read(&destination).unwrap(), payload);
                let validation = verify_started.elapsed();
                runtime.complete_job(&JobId(job));

                if mapped {
                    mapped_times.push(elapsed);
                    mapped_validation.push(validation);
                } else {
                    mount_times.push(elapsed);
                    mount_validation.push(validation);
                }
            }
        }
        let mount_total = median(&mut mount_times);
        let mapped_total = median(&mut mapped_times);
        let mount_readback = median(&mut mount_validation);
        let mapped_readback = median(&mut mapped_validation);
        eprintln!(
            "mapped SMB equal-result Move{} bytes={} repeats=3 mount_total_ms={:.2} mapped_sftp_total_ms={:.2} mount_external_readback_ms={:.2} mapped_external_readback_ms={:.2}",
            if upload { "Upload" } else { "Download" },
            byte_count,
            mount_total.as_secs_f64() * 1000.0,
            mapped_total.as_secs_f64() * 1000.0,
            mount_readback.as_secs_f64() * 1000.0,
            mapped_readback.as_secs_f64() * 1000.0,
        );
    }
}
