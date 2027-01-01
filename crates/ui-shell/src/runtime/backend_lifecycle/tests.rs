mod webdav;

use super::*;
use crate::i18n::{initialize, tr};

#[test]
fn mounted_smb_and_nfs_backends_register_and_follow_mount_lifecycle() {
    let temp = tempfile::tempdir().unwrap();
    let smb_path = temp.path().join("smb");
    let nfs_path = temp.path().join("nfs");
    std::fs::create_dir_all(&smb_path).unwrap();
    std::fs::create_dir_all(&nfs_path).unwrap();
    let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));

    let smb_id = runtime
        .register_network_mount(&smb_path, NetworkMountProtocol::Smb)
        .unwrap();
    let nfs_id = runtime
        .register_network_mount(&nfs_path, NetworkMountProtocol::Nfs)
        .unwrap();
    assert_ne!(smb_id, nfs_id);
    assert_eq!(runtime.resolve_backend(&smb_path).backend_id, smb_id);
    assert_eq!(runtime.resolve_backend(&smb_path).kind, VolumeKind::Smb);
    assert_eq!(runtime.resolve_backend(&nfs_path).backend_id, nfs_id);
    assert_eq!(runtime.resolve_backend(&nfs_path).kind, VolumeKind::Nfs);

    runtime.sync_mounted_backends(&[]);
    assert_eq!(runtime.resolve_backend(&smb_path).kind, VolumeKind::Local);
    assert_eq!(runtime.resolve_backend(&nfs_path).kind, VolumeKind::Local);

    let volumes = [
        MountedVolume {
            name: "smb".into(),
            mount_path: smb_path.clone(),
            ejectable: true,
            kind: VolumeKind::Smb,
            remote: None,
        },
        MountedVolume {
            name: "nfs".into(),
            mount_path: nfs_path.clone(),
            ejectable: true,
            kind: VolumeKind::Nfs,
            remote: None,
        },
    ];
    runtime.sync_mounted_backends(&volumes);
    assert_eq!(runtime.resolve_backend(&smb_path).kind, VolumeKind::Smb);
    assert_eq!(runtime.resolve_backend(&nfs_path).kind, VolumeKind::Nfs);

    let replacements = [
        MountedVolume {
            name: "nfs replacement".into(),
            mount_path: smb_path.clone(),
            ejectable: true,
            kind: VolumeKind::Nfs,
            remote: None,
        },
        MountedVolume {
            name: "smb replacement".into(),
            mount_path: nfs_path.clone(),
            ejectable: true,
            kind: VolumeKind::Smb,
            remote: None,
        },
    ];
    runtime.sync_mounted_backends(&replacements);
    assert_eq!(runtime.resolve_backend(&smb_path).kind, VolumeKind::Nfs);
    assert_eq!(runtime.resolve_backend(&nfs_path).kind, VolumeKind::Smb);

    runtime.sync_mounted_backends(&[]);
    assert_eq!(runtime.resolve_backend(&smb_path).kind, VolumeKind::Local);
    assert_eq!(runtime.resolve_backend(&nfs_path).kind, VolumeKind::Local);
}

#[tokio::test]
async fn missing_user_root_keeps_only_private_caches_on_disk() {
    let runtime = AppRuntime::initialize_at(None);
    let root = runtime
        .cache_dir("thumbnail-cache")
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    assert!(!runtime.job_store.is_file_backed());
    assert!(runtime
        .cache_directories()
        .iter()
        .all(|dir| dir.starts_with(&root) && dir.is_dir()));
    assert!(runtime.restore_cloud_backends().await.is_empty());
    let result = runtime.mutate_cloud_accounts(|_| Ok(())).await;
    assert!(result.unwrap_err().contains("per-user"));
    assert!(std::fs::read_dir(&root)
        .unwrap()
        .all(|entry| entry.unwrap().path().is_dir()));
    let retained = runtime.clone();
    runtime.shutdown();
    retained.shutdown();
    assert!(!root.exists());
    assert!(retained.cache_directories().is_empty());
}

#[tokio::test]
async fn missing_user_root_and_temp_keeps_local_browsing() {
    let runtime = AppRuntime::initialize_storage(None, None);
    assert!(!runtime.job_store.is_file_backed());
    assert!(runtime.session_cache.is_none());
    assert!(runtime.cache_directories().is_empty());
    assert!(runtime.cloud_accounts_path().is_none());
    assert!(runtime.mutate_cloud_accounts(|_| Ok(())).await.is_err());
    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("photo.jpg"), []).unwrap();
    let resolved = runtime.resolve_backend(local.path());
    let dir = runtime
        .object_ref_for_path(local.path(), &resolved)
        .unwrap();
    let entries = runtime
        .list_directory_children(&dir, &resolved, None)
        .await
        .unwrap();
    assert_eq!(entries[0].name, "photo.jpg");
    runtime.shutdown();
}

#[test]
fn test_runtime_initializers_use_isolated_temporary_storage() {
    let first = AppRuntime::initialize();
    let second = AppRuntime::initialize();
    assert_ne!(first.persistent_dir, second.persistent_dir);
    for rt in [&first, &second, app_runtime()] {
        let root = rt
            .temporary_dir
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .path()
            .to_owned();
        assert!(rt.cloud_accounts_path().unwrap().starts_with(&root));
        assert!(rt
            .cache_directories()
            .iter()
            .all(|path| path.starts_with(&root)));
    }
}

#[test]
fn disconnect_only_removes_the_exact_saved_cloud_root_after_deleting_its_secret() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let backend_id = BackendId("webdav:one".into());
    let other_id = BackendId("pcloud:two".into());
    seed_accounts(
        &runtime,
        &[
            CloudAccountConfig::WebDav {
                backend_id: backend_id.0.clone(),
                display_name: "One".into(),
                base_url: "https://dav.invalid/".into(),
            },
            CloudAccountConfig::PCloud {
                backend_id: other_id.0.clone(),
                display_name: "Two".into(),
                account_id: "two".into(),
                api_base: "https://api.pcloud.com".into(),
                transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
            },
        ],
    );
    let location = runtime.restore_webdav_account(
        backend_id.clone(),
        "One".into(),
        "https://dav.invalid/",
        |id, base| {
            WebDavAdapter::with_credential_loader(id, base, || {
                panic!("disconnect should not load WebDAV credentials")
            })
        },
    );
    let root = Path::new(&location.path);
    for invalid in [
        temp.path().join("webdav:one"),
        root.join("child"),
        virtual_root_path(&BackendId("webdav:unknown".into())),
        virtual_root_path(&BackendId("smb:one".into())),
    ] {
        assert!(!runtime
            .remove_cloud_account(&invalid, |_| panic!("not a saved cloud root"))
            .unwrap());
    }
    assert!(runtime
        .remove_cloud_account(root, |_| Err("keychain unavailable".into()))
        .is_err());
    assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 2);
    assert_eq!(runtime.resolve_backend(root).backend_id, backend_id);
    assert!(runtime.remove_cloud_account(root, |config| {
        assert!(matches!(config, CloudAccountConfig::WebDav { backend_id, .. } if backend_id == "webdav:one"));
        Ok(())
    }).unwrap());
    assert_ne!(runtime.resolve_backend(root).backend_id, backend_id);
    let configs = runtime.load_cloud_accounts().unwrap();
    assert_eq!(configs.len(), 1);
    assert_eq!(cloud_account_backend_id(&configs[0]), other_id.0);
}

fn missing_backend_root(runtime: &AppRuntime, test_dir: &Path) -> ObjectRef {
    // Exercise virtual backend dispatch with a missing local root: no network or keychain.
    let backend_id = BackendId("guidance-test".into());
    let path = runtime
        .register_remote_backend(
            backend_id.clone(),
            "Guidance test".into(),
            StableId("root".into()),
            VolumeKind::OtherNetwork,
            Arc::new(LocalFsAdapter::new(test_dir.join("missing"), backend_id)),
        )
        .path;
    let mut object = runtime
        .object_ref_for_display_path(Path::new(&path), true)
        .unwrap();
    object.display_path = path;
    object
}

#[test]
fn async_backend_errors_follow_ui_locale_at_startup_and_after_change() {
    initialize(Some("ja"));
    let temp = tempfile::tempdir().expect("tempdir");
    let runtime = AppRuntime::initialize_in(temp.path());
    let object = missing_backend_root(&runtime, temp.path());
    let path = object.display_path.clone();

    for (changed_locale, worker_locale) in [(None, "en"), (Some("en"), "ja")] {
        if changed_locale.is_some() {
            runtime.set_ui_locale(changed_locale);
        }
        let guidance = runtime.backend_error_guidance();
        let expected = tr("backend-error-not-found");
        let (runtime, path, object) = (runtime.clone(), path.clone(), object.clone());
        std::thread::spawn(move || {
            initialize(Some(worker_locale));
            assert_ne!(tr("backend-error-not-found"), expected);
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    assert_eq!(
                        runtime
                            .read_directory_entries(&path, true, None, &guidance)
                            .await
                            .unwrap_err(),
                        expected,
                    );
                    assert_eq!(
                        runtime.stat_object(&object, &guidance).await.unwrap_err(),
                        expected
                    );
                    let results = runtime.stat_objects(vec![object], &guidance).await;
                    assert_eq!(results.len(), 1);
                    assert_eq!(results[0].1.as_ref().unwrap_err(), &expected);
                    assert_eq!(
                        runtime
                            .create_folder(&path, "child", &guidance)
                            .await
                            .unwrap_err(),
                        expected
                    );
                });
        })
        .join()
        .unwrap();
    }
}

#[test]
fn backend_error_keeps_launch_locale_while_stat_is_in_flight() {
    initialize(Some("ja"));
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let object = missing_backend_root(&runtime, temp.path());
    let expected = tr("backend-error-not-found");
    let guidance = runtime.backend_error_guidance();

    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            // Hold the only blocking worker so the injected backend's filesystem stat
            // cannot finish before the locale changes. No sleeps or external services.
            let (release, blocked) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            let mut pending = std::pin::pin!(runtime.stat_object(&object, &guidance));
            assert!(iced::futures::poll!(&mut pending).is_pending());

            runtime.set_ui_locale(Some("en"));
            let current = tr("backend-error-not-found");
            assert_ne!(current, expected);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();

            assert_eq!(pending.await.unwrap_err(), expected);
            let new_guidance = runtime.backend_error_guidance();
            assert_eq!(
                runtime
                    .stat_object(&object, &new_guidance)
                    .await
                    .unwrap_err(),
                current,
            );
        });
}

fn seed_accounts(runtime: &AppRuntime, configs: &[CloudAccountConfig]) {
    std::fs::write(
        runtime.cloud_accounts_path().unwrap(),
        serde_json::to_vec(configs).unwrap(),
    )
    .unwrap();
}

#[test]
fn independent_runtimes_serialize_cloud_account_removals() {
    use std::fs::TryLockError;
    use std::sync::mpsc;

    let temp = tempfile::tempdir().unwrap();
    let first = AppRuntime::initialize_in(temp.path());
    let second = AppRuntime::initialize_in(temp.path());
    let first_id = BackendId("webdav:one".into());
    let second_id = BackendId("pcloud:two".into());
    let limit = StdDuration::from_secs(5);
    for rollback in [false, true] {
        seed_accounts(
            &first,
            &[
                CloudAccountConfig::WebDav {
                    backend_id: first_id.0.clone(),
                    display_name: "One".into(),
                    base_url: "https://dav.invalid/".into(),
                },
                CloudAccountConfig::PCloud {
                    backend_id: second_id.0.clone(),
                    display_name: "Two".into(),
                    account_id: "two".into(),
                    api_base: "https://api.pcloud.com".into(),
                    transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                    max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
                },
            ],
        );
        let (deleting, first_is_deleting) = mpsc::channel();
        let (contended, second_has_contended) = mpsc::channel();
        let (first_done, first_result) = mpsc::channel();
        let (second_done, second_result) = mpsc::channel();
        let runtime = Arc::clone(&first);
        let root = virtual_root_path(&first_id);
        let first_worker = std::thread::spawn(move || {
            first_done
                .send(runtime.remove_cloud_account(&root, |_| {
                    deleting.send(()).unwrap();
                    second_has_contended.recv_timeout(limit).unwrap();
                    if rollback {
                        Err("injected deletion failure".into())
                    } else {
                        Ok(())
                    }
                }))
                .unwrap();
        });
        let runtime = Arc::clone(&second);
        let root = virtual_root_path(&second_id);
        let second_worker = std::thread::spawn(move || {
            first_is_deleting.recv_timeout(limit).unwrap();
            // This handle was opened independently, after the config was replaced.
            // Contention is established by the OS rather than inferred from a sleep.
            let probe = runtime.open_cloud_accounts_lock().unwrap();
            assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
            contended.send(()).unwrap();
            second_done
                .send(runtime.remove_cloud_account(&root, |config| {
                    assert_eq!(cloud_account_backend_id(config), "pcloud:two");
                    assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
                    Ok(())
                }))
                .unwrap();
        });
        let expected = if rollback {
            Err("injected deletion failure".into())
        } else {
            Ok(true)
        };
        assert_eq!(first_result.recv_timeout(limit).unwrap(), expected);
        assert_eq!(second_result.recv_timeout(limit).unwrap(), Ok(true));
        first_worker.join().unwrap();
        second_worker.join().unwrap();
        let remaining = first.load_cloud_accounts().unwrap();
        assert_eq!(remaining.len(), usize::from(rollback));
        assert!(remaining
            .iter()
            .all(|account| cloud_account_backend_id(account) == first_id.0));
        assert!(first
            .cloud_accounts_path()
            .unwrap()
            .with_extension("lock")
            .is_file());
    }
}

fn pcloud_effective_limits(runtime: &AppRuntime, backend_id: &BackendId) -> (StdDuration, usize) {
    // BackendAdapter is `Any`, so the registered adapter can be observed through
    // a downcast without changing the generic trait or runtime behavior. The
    // limits are non-secret configuration already held in memory, so reading
    // them performs no credential-store or network I/O.
    let adapter = runtime
        .registry
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(backend_id)
        .expect("replacement pCloud adapter is registered");
    let pcloud = (adapter.as_ref() as &dyn std::any::Any)
        .downcast_ref::<PCloudAdapter>()
        .expect("registered adapter keeps its concrete pCloud type");
    (
        pcloud.transfer_idle_timeout(),
        pcloud.max_list_folder_json_bytes(),
    )
}

#[tokio::test]
async fn pcloud_commits_only_after_validation_and_leaves_config_on_token_save_failure() {
    use std::fs::TryLockError;

    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let other = AppRuntime::initialize_in(temp.path());
    let backend_id = BackendId("pcloud:one".into());
    let api_base = "https://api.pcloud.com";
    seed_accounts(
        &runtime,
        &[CloudAccountConfig::PCloud {
            backend_id: backend_id.0.clone(),
            display_name: "Original".into(),
            account_id: "one".into(),
            api_base: api_base.into(),
            transfer_idle_timeout_secs: 7,
            max_list_folder_json_bytes: 8 * 1024 * 1024,
        }],
    );
    let original = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
    let saved = Arc::new(Mutex::new("OLD"));
    for (validation, write, expected) in [
        (
            Err("injected validation failure"),
            Ok(()),
            "injected validation failure",
        ),
        (
            Ok(()),
            Err("injected token save failure"),
            "injected token save failure",
        ),
        (Ok(()), Ok(()), ""),
    ] {
        let other = Arc::clone(&other);
        let saved = Arc::clone(&saved);
        let validation_probe = other.open_cloud_accounts_lock().unwrap();
        let result = runtime
            .commit_validated_pcloud_account(
                backend_id.clone(),
                "Updated".into(),
                "one".into(),
                api_base.into(),
                move |transfer_idle_timeout_secs, max_list_folder_json_bytes| async move {
                    validation_probe.try_lock().unwrap();
                    assert_eq!(transfer_idle_timeout_secs, 7);
                    assert_eq!(max_list_folder_json_bytes, 8 * 1024 * 1024);
                    let validation_adapter = PCloudAdapter::new_with_base_and_limits(
                        "validation-token".to_string(),
                        BackendId("pcloud:one".into()),
                        api_base.to_string(),
                        StdDuration::from_secs(transfer_idle_timeout_secs),
                        max_list_folder_json_bytes,
                    )
                    .unwrap();
                    // The live validation adapter carries the same effective
                    // limits without touching the network or keychain.
                    assert_eq!(
                        validation_adapter.transfer_idle_timeout(),
                        StdDuration::from_secs(transfer_idle_timeout_secs)
                    );
                    assert_eq!(
                        validation_adapter.max_list_folder_json_bytes(),
                        max_list_folder_json_bytes
                    );
                    drop(validation_adapter);
                    validation.map_err(str::to_owned)
                },
                {
                    let saved = Arc::clone(&saved);
                    move |backend_id, account_id| {
                        assert!(validation.is_ok());
                        assert_eq!((backend_id, account_id), ("pcloud:one", "one"));
                        assert!(matches!(
                            other.open_cloud_accounts_lock().unwrap().try_lock(),
                            Err(TryLockError::WouldBlock)
                        ));
                        write.map_err(str::to_owned)?;
                        *saved.lock().unwrap() = "NEW";
                        Ok(())
                    }
                },
            )
            .await;
        let bytes = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
        if expected.is_empty() {
            assert_eq!(result.unwrap().name, "Updated");
            assert_eq!(*saved.lock().unwrap(), "NEW");
            let configs = runtime.load_cloud_accounts().unwrap();
            assert!(matches!(
                configs.as_slice(),
                [CloudAccountConfig::PCloud {
                    display_name,
                    transfer_idle_timeout_secs: 7,
                    max_list_folder_json_bytes: 8_388_608,
                    ..
                }] if display_name == "Updated"
            ));
            // The replacement adapter itself carries the effective non-default
            // limits; the validation callback and persisted config alone would
            // not prove they reached the registered backend. Synthetic
            // configuration only: no network, token, or keychain I/O.
            assert_eq!(
                pcloud_effective_limits(&runtime, &backend_id),
                (StdDuration::from_secs(7), 8 * 1024 * 1024)
            );
        } else {
            assert_eq!(result.err().as_deref(), Some(expected));
            assert_eq!(*saved.lock().unwrap(), "OLD");
            assert_eq!(bytes, original);
        }
    }
    // Saved-account restoration must preserve the same effective non-default
    // limits on the re-registered adapter. Restoring performs no network or
    // credential-store I/O; it only rebuilds the stored-credential adapter
    // from the persisted synthetic config.
    let restored = runtime.restore_cloud_backends().await;
    assert!(
        restored.iter().any(|location| location.name == "Updated"),
        "restored sidebar keeps the reauthorized label"
    );
    assert_eq!(
        pcloud_effective_limits(&runtime, &backend_id),
        (StdDuration::from_secs(7), 8 * 1024 * 1024)
    );
    // A restart (fresh runtime over the same saved accounts file) must also
    // yield the same effective limits on its own replacement adapter.
    let restarted = AppRuntime::initialize_in(temp.path());
    let restarted_locations = restarted.restore_cloud_backends().await;
    assert!(
        restarted_locations
            .iter()
            .any(|location| location.name == "Updated"),
        "restarted sidebar keeps the reauthorized label"
    );
    assert_eq!(
        pcloud_effective_limits(&restarted, &backend_id),
        (StdDuration::from_secs(7), 8 * 1024 * 1024)
    );
}

#[tokio::test]
async fn pcloud_reauth_rejects_settings_changed_during_validation() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let backend_id = BackendId("pcloud:one".into());
    let api_base = "https://api.pcloud.com";
    seed_accounts(
        &runtime,
        &[CloudAccountConfig::PCloud {
            backend_id: backend_id.0.clone(),
            display_name: "Original".into(),
            account_id: "one".into(),
            api_base: api_base.into(),
            transfer_idle_timeout_secs: 7,
            max_list_folder_json_bytes: 8 * 1024 * 1024,
        }],
    );
    let saved = Arc::new(Mutex::new(false));
    let conflicting = Arc::clone(&runtime);
    let saved_for_commit = Arc::clone(&saved);
    let result = tokio::time::timeout(
        StdDuration::from_secs(10),
        runtime.commit_validated_pcloud_account(
            backend_id.clone(),
            "Updated".into(),
            "one".into(),
            api_base.into(),
            move |_, _| async move {
                // A concurrent settings change lands while validation runs, through
                // the same serialized config mutation path as production updates.
                conflicting
                    .mutate_cloud_accounts(move |runtime| {
                        let pending = runtime.stage_cloud_account_replacement(
                            CloudAccountConfig::PCloud {
                                backend_id: "pcloud:one".into(),
                                display_name: "Concurrent".into(),
                                account_id: "one".into(),
                                api_base: api_base.into(),
                                transfer_idle_timeout_secs: 9,
                                max_list_folder_json_bytes: 9 * 1024 * 1024,
                            },
                        )?;
                        runtime.publish_cloud_accounts(pending)
                    })
                    .await?;
                Ok(())
            },
            move |_, _| {
                *saved_for_commit.lock().unwrap() = true;
                Ok(())
            },
        ),
    )
    .await
    .expect("reauth commit stays bounded");
    assert_eq!(
        result.err().as_deref(),
        Some("pCloud account settings changed during sign-in; please try again")
    );
    assert!(!*saved.lock().unwrap());
    let configs = runtime.load_cloud_accounts().unwrap();
    assert!(matches!(
        configs.as_slice(),
        [CloudAccountConfig::PCloud {
            display_name,
            transfer_idle_timeout_secs: 9,
            max_list_folder_json_bytes: 9_437_184,
            ..
        }] if display_name == "Concurrent"
    ));
}

#[test]
fn pcloud_authorization_state_is_random_and_in_the_url() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let first = runtime
        .begin_pcloud_authorization("client-id", "http://127.0.0.1/iris-pcloud")
        .unwrap();
    let second = runtime
        .begin_pcloud_authorization("client-id", "http://127.0.0.1/iris-pcloud")
        .unwrap();

    assert_eq!(first.state.len(), 32);
    assert!(first.state.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(first.url.contains(&format!("state={}", first.state)));
    assert_ne!(first.state, second.state);
}

#[tokio::test]
async fn pcloud_connect_rejects_a_callback_from_another_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let result = runtime
        .connect_pcloud_account(
            "name".into(),
            "http://127.0.0.1/iris-pcloud#access_token=token&uid=1&hostname=api.pcloud.com&state=other".into(),
            "expected",
            runtime.backend_error_guidance(),
        )
        .await;

    assert!(result
        .unwrap_err()
        .contains("does not match this authorization"));
}
