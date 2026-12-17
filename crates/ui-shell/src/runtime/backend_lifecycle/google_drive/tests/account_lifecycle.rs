use super::*;
use std::net::Ipv4Addr;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::timeout;

const CLIENT: &str = "test-public-id.apps.googleusercontent.com";
const SHARED_ID: &str = "google-drive-shared:0123456789abcdef0123456789abcdef";

fn save_accounts(runtime: &AppRuntime, configs: &[CloudAccountConfig]) {
    runtime
        .publish_cloud_accounts(runtime.stage_cloud_accounts(configs).unwrap())
        .unwrap();
}

fn seed_account(runtime: &AppRuntime) {
    save_accounts(runtime, &[CloudAccountConfig::GoogleDrive(test_account())]);
}

fn test_account() -> DriveAccount {
    DriveAccount {
        backend_id: ID.into(),
        display_name: "Drive".into(),
        client_id: CLIENT.into(),
        scope_uri: SCOPE.as_str().into(),
    }
}

fn register_provider(runtime: &AppRuntime, provider: &DriveTokenProvider<FakeRefresh>) -> PathBuf {
    let backend_id = BackendId(ID.into());
    let client =
        DriveClient::with_token_provider(provider.clone(), DriveLimits::default()).unwrap();
    let adapter = GoogleDriveAdapter::new(client, backend_id.clone());
    let root = virtual_root_path(&backend_id);
    let backends = DriveBackends::new(adapter, provider.revoker(), None, SCOPE).unwrap();
    runtime.register_google_drive_backends(test_account(), backend_id, SCOPE, backends);
    root
}

async fn with_root_response<T>(
    listener: TcpListener,
    connect: impl Future<Output = T>,
    root_is_valid: bool,
    before_reply: impl FnOnce(),
) -> T {
    let serve = async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert!(
            line.starts_with("GET /drive/v3/files/root?"),
            "expected a Drive root metadata request"
        );
        let mut authorized = false;
        loop {
            line.clear();
            assert!(socket.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').expect("expected an HTTP header");
            if name.eq_ignore_ascii_case("authorization") {
                assert!(!authorized, "duplicate Authorization header");
                assert!(
                    value.trim().strip_prefix("Bearer ") == Some(ACCESS),
                    "wrong Authorization bearer"
                );
                authorized = true;
            }
        }
        assert!(authorized, "missing Authorization header");
        before_reply();

        let mime_type = if root_is_valid {
            "application/vnd.google-apps.folder"
        } else {
            "application/octet-stream"
        };
        let body = format!(r#"{{"id":"test-root-id","name":"My Drive","mimeType":"{mime_type}"}}"#);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
    };
    let (result, ()) = timeout(StdDuration::from_secs(5), async {
        tokio::join!(connect, serve)
    })
    .await
    .expect("Drive root validation timed out");
    result
}

async fn connect(
    runtime: &Arc<AppRuntime>,
    tokens: OAuthTokens,
) -> Result<Vec<CloudSidebarLocation>, String> {
    connect_named(runtime, "Drive", tokens).await
}

async fn connect_named(
    runtime: &Arc<AppRuntime>,
    display_name: &str,
    tokens: OAuthTokens,
) -> Result<Vec<CloudSidebarLocation>, String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connect = runtime.connect_google_drive_with(
        display_name.into(),
        CLIENT.into(),
        tokens.scope,
        tokens,
        FakeRefresh::default(),
        |pending, limits| DriveClient::with_loopback_provider(pending, limits, addr),
    );
    with_root_response(listener, connect, true, || {}).await
}

fn disconnect(runtime: &AppRuntime, root: &Path) -> Result<(), String> {
    runtime.disconnect_cloud_account(root, "not saved".into(), &runtime.backend_error_guidance())
}

fn assert_unpersisted(runtime: &AppRuntime, store: &FakeStore) {
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    assert!(store.values.lock().unwrap().is_empty());
    assert!(!runtime.cloud_accounts_path().unwrap().exists());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restore_keeps_accounts_visible_but_fails_closed_on_missing_or_mismatched_grants() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    let id = BackendId(ID.into());
    let missing = runtime.restore_cloud_backends().await.pop().unwrap();
    let root = runtime.resolve_backend(Path::new(&missing.path));
    assert_eq!(root.backend_id, id);
    assert!(matches!(
        root.adapter.connect().await,
        Err(BackendError::Auth(_))
    ));

    for bad in [
        DriveScope::FullDrive.as_str().into(),
        format!("{} ", SCOPE.as_str()),
        format!("{} {}", SCOPE.as_str(), DriveScope::FullDrive.as_str()),
    ] {
        seed_secret(&store, SCOPE.as_str());
        let location = runtime.restore_cloud_backends().await.pop().unwrap();
        let root = runtime.resolve_backend(Path::new(&location.path));
        assert_eq!(root.root_stable_id.0, "root");
        assert_eq!(runtime.restore_cloud_backends().await.len(), 1);
        let reused = runtime.resolve_backend(Path::new(&location.path));
        assert!(Arc::ptr_eq(&root.adapter, &reused.adapter));

        seed_secret(&store, &bad);
        let location = runtime.restore_cloud_backends().await.pop().unwrap();
        let rejected = runtime.resolve_backend(Path::new(&location.path));
        assert!(!Arc::ptr_eq(&root.adapter, &rejected.adapter));
        assert!(matches!(
            rejected.adapter.connect().await,
            Err(BackendError::Auth(_))
        ));
        assert!(runtime.registry.lock().unwrap().get(&id).is_some());
    }
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn ambiguous_shared_drive_label_does_not_fall_back_to_current_backend() {
    let (_temp, runtime, _) = test_runtime();
    let scope = DriveScope::FullDrive;
    let first = connect_named(&runtime, "Team account", fake_tokens(Some(REFRESH), scope))
        .await
        .unwrap();
    let label = crate::runtime::shared_drive_display_name("Team account");
    assert_eq!(
        runtime.resolve_navigation_input(&label, &first[0].path),
        Some(first[1].path.clone())
    );

    connect_named(&runtime, "Team account", fake_tokens(Some(REFRESH), scope))
        .await
        .unwrap();
    let other = connect_named(&runtime, "Other account", fake_tokens(Some(REFRESH), scope))
        .await
        .unwrap();
    assert_eq!(
        runtime.resolve_navigation_input(&label, &other[0].path),
        None
    );
}

#[tokio::test]
async fn connect_and_restore_only_register_shared_drives_for_the_full_grant() {
    for (scope, count) in [(DriveScope::File, 1), (DriveScope::FullDrive, 2)] {
        let (_temp, runtime, store) = test_runtime();
        let locations = connect(&runtime, fake_tokens(Some(REFRESH), scope))
            .await
            .unwrap();
        assert_eq!(locations.len(), count);
        let my_path = Path::new(&locations[0].path);
        let my = runtime.resolve_backend(my_path);
        let suffix = my.backend_id.0.strip_prefix("google-drive:").unwrap();
        let shared_id = BackendId(format!("google-drive-shared:{suffix}"));
        let shared_path = virtual_root_path(&shared_id);
        assert_eq!(my_path, virtual_root_path(&my.backend_id));
        assert_eq!(my.root_stable_id.0, "root");
        assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 1);
        assert_eq!(
            store.load(&my.backend_id.0).unwrap().into_parts().1,
            scope.as_str()
        );
        assert!(store.load(&shared_id.0).is_err());
        let shared = if scope == DriveScope::FullDrive {
            assert_eq!(Path::new(&locations[1].path), shared_path);
            let shared = runtime.resolve_backend(&shared_path);
            assert_eq!(shared.backend_id, shared_id);
            assert_ne!(shared.backend_id, my.backend_id);
            assert_eq!(shared.root_stable_id.0, SHARED_DRIVE_CATALOG_ROOT_ID);
            let revoker = |id: &BackendId| {
                runtime
                    .registered_backends
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|entry| entry.backend_id == *id)
                    .unwrap()
                    .oauth_token_revoker
                    .clone()
                    .unwrap()
            };
            assert!(revoker(&my.backend_id).same_provider(&revoker(&shared_id)));
            Some(shared)
        } else {
            assert!(runtime.registry.lock().unwrap().get(&shared_id).is_none());
            None
        };
        let restored = runtime.restore_cloud_backends().await;
        assert_eq!(restored.len(), count);
        assert_eq!(restored[0].path, locations[0].path);
        assert!(Arc::ptr_eq(
            &my.adapter,
            &runtime.resolve_backend(my_path).adapter
        ));
        if let Some(shared) = shared {
            assert_eq!(restored[1].path, locations[1].path);
            assert!(Arc::ptr_eq(
                &shared.adapter,
                &runtime.resolve_backend(&shared_path).adapter
            ));
            assert_eq!(disconnect(&runtime, &shared_path), Err("not saved".into()));
            let runtime_for_disconnect = Arc::clone(&runtime);
            let my_root = my_path.to_path_buf();
            tokio::task::spawn_blocking(move || disconnect(&runtime_for_disconnect, &my_root))
                .await
                .unwrap()
                .unwrap();
            for (path, backend) in [(my_path, my), (&shared_path, shared)] {
                assert!(runtime
                    .registry
                    .lock()
                    .unwrap()
                    .get(&backend.backend_id)
                    .is_none());
                let root = runtime.object_ref_for_path(path, &backend).unwrap();
                // Retained adapters must both reject listing before dispatching a request.
                assert!(matches!(
                    backend.adapter.list_names(&root, None).await,
                    Err(BackendError::Auth(_))
                ));
            }
            assert!(runtime.restore_cloud_backends().await.is_empty());
        }
    }
}

#[tokio::test]
async fn restore_removes_shared_drives_after_config_removal_or_grant_failure() {
    let (_temp, runtime, store) = test_runtime();
    let full = DriveScope::FullDrive;
    let account = DriveAccount {
        scope_uri: full.as_str().into(),
        ..test_account()
    };
    let shared_id = BackendId(SHARED_ID.into());
    for (configs, expected) in [
        (vec![CloudAccountConfig::GoogleDrive(test_account())], 1),
        (
            vec![CloudAccountConfig::GoogleDrive(DriveAccount {
                scope_uri: "invalid".into(),
                ..account.clone()
            })],
            0,
        ),
        (vec![], 0),
    ] {
        let full_config = [CloudAccountConfig::GoogleDrive(account.clone())];
        save_accounts(&runtime, &full_config);
        seed_secret(&store, full.as_str());
        assert_eq!(
            runtime.restore_cloud_backends().await[1].path,
            virtual_root_path(&shared_id).to_str().unwrap()
        );
        // Changing only the stored grant also suppresses an unverified catalog, while My Drive
        // remains available for account management and will reject requests.
        seed_secret(&store, SCOPE.as_str());
        assert_eq!(runtime.restore_cloud_backends().await.len(), 1);
        assert!(runtime.registry.lock().unwrap().get(&shared_id).is_none());
        seed_secret(&store, full.as_str());
        assert_eq!(runtime.restore_cloud_backends().await.len(), 2);

        save_accounts(&runtime, &configs);
        assert_eq!(runtime.restore_cloud_backends().await.len(), expected);
        let registry = runtime.registry.lock().unwrap();
        assert!(registry.get(&shared_id).is_none());
        assert_eq!(registry.get(&BackendId(ID.into())).is_some(), expected == 1);
    }
}

#[tokio::test]
async fn disconnect_revokes_cached_access_from_a_retained_drive_provider() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(None, SCOPE)))]),
    );
    let root = register_provider(&runtime, &provider);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));

    let runtime_for_disconnect = Arc::clone(&runtime);
    let root_for_disconnect = root.clone();
    tokio::task::spawn_blocking(move || disconnect(&runtime_for_disconnect, &root_for_disconnect))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert!(provider.0.validity.lock().unwrap().access.is_none());
}

#[tokio::test]
async fn restoring_the_same_grant_keeps_the_existing_provider_active() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(None, SCOPE)))]),
    );
    register_provider(&runtime, &provider);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));

    runtime
        .restore_google_drive_account(test_account())
        .await
        .unwrap();

    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert!(provider
        .0
        .session
        .refresher
        .replies
        .lock()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn rejected_grant_replacement_revokes_the_old_cached_provider() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(None, SCOPE)))]),
    );
    register_provider(&runtime, &provider);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));

    seed_secret(&store, DriveScope::FullDrive.as_str());
    runtime
        .restore_google_drive_account(test_account())
        .await
        .unwrap();
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert!(provider.0.validity.lock().unwrap().access.is_none());
}

#[tokio::test]
async fn connect_persists_only_public_settings_and_disconnect_deletes_its_secret() {
    let (_temp, runtime, store) = test_runtime();
    let one = connect(&runtime, fake_tokens(Some(REFRESH), SCOPE))
        .await
        .unwrap();
    let two = connect(&runtime, fake_tokens(Some(REFRESH), SCOPE))
        .await
        .unwrap();
    let root = PathBuf::from(&one[0].path);
    let id = cloud_backend_id_for_root(&root).unwrap();
    assert_ne!(root, Path::new(&two[0].path));
    assert_eq!(runtime.resolve_backend(&root).backend_id, id);
    let public: serde_json::Value =
        serde_json::from_slice(&std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        public[0],
        serde_json::json!({
            "provider": "google_drive", "backend_id": id.0, "display_name": "Drive",
            "client_id": CLIENT, "scope_uri": SCOPE.as_str(),
        })
    );
    assert_eq!(
        store.load(&id.0).unwrap().into_parts(),
        (REFRESH.into(), SCOPE.as_str().into())
    );

    tokio::task::spawn_blocking(move || {
        store.fail_delete.store(true, Ordering::Relaxed);
        assert_eq!(
            disconnect(&runtime, &root),
            Err("could not delete the Google Drive secret".into())
        );
        assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 2);
        assert_eq!(runtime.resolve_backend(&root).backend_id, id);
        store.fail_delete.store(false, Ordering::Relaxed);
        disconnect(&runtime, &root).unwrap();
        assert!(store.load(&id.0).is_err());
        assert_ne!(runtime.resolve_backend(&root).backend_id, id);
        let configs = runtime.load_cloud_accounts().unwrap();
        assert_eq!(configs.len(), 1);
        let remaining = cloud_backend_id_for_root(Path::new(&two[0].path)).unwrap();
        assert_eq!(cloud_account_backend_id(&configs[0]), remaining.0);
        assert!(store.load(&remaining.0).is_ok());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_refreshes_pending_access_and_saves_rotation_only_after_root_validation() {
    const INITIAL: &str = "test-initial-access";
    for expired in [false, true] {
        for root_is_valid in [false, true] {
            let (_temp, runtime, store) = test_runtime();
            let mut tokens = fake_tokens(Some(REFRESH), SCOPE);
            tokens.access_token = INITIAL.into();
            if expired {
                tokens.expires_at = SystemTime::UNIX_EPOCH;
            }
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let refresher =
                FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE)))]);
            let connect = runtime.connect_google_drive_with(
                "Drive".into(),
                CLIENT.into(),
                SCOPE,
                tokens,
                refresher.clone(),
                |pending, limits| {
                    let client =
                        DriveClient::with_loopback_provider(pending.clone(), limits, addr)?;
                    let mut tokens = pending.tokens.try_lock().unwrap();
                    let access = &mut tokens.as_mut().unwrap().access;
                    if expired {
                        assert!(access.is_none());
                    } else {
                        let access = access.as_mut().unwrap();
                        assert!(access.is_fresh(SystemTime::now()));
                        // Cross the refresh deadline after the client has captured its provider.
                        access.refresh_at = SystemTime::UNIX_EPOCH;
                    }
                    Ok(client)
                },
            );
            let result = with_root_response(listener, connect, root_is_valid, || {
                assert!(refresher.replies.lock().unwrap().is_empty());
                assert_unpersisted(&runtime, &store);
            })
            .await;
            if root_is_valid {
                let locations = result.unwrap();
                let [location] = locations.as_slice() else {
                    panic!("expected only My Drive");
                };
                let root = Path::new(&location.path);
                let id = cloud_backend_id_for_root(root).unwrap();
                assert_eq!(store.writes.load(Ordering::Relaxed), 1);
                let (saved_token, saved_grant) = store.load(&id.0).unwrap().into_parts();
                assert!(saved_token == ROTATED, "wrong stored refresh token");
                assert_eq!(saved_grant, SCOPE.as_str());
                assert_eq!(runtime.resolve_backend(root).backend_id, id);
                assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 1);
                let public =
                    std::fs::read_to_string(runtime.cloud_accounts_path().unwrap()).unwrap();
                for secret in [INITIAL, ACCESS, REFRESH, ROTATED] {
                    assert!(!public.contains(secret));
                }
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    "could not validate the Google Drive account"
                );
                assert_unpersisted(&runtime, &store);
            }
        }
    }
}

#[tokio::test]
async fn connect_rejects_invalid_or_mismatched_grants_before_any_writes() {
    let (_temp, runtime, store) = test_runtime();
    for (tokens, expected) in [
        (
            fake_tokens(Some(REFRESH), DriveScope::FullDrive),
            "Google Drive grant does not match the selected scope",
        ),
        (
            fake_tokens(None, SCOPE),
            "Google Drive authorization did not provide a usable refresh token",
        ),
    ] {
        assert_eq!(
            runtime
                .connect_google_drive_with(
                    "Drive".into(),
                    CLIENT.into(),
                    SCOPE,
                    tokens,
                    FakeRefresh::default(),
                    |_, _| panic!("invalid grant reached validation"),
                )
                .await
                .unwrap_err(),
            expected
        );
    }

    let mut tokens = fake_tokens(Some(REFRESH), SCOPE);
    tokens.expires_at = SystemTime::UNIX_EPOCH;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let refresher = FakeRefresh::with_replies([(
        REFRESH,
        Ok(fake_tokens(Some(ROTATED), DriveScope::FullDrive)),
    )]);
    let connect = runtime.connect_google_drive_with(
        "Drive".into(),
        CLIENT.into(),
        SCOPE,
        tokens,
        refresher.clone(),
        |pending, limits| DriveClient::with_loopback_provider(pending, limits, addr),
    );
    let error = timeout(StdDuration::from_secs(5), async {
        tokio::select! {
            _ = listener.accept() => panic!("mismatched refresh grant reached Drive"),
            result = connect => result.unwrap_err(),
        }
    })
    .await
    .expect("mismatched refresh grant did not fail validation");
    assert_eq!(error, "could not validate the Google Drive account");
    assert!(refresher.replies.lock().unwrap().is_empty());
    assert_unpersisted(&runtime, &store);
}

#[tokio::test]
async fn connect_rolls_back_partial_secret_writes_and_failed_config_publication() {
    let (temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    let previous = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(
        connect(&runtime, fake_tokens(Some(REFRESH), SCOPE))
            .await
            .unwrap_err(),
        "could not save the Google Drive secret"
    );
    assert_eq!(
        std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap(),
        previous
    );
    assert!(store.values.lock().unwrap().is_empty());

    std::fs::remove_file(runtime.cloud_accounts_path().unwrap()).unwrap();
    store.fail_save.store(false, Ordering::Relaxed);
    *store.block_publish_at.lock().unwrap() = runtime.cloud_accounts_path();
    assert_eq!(
        connect(&runtime, fake_tokens(Some(REFRESH), SCOPE))
            .await
            .unwrap_err(),
        "could not publish cloud account configuration"
    );
    std::fs::remove_dir(runtime.cloud_accounts_path().unwrap()).unwrap();
    assert!(runtime.load_cloud_accounts().unwrap().is_empty());
    assert!(store.values.lock().unwrap().is_empty());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
    assert!(!std::fs::read_dir(temp.path()).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".tmp")));
}

#[tokio::test]
async fn a_late_rotation_cannot_resurrect_a_disconnected_secret() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let root = virtual_root_path(&BackendId(ID.into()));
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = provider(
        &runtime,
        FakeRefresh {
            gate: Some(gate.clone()),
            ..FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE)))])
        },
    );
    let request = tokio::spawn(async move { provider.access_token().await });
    tokio::time::timeout(StdDuration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || disconnect(&runtime, &root))
        .await
        .unwrap()
        .unwrap();
    gate.1.notify_one();
    assert_eq!(request.await.unwrap(), Err(DriveError::TokenUnavailable));
    assert!(store.values.lock().unwrap().is_empty());
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
}
