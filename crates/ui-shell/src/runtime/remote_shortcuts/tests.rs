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
