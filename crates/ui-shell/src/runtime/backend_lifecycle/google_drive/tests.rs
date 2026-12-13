use super::*;
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::Notify,
    time::timeout,
};

const CLIENT: &str = "test-public-id.apps.googleusercontent.com";
const ID: &str = "google-drive:0123456789abcdef0123456789abcdef";
const SHARED_ID: &str = "google-drive-shared:0123456789abcdef0123456789abcdef";
const ACCESS: &str = "test-access";
const REFRESH: &str = "test-refresh";
const ROTATED: &str = "test-rotated";
const SCOPE: DriveScope = DriveScope::File;

#[derive(Default)]
struct FakeStore {
    values: Mutex<HashMap<String, (String, String)>>,
    writes: AtomicUsize,
    fail_save: AtomicBool,
    fail_delete: AtomicBool,
    block_publish_at: Mutex<Option<PathBuf>>,
}

fn credential_failure() -> CredentialError {
    // Unsafe store diagnostics must never escape the runtime boundary.
    CredentialError::StoreUnavailable {
        message: REFRESH.into(),
    }
}

impl OAuthSecretStore<GoogleDriveSecret> for FakeStore {
    fn load(&self, id: &str) -> Result<GoogleDriveSecret, CredentialError> {
        let (token, grant) = self
            .values
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(credential_failure)?;
        Ok(GoogleDriveSecret::new(token, grant))
    }

    fn save(&self, id: &str, secret: GoogleDriveSecret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.values
            .lock()
            .unwrap()
            .insert(id.into(), secret.into_parts());
        if let Some(path) = self.block_publish_at.lock().unwrap().take() {
            std::fs::create_dir(path).unwrap();
        }
        // A store might report an error after partially committing the write.
        if self.fail_save.load(Ordering::Relaxed) {
            return Err(credential_failure());
        }
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        if self.fail_delete.load(Ordering::Relaxed) {
            return Err(credential_failure());
        }
        self.values.lock().unwrap().remove(id);
        Ok(())
    }
}

type RefreshReply = (&'static str, Result<OAuthTokens, OAuthError>);

#[derive(Clone, Default)]
struct FakeRefresh {
    replies: Arc<Mutex<VecDeque<RefreshReply>>>,
    gate: Option<Arc<(Notify, Notify)>>,
}

impl FakeRefresh {
    fn with_replies(replies: impl Into<VecDeque<RefreshReply>>) -> Self {
        Self {
            replies: Arc::new(Mutex::new(replies.into())),
            gate: None,
        }
    }
}

impl DriveRefresh for FakeRefresh {
    async fn refresh(
        &self,
        refresh_token: &str,
        grant: DriveScope,
    ) -> Result<OAuthTokens, OAuthError> {
        assert_eq!(grant, SCOPE);
        let (expected, reply) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected refresh");
        assert!(refresh_token == expected, "wrong refresh token");
        if let Some(gate) = &self.gate {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        reply
    }
}

fn fake_tokens(refresh_token: Option<&str>, scope: DriveScope) -> OAuthTokens {
    OAuthTokens {
        access_token: ACCESS.into(),
        refresh_token: refresh_token.map(str::to_owned),
        expires_at: SystemTime::now() + StdDuration::from_secs(3600),
        scope,
    }
}

fn test_runtime() -> (tempfile::TempDir, Arc<AppRuntime>, Arc<FakeStore>) {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = AppRuntime::initialize_with_oauth_stores(
        Some(temp.path()),
        None,
        store.clone(),
        Arc::new(CredentialManager::new()),
        Arc::new(CredentialManager::new()),
    );
    (temp, runtime, store)
}

fn seed_secret(store: &FakeStore, grant: &str) {
    store
        .values
        .lock()
        .unwrap()
        .insert(ID.into(), (REFRESH.into(), grant.into()));
}

fn save_accounts(runtime: &AppRuntime, configs: &[CloudAccountConfig]) {
    runtime
        .publish_cloud_accounts(runtime.stage_cloud_accounts(configs).unwrap())
        .unwrap();
}

fn seed_account(runtime: &AppRuntime) {
    save_accounts(runtime, &[CloudAccountConfig::GoogleDrive(test_account())]);
}

fn provider(runtime: &AppRuntime, refresher: FakeRefresh) -> DriveTokenProvider<FakeRefresh> {
    DriveTokenProvider::new(
        DriveRefreshSession {
            refresher,
            grant: SCOPE,
        },
        Arc::clone(&runtime.drive_secrets),
        runtime.cloud_accounts_path(),
        ID.into(),
        None,
    )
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

#[test]
fn cached_access_refreshes_before_expiry_with_a_bounded_short_token_margin() {
    let now = SystemTime::UNIX_EPOCH + StdDuration::from_secs(10_000);
    let long =
        CachedAccess::new_at(ACCESS.into(), now + StdDuration::from_secs(3600), now).unwrap();
    assert_eq!(
        long.refresh_at.duration_since(now).unwrap(),
        StdDuration::from_secs(3570)
    );
    assert!(long.is_fresh(now));
    assert!(!long.is_fresh(long.refresh_at));

    let short = CachedAccess::new_at(ACCESS.into(), now + StdDuration::from_secs(20), now).unwrap();
    assert_eq!(
        short.refresh_at.duration_since(now).unwrap(),
        StdDuration::from_secs(10)
    );
    assert!(short.is_fresh(now));
    assert!(!short.is_fresh(short.refresh_at));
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
async fn concurrent_requests_share_a_refresh_and_persist_rotation_with_the_same_grant() {
    let (_temp, runtime, store) = test_runtime();
    seed_secret(&store, SCOPE.as_str());
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = Arc::new(provider(
        &runtime,
        FakeRefresh {
            gate: Some(gate.clone()),
            ..FakeRefresh::with_replies([
                (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
                (ROTATED, Ok(fake_tokens(None, SCOPE))),
            ])
        },
    ));
    let first = tokio::spawn({
        let provider = provider.clone();
        async move { provider.access_token().await }
    });
    tokio::time::timeout(StdDuration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    let mut second = std::pin::pin!(provider.access_token());
    // Poll the second caller while the first owns the refresh lock.
    std::future::poll_fn(|cx| {
        assert!(second.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    first.abort(); // Must not abandon rotation or release the refresh lock prematurely.
    assert!(first.await.unwrap_err().is_cancelled());
    gate.1.notify_one();
    assert_eq!(
        tokio::time::timeout(StdDuration::from_secs(5), second)
            .await
            .unwrap(),
        Ok(ACCESS.into())
    );
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert_eq!(
        store.load(ID).unwrap().into_parts(),
        (ROTATED.into(), SCOPE.as_str().into())
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);

    provider
        .0
        .validity
        .lock()
        .unwrap()
        .access
        .as_mut()
        .unwrap()
        .refresh_at = SystemTime::UNIX_EPOCH;
    gate.1.notify_one();
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert!(provider
        .0
        .session
        .refresher
        .replies
        .lock()
        .unwrap()
        .is_empty());
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn provider_fails_closed_on_scope_and_credential_errors() {
    let (_temp, runtime, store) = test_runtime();
    let provider = provider(
        &runtime,
        FakeRefresh::with_replies([
            (REFRESH, Err(OAuthError::TokenTimeout)),
            (
                REFRESH,
                Ok(fake_tokens(Some(ROTATED), DriveScope::FullDrive)),
            ),
            (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
        ]),
    );
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    seed_secret(&store, DriveScope::FullDrive.as_str());
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    seed_secret(&store, SCOPE.as_str());
    assert_eq!(provider.access_token().await, Err(DriveError::Timeout));
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert!(provider.0.validity.lock().unwrap().access.is_none());
    assert!(provider
        .0
        .session
        .refresher
        .replies
        .lock()
        .unwrap()
        .is_empty());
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
async fn refresh_racing_with_revocation_neither_returns_nor_persists_a_token() {
    let (_temp, runtime, store) = test_runtime();
    seed_secret(&store, SCOPE.as_str());
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = provider(
        &runtime,
        FakeRefresh {
            gate: Some(gate.clone()),
            ..FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE)))])
        },
    );
    let revoker = provider.revoker();
    let request = tokio::spawn({
        let provider = provider.clone();
        async move { provider.access_token().await }
    });
    tokio::time::timeout(StdDuration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    revoker.revoke();
    gate.1.notify_one();

    assert_eq!(request.await.unwrap(), Err(DriveError::TokenUnavailable));
    assert_eq!(
        store.load(ID).unwrap().into_parts(),
        (REFRESH.into(), SCOPE.as_str().into())
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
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

fn assert_unpersisted(runtime: &AppRuntime, store: &FakeStore) {
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    assert!(store.values.lock().unwrap().is_empty());
    assert!(!runtime.cloud_accounts_path().unwrap().exists());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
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

const DRIVE_FILES: &str = "/drive/v3/files";
const DRIVE_FILE: &str = "/drive/v3/files/uploaded-id";
const DRIVE_UPLOAD: &str = "/upload/drive/v3/files";
const DRIVE_PATCH: &str = "/upload/drive/v3/files/uploaded-id";
const DRIVE_PAYLOAD: &[u8] = b"replacement bytes";

struct DriveRelayFixture {
    _temp: tempfile::TempDir,
    runtime: Arc<AppRuntime>,
    listener: tokio::net::TcpListener,
    root: String,
    source: PathBuf,
    destination: String,
}

mod cross_drive_move;
mod folder_copy;

async fn register_loopback_drive(
    runtime: &AppRuntime,
    id: &str,
) -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let backend_id = BackendId(id.into());
    let client = DriveClient::with_loopback(
        ACCESS,
        DriveLimits::default(),
        listener.local_addr().unwrap(),
    )
    .unwrap();
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Loopback Drive".into(),
        StableId("root".into()),
        VolumeKind::OtherNetwork,
        Arc::new(GoogleDriveAdapter::new(client, backend_id)),
    );
    (listener, location.path)
}

impl DriveRelayFixture {
    async fn new() -> Self {
        let (temp, runtime, _store) = test_runtime();
        let (listener, root) = register_loopback_drive(&runtime, ID).await;
        let source = temp.path().join("source.bin");
        std::fs::write(&source, DRIVE_PAYLOAD).unwrap();
        let destination = Path::new(&root)
            .join("target.bin")
            .to_string_lossy()
            .into_owned();
        Self {
            _temp: temp,
            runtime,
            listener,
            root,
            source,
            destination,
        }
    }

    fn file_metadata(size: usize) -> serde_json::Value {
        serde_json::json!({
            "id": "uploaded-id", "name": "target.bin", "mimeType": "application/octet-stream",
            "parents": ["canonical-root"], "trashed": false, "size": size.to_string(),
        })
    }

    async fn seed_listing(&self, existing_size: Option<usize>) {
        let files = existing_size
            .into_iter()
            .map(Self::file_metadata)
            .collect::<Vec<_>>();
        let listing = serde_json::json!({"files": files}).to_string();
        let guidance = self.runtime.backend_error_guidance();
        let (entries, ()) = tokio::join!(
            self.runtime
                .read_directory_entries(&self.root, true, None, &guidance),
            self.get(DRIVE_FILES, &listing),
        );
        assert_eq!(entries.unwrap().len(), usize::from(existing_size.is_some()));
        assert!(self
            .runtime
            .has_recent_complete_directory_snapshot(&ObjectKey {
                backend_id: BackendId(ID.into()),
                stable_id: StableId("root".into()),
            }));
    }

    async fn get(&self, route: &str, body: &str) {
        assert!(
            drive_exchange(&self.listener, "GET", route, "", body.as_bytes())
                .await
                .is_empty()
        );
    }

    async fn get_folder_shortcut(&self, shortcut: &serde_json::Value, target: &serde_json::Value) {
        let mut shortcut = shortcut.clone();
        let mut target = target.clone();
        let my_drive = shortcut["driveId"].is_null() && target["driveId"].is_null();
        if my_drive {
            if shortcut.get("parents").is_none() {
                shortcut["parents"] = serde_json::json!(["canonical-root"]);
            }
            if target.get("parents").is_none() {
                target["parents"] = serde_json::json!(["canonical-root"]);
            }
        }
        let needs_ancestry = my_drive
            && shortcut["mimeType"] == "application/vnd.google-apps.shortcut"
            && target["mimeType"] == "application/vnd.google-apps.folder"
            && shortcut["shortcutDetails"]["targetId"] == target["id"]
            && !shortcut["trashed"].as_bool().unwrap_or(false)
            && !target["trashed"].as_bool().unwrap_or(false);
        let reads = 1;
        for _ in 0..reads {
            for file in [&shortcut, &target] {
                let id = file["id"].as_str().unwrap();
                self.get(&format!("{DRIVE_FILES}/{id}"), &file.to_string())
                    .await;
            }
        }
        if needs_ancestry {
            self.get(
                &format!("{DRIVE_FILES}/root"),
                &serde_json::json!({
                    "id": "canonical-root", "name": "My Drive",
                    "mimeType": "application/vnd.google-apps.folder"
                })
                .to_string(),
            )
            .await;
        }
    }

    async fn transfer_recording(
        &self,
        job: u64,
        is_move: bool,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        let mut source = self.runtime.object_ref_for_drop_path(&self.source).unwrap();
        source.display_path = self.source.to_string_lossy().into_owned();
        Arc::clone(&self.runtime)
            .apply_pending_item_recording(
                JobId(job),
                0,
                (
                    PendingFileItem {
                        source,
                        destination_path: self.destination.clone(),
                        installed_path: None,
                        undoable: true,
                    },
                    None,
                    None,
                ),
                is_move,
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await
    }

    async fn serve_copy_overwrite(&self, before: &[u8]) {
        let metadata = Self::file_metadata(before.len()).to_string();
        self.get(DRIVE_FILE, &metadata).await; // destination path resolution
        for _ in 0..2 {
            self.get(DRIVE_FILE, &metadata).await;
            self.get(DRIVE_FILE, &metadata).await;
            assert!(drive_exchange(
                &self.listener,
                "GET",
                "/drive/v3/files/uploaded-id?alt=media&supportsAllDrives=true",
                "Content-Type: application/octet-stream\r\n",
                before,
            )
            .await
            .is_empty());
        }
        self.get(
            "/drive/v3/files/root",
            r#"{"id":"canonical-root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#,
        )
        .await;
        self.get(DRIVE_FILE, &metadata).await;
        let session = format!("{DRIVE_PATCH}?upload_id=synthetic");
        let location = format!(
            "Location: http://{}{session}\r\n",
            self.listener.local_addr().unwrap()
        );
        assert_eq!(
            drive_exchange(&self.listener, "PATCH", DRIVE_PATCH, &location, b"").await,
            b"{}"
        );
        let (socket, stored) = drive_request(&self.listener, "PUT", &session).await;
        assert_eq!(stored, DRIVE_PAYLOAD);
        let metadata = Self::file_metadata(stored.len()).to_string();
        drive_reply(socket, "200 OK", "", metadata.as_bytes()).await;
    }
}

#[tokio::test]
async fn workspace_export_copy_uses_the_paste_filename_and_exact_drive_id() {
    copy_drive_export(false).await;
}

#[tokio::test]
async fn shortcut_export_copy_uses_the_alias_filename_and_target_export() {
    copy_drive_export(true).await;
}

async fn copy_drive_export(is_shortcut: bool) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        const FILE: &str = "/drive/v3/files/drawing-id";
        const ALIAS: &str = "/drive/v3/files/shortcut-id";
        const EXPORT: &str = "/drive/v3/files/drawing-id/export?mimeType=image%2Fsvg%2Bxml";
        const PAYLOAD: &[u8] = b"<svg/>";
        let drive = DriveRelayFixture::new().await;
        let target = serde_json::json!({
            "id": "drawing-id", "name": "Floor plan", "mimeType": "application/vnd.google-apps.drawing",
            "size": "123456789", "capabilities": {"canDownload": true},
        });
        let mut shortcut = serde_json::json!({
            "id": "shortcut-id", "name": "Site%Plan/Map", "mimeType": "application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetMimeType": "application/vnd.google-apps.drawing"},
        });
        let listing = serde_json::json!({"files": [if is_shortcut { &shortcut } else { &target }]}).to_string();
        shortcut["shortcutDetails"] = serde_json::json!({"targetId": "drawing-id"});
        let target = target.to_string();
        let shortcut = shortcut.to_string();
        let guidance = drive.runtime.backend_error_guidance();
        let (entries, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let [entry] = entries.unwrap().try_into().expect("one Workspace entry");
        let (name, basename, id) = if is_shortcut {
            ("Site%Plan/Map.svg", "Site%25Plan%2FMap.svg", "shortcut-id")
        } else {
            ("Floor plan.svg", "Floor plan.svg", "drawing-id")
        };
        assert_eq!(entry.name, name);
        assert_eq!(entry.is_symlink, is_shortcut);
        assert!(!entry.is_dir);
        let source = entry.object_ref;
        assert_eq!(source.key.stable_id.0, id);
        assert!(source.display_path.ends_with(basename));
        // Use the same destination basename as the Paste handler, from the listed ObjectRef.
        let destination = drive.runtime.transfer_destination_for_source(drive._temp.path(), &source).unwrap();
        assert_eq!(destination, drive._temp.path().join(basename));
        let item = PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: true,
        };
        let (result, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(
                JobId(1), 0, item, false, ConflictResolution::Fail, 0,
            ),
            async {
                // Source stat for the plan, then current metadata for the read.
                for _ in 0..2 {
                    if is_shortcut {
                        drive.get(ALIAS, &shortcut).await;
                    }
                    drive.get(FILE, &target).await;
                }
                let body = drive_exchange(&drive.listener, "GET", EXPORT, "", PAYLOAD).await;
                assert!(body.is_empty());
            },
        );
        let result = result.unwrap();
        assert!(result.applied);
        assert_eq!(result.bytes_completed, PAYLOAD.len() as u64);
        assert_eq!(std::fs::read(destination).unwrap(), PAYLOAD);
    })
    .await
    .expect("loopback Workspace copy completed");
}

#[tokio::test]
async fn directory_copy_into_a_folder_shortcut_preserves_escaped_child_names() {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let drive = DriveRelayFixture::new().await;
        let source_dir = drive._temp.path().join("Folder");
        std::fs::create_dir(&source_dir).unwrap();
        let local_file = source_dir.join("Sales%2FEMEA");
        std::fs::write(&local_file, DRIVE_PAYLOAD).unwrap();

        let directory = Path::new(&drive.root).join("Folder");
        let slash_path = directory.join("Sales%2FEMEA");
        let percent_path = directory.join("Sales%252FEMEA");
        let folder = serde_json::json!({
            "id": "folder-id", "name": "Folder", "mimeType": "application/vnd.google-apps.folder",
        });
        let shortcut = serde_json::json!({
            "id": "folder-alias", "name": "Folder", "mimeType": "application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetId": "folder-id", "targetMimeType": "application/vnd.google-apps.folder"}
        });
        let slash = serde_json::json!({
            "id": "slash-id", "name": "Sales/EMEA", "mimeType": "application/octet-stream",
            "parents": ["folder-id"], "size": "1",
        });
        let mut percent = DriveRelayFixture::file_metadata(DRIVE_PAYLOAD.len());
        percent["name"] = serde_json::json!("Sales%2FEMEA");
        percent["parents"] = serde_json::json!(["folder-id"]);
        let guidance = drive.runtime.backend_error_guidance();
        let list = |path: String, files: serde_json::Value| {
            let drive = &drive;
            let guidance = &guidance;
            let shortcut = &shortcut;
            let folder = &folder;
            async move {
                let listing = serde_json::json!({"files": files}).to_string();
                let (entries, ()) = tokio::join!(
                    drive
                        .runtime
                        .read_directory_entries(&path, true, None, guidance),
                    async {
                        if path != drive.root {
                            drive.get_folder_shortcut(shortcut, folder).await;
                        }
                        drive.get(DRIVE_FILES, &listing).await;
                    },
                );
                entries.unwrap()
            }
        };
        list(drive.root.clone(), serde_json::json!([&shortcut])).await;
        let directory_string = directory.to_string_lossy().into_owned();
        let [slash_entry] = list(directory_string.clone(), serde_json::json!([&slash]))
            .await
            .try_into()
            .expect("one Drive child");

        let runtime = &drive.runtime;
        let file = runtime.object_ref_for_drop_path(&local_file).unwrap();
        assert_eq!(
            runtime
                .transfer_destination_for_source(&directory, &file)
                .unwrap(),
            percent_path
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(&directory, &slash_entry.object_ref)
                .unwrap(),
            slash_path
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(drive._temp.path(), &file)
                .unwrap(),
            drive._temp.path().join("Sales%2FEMEA"),
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(drive._temp.path(), &slash_entry.object_ref)
                .unwrap(),
            drive._temp.path().join("Sales%2FEMEA"),
        );
        let lookup = |path: &Path| runtime.object_ref_for_display_path(path, false).unwrap();
        assert_eq!(lookup(&slash_path).key.stable_id.0, "slash-id");
        assert!(lookup(&percent_path)
            .key
            .stable_id
            .0
            .starts_with("pending:"));

        let mut source = runtime.object_ref_for_drop_path(&source_dir).unwrap();
        source.display_path = source_dir.to_string_lossy().into_owned();
        let item = PendingFileItem {
            source,
            destination_path: directory_string.clone(),
            installed_path: None,
            undoable: true,
        };
        let (result, ()) = tokio::join!(
            Arc::clone(runtime).apply_pending_item(
                JobId(9_001_004),
                0,
                item,
                false,
                ConflictResolution::Overwrite,
                0
            ),
            async {
                for _ in 0..3 {
                    drive.get_folder_shortcut(&shortcut, &folder).await;
                }
                drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
                let session = format!("{DRIVE_UPLOAD}?upload_id=synthetic");
                let location = format!(
                    "Location: http://{}{session}\r\n",
                    drive.listener.local_addr().unwrap()
                );
                let body =
                    drive_exchange(&drive.listener, "POST", DRIVE_UPLOAD, &location, b"").await;
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"name": "Sales%2FEMEA", "parents": ["folder-id"]})
                );
                let (socket, bytes) = drive_request(&drive.listener, "PUT", &session).await;
                assert_eq!(bytes, DRIVE_PAYLOAD);
                drive_reply(socket, "200 OK", "", percent.to_string().as_bytes()).await;
            },
        );
        assert!(result.unwrap().applied);
        list(directory_string, serde_json::json!([slash, percent])).await;
        assert_eq!(lookup(&slash_path).key.stable_id.0, "slash-id");
        assert_eq!(lookup(&percent_path).key.stable_id.0, "uploaded-id");
    })
    .await
    .expect("loopback folder copy completed");
}

#[tokio::test]
async fn local_relay_overwrites_the_exact_listed_drive_file() {
    tokio::time::timeout(StdDuration::from_secs(10), async {
        let drive = DriveRelayFixture::new().await;
        let before = b"x";
        drive.seed_listing(Some(before.len())).await;
        let ((result, overwrites), ()) = tokio::join!(
            drive.transfer_recording(9_001_001, false),
            drive.serve_copy_overwrite(before),
        );
        let result = result.unwrap();
        assert!(!result.undoable, "this must not enter path-based Copy Undo");
        assert_eq!(overwrites.len(), 1);
        assert!(overwrites[0].drive_overwrite.is_some());
        assert_eq!(result.bytes_completed, DRIVE_PAYLOAD.len() as u64);
        assert_eq!(
            result.installed_path.as_deref(),
            Some(drive.destination.as_str())
        );
        assert_eq!(std::fs::read(&drive.source).unwrap(), DRIVE_PAYLOAD);
        let known = drive.runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&BackendId(ID.into())];
        assert_eq!(
            paths.parent("target.bin", &StableId("uploaded-id".into())),
            Some(&StableId("root".into()))
        );
    })
    .await
    .expect("loopback Drive overwrite completed");
}

#[tokio::test]
async fn local_relay_move_refuses_before_drive_transfer() {
    for existing_size in [None, Some(1)] {
        tokio::time::timeout(StdDuration::from_secs(5), async {
            let drive = DriveRelayFixture::new().await;
            drive.seed_listing(existing_size).await;
            let (result, overwrites) = tokio::select! {
                biased;
                request = async {
                    // Preflight stats a listed target by ID; a complete empty listing needs no stat.
                    if let Some(size) = existing_size {
                        drive.get(DRIVE_FILE, &DriveRelayFixture::file_metadata(size).to_string()).await;
                    }
                    drive.listener.accept().await
                } => panic!("unexpected Drive request after destination preflight: {request:?}"),
                result = drive.transfer_recording(9_001_002, true) => result,
            };
            let guidance = drive.runtime.backend_error_guidance();
            let expected = if existing_size.is_some() {
                &guidance.drive_existing_target_move_unsupported
            } else {
                &guidance.cross_backend_move_unsupported
            };
            assert_eq!(result.unwrap_err().message(), expected);
            assert!(overwrites.is_empty());
            assert_eq!(std::fs::read(&drive.source).unwrap(), DRIVE_PAYLOAD);
        })
        .await
        .expect("loopback Drive Move refusal completed");
    }
}

#[tokio::test]
async fn create_folder_with_slash_keeps_identity_and_undo_preserves_folder() {
    use serde_json::json;

    tokio::time::timeout(StdDuration::from_secs(10), async {
        let drive = DriveRelayFixture::new().await;
        let runtime = &drive.runtime;
        let guidance = runtime.backend_error_guidance();
        let name = "Sales/EMEA%";
        let path = format!("{}/Sales%2FEMEA%25", drive.root);
        let parent = drive.source.parent().unwrap().to_str().unwrap();
        std::fs::create_dir(Path::new(parent).join("Sales")).unwrap();
        assert!(runtime.create_folder(parent, name, &guidance).await.is_err());
        assert!(!Path::new(parent).join(name).exists());
        for invalid in ["", "  ", ".", "..", "a\\b", "a/\0b"] {
            assert!(runtime.create_folder_name_error(&drive.root, invalid).is_some());
        }
        drive.seed_listing(None).await;
        let backend = BackendId(ID.into());
        let raw_path = format!("{}/{name}", drive.root);
        for candidate in [&path, &raw_path] {
            runtime.remember_negative_path(&backend, candidate, NegativeCacheKind::MissingPath);
        }

        let metadata = |id: &str, name: &str, trashed: bool| json!({
            "id": id, "name": name, "mimeType": "application/vnd.google-apps.folder",
            "parents": ["canonical-root"], "trashed": trashed,
        });
        let serve_create = async |id: &str| {
            drive.get("/drive/v3/files/root", r#"{"id":"canonical-root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#).await;
            drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
            let body = drive_exchange(&drive.listener, "POST", DRIVE_FILES, "", metadata(id, name, false).to_string().as_bytes()).await;
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), json!({
                "name": name, "mimeType": "application/vnd.google-apps.folder", "parents": ["canonical-root"],
            }));
        };
        let (created, ()) = tokio::join!(
            runtime.create_folder(&drive.root, name, &guidance),
            serve_create("slash-id"),
        );
        let CreatedFolder::Drive(created) = created.unwrap() else { panic!("missing Drive creation receipt") };
        assert_eq!(created.display_path, path);
        assert!(!runtime.negative_cache_contains(&backend, &path, NegativeCacheKind::MissingPath));
        assert!(runtime.negative_cache_contains(&backend, &raw_path, NegativeCacheKind::MissingPath));
        assert_eq!(created.key.stable_id.0, "slash-id");
        assert!(!runtime.has_recent_complete_directory_snapshot(&ObjectKey {
            backend_id: created.key.backend_id.clone(), stable_id: StableId("root".into()),
        }));
        // A concurrent Drive client can create a same-name sibling. A literal percent name is distinct, too.
        let listing = json!({"files": [
            metadata("slash-id", name, false),
            metadata("sibling-id", name, false),
            metadata("literal-id", "Sales%2FEMEA%", false),
        ]}).to_string();
        let (entries, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let entries = entries.unwrap();
        assert_eq!(entries.iter().filter(|entry| entry.name == name && entry.object_ref.display_path == path).count(), 2);
        let literal = entries.iter().find(|entry| entry.object_ref.key.stable_id.0 == "literal-id").unwrap();
        assert_eq!(literal.object_ref.display_path, format!("{}/Sales%252FEMEA%25", drive.root));

        let nonempty = json!({"files": [DriveRelayFixture::file_metadata(0)]}).to_string();
        let (undo, ()) = tokio::join!(
            runtime.undo_created_drive_folder(&created, &guidance),
            async {
                drive.get("/drive/v3/files/slash-id", &metadata("slash-id", name, false).to_string()).await;
                drive.get(DRIVE_FILES, &nonempty).await;
            },
        );
        assert!(undo.unwrap_err().contains("not empty"));
        let serve_trash = async |id: &str| {
            let body = drive_exchange(&drive.listener, "PATCH", &format!("/drive/v3/files/{id}"), "", metadata(id, name, true).to_string().as_bytes()).await;
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), json!({"trashed": true}));
        };
        let (undo, ()) = tokio::join!(runtime.undo_created_drive_folder(&created, &guidance), async {
            drive.get("/drive/v3/files/slash-id", &metadata("slash-id", name, false).to_string()).await;
            drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
        });
        assert!(undo.unwrap_err().contains("the folder was preserved"));
        let sibling = entries.into_iter().find(|entry| entry.object_ref.key.stable_id.0 == "sibling-id").unwrap();
        let sibling = [sibling.object_ref];
        let (deleted, ()) = tokio::join!(
            runtime.delete_objects(&sibling, false, &guidance),
            serve_trash("sibling-id"),
        );
        deleted.unwrap();

        let (redone, ()) = tokio::join!(
            runtime.recreate_drive_folder(&created, &guidance),
            serve_create("redone-id"),
        );
        let CreatedFolder::Drive(redone) = redone.unwrap() else { panic!("missing Drive redo receipt") };
        assert_eq!(redone.display_path, path);
        assert_eq!(redone.key.stable_id.0, "redone-id");
    }).await.expect("loopback folder operations completed");
}

#[tokio::test]
async fn undo_drive_folder_does_not_trash_a_child_added_after_the_empty_probe() {
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    let drive = DriveRelayFixture::new().await;
    let folder = ObjectRef {
        key: ObjectKey {
            backend_id: BackendId(ID.into()),
            stable_id: StableId("folder-id".into()),
        },
        parent_stable_id: Some(StableId("canonical-root".into())),
        display_path: format!("{}/folder", drive.root),
        context: None,
        local_path_is_lossy: false,
    };
    let metadata = json!({
        "id": "folder-id", "name": "folder", "mimeType": "application/vnd.google-apps.folder",
        "parents": ["canonical-root"], "trashed": false,
    });
    let runtime = Arc::clone(&drive.runtime);
    let guidance = runtime.backend_error_guidance();
    let mut undo =
        tokio::spawn(async move { runtime.undo_created_drive_folder(&folder, &guidance).await });

    let scenario = tokio::time::timeout(StdDuration::from_secs(2), async {
        drive
            .get("/drive/v3/files/folder-id", &metadata.to_string())
            .await;
        let (mut socket, body) = drive_request(&drive.listener, "GET", DRIVE_FILES).await;
        assert!(body.is_empty());
        let mut server_children = Vec::new();
        let empty_snapshot = json!({"files": server_children.clone()}).to_string();
        assert!(server_children.is_empty());
        let (partial, remainder) = empty_snapshot.as_bytes().split_at(br#"{"files":"#.len());
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            empty_snapshot.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(partial).await.unwrap();
        // The query snapshot is empty; a separate client adds this child before
        // the stale empty response lets Undo attempt its next operation.
        server_children.push(json!({
            "id": "late-child", "name": "late", "mimeType": "application/octet-stream"
        }));
        socket.write_all(remainder).await.unwrap();
        drop(socket);

        let (result, attempted_trash) = tokio::select! {
            result = &mut undo => (result.expect("undo task panicked"), false),
            (socket, request_body) = drive_request(
                &drive.listener,
                "PATCH",
                "/drive/v3/files/folder-id",
            ) => {
                assert_eq!(request_body, br#"{"trashed":true}"#);
                drop(socket);
                (Err("unexpected Trash request".to_owned()), true)
            }
        };
        (result, attempted_trash, server_children.len())
    })
    .await;
    let (result, attempted_trash, concurrent_child_count) = match scenario {
        Ok(result) => result,
        Err(_) => {
            undo.abort();
            panic!("Undo did not finish after the empty Drive listing");
        }
    };
    if attempted_trash {
        undo.abort();
    }
    assert_eq!(concurrent_child_count, 1);
    assert!(
        !attempted_trash,
        "Undo must not Trash a folder after its empty probe"
    );
    assert!(result.unwrap_err().contains("the folder was preserved"));
}

async fn drive_exchange(
    listener: &tokio::net::TcpListener,
    method: &str,
    route: &str,
    extra_headers: &str,
    response: &[u8],
) -> Vec<u8> {
    let (socket, body) = drive_request(listener, method, route).await;
    drive_reply(socket, "200 OK", extra_headers, response).await;
    body
}

/// Read one request. A path with no query only pins the endpoint.
async fn drive_request(
    listener: &tokio::net::TcpListener,
    method: &str,
    route: &str,
) -> (tokio::net::TcpStream, Vec<u8>) {
    let (socket, actual_method, target, body) = read_drive_request(listener).await;
    assert_eq!(actual_method, method);
    if route.contains('?') {
        assert_eq!(target, route);
    } else {
        assert_eq!(target.split('?').next(), Some(route));
    }
    (socket, body)
}

async fn read_drive_request(
    listener: &tokio::net::TcpListener,
) -> (tokio::net::TcpStream, String, String, Vec<u8>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let target = parts.next().unwrap().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (header, value) = line.split_once(':').unwrap();
        if header.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (socket.into_inner(), method, target, body)
}

async fn drive_reply(
    mut socket: tokio::net::TcpStream,
    status: &str,
    extra_headers: &str,
    response: &[u8],
) {
    use tokio::io::AsyncWriteExt;
    let headers = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n",
        response.len()
    );
    socket.write_all(headers.as_bytes()).await.unwrap();
    socket.write_all(response).await.unwrap();
}

#[tokio::test]
async fn exact_drive_rename_move_and_replay_preserve_the_alias_id_and_encoded_name() {
    use serde_json::{json, Value};
    const ALIAS: &str = "/drive/v3/files/alias-id";
    const ROOT: &str = "/drive/v3/files/root";
    const FOLDER: &str = "application/vnd.google-apps.folder";
    let drive = DriveRelayFixture::new().await;
    let guidance = drive.runtime.backend_error_guidance();
    let root = json!({"id":"canonical-root", "name":"My Drive", "mimeType": FOLDER});
    let folder = json!({"id":"folder-id", "name":"Destination", "mimeType": FOLDER, "parents":["canonical-root"]});
    let destination_shortcut = json!({"id":"folder-alias", "name":"Destination", "mimeType":"application/vnd.google-apps.shortcut", "parents":["canonical-root"], "shortcutDetails":{"targetId":"folder-id", "targetMimeType":FOLDER}});
    let alias = |name: &str, parent: &str| {
        json!({
            "id":"alias-id", "name": name, "mimeType":"application/vnd.google-apps.shortcut",
            "parents":[parent], "shortcutDetails": {"targetId":"never-read", "targetMimeType":"application/vnd.google-apps.drawing"},
        })
    };
    let listener = &drive.listener;
    let patch = |body: Value, response: Value, old_parent: Option<&str>| {
        let mut url = reqwest::Url::parse(&format!("http://localhost{ALIAS}")).unwrap();
        url.query_pairs_mut()
            .append_pair(
                "fields",
                "id,name,mimeType,parents,driveId,trashed,resourceKey,shortcutDetails(targetMimeType,targetResourceKey)",
            )
            .append_pair("supportsAllDrives", "true");
        if let Some(old_parent) = old_parent {
            url.query_pairs_mut()
                .append_pair("addParents", response["parents"][0].as_str().unwrap())
                .append_pair("removeParents", old_parent);
        }
        async move {
            let route = format!("{ALIAS}?{}", url.query().unwrap());
            let got = drive_exchange(
                listener,
                "PATCH",
                &route,
                "",
                response.to_string().as_bytes(),
            )
            .await;
            assert_eq!(serde_json::from_slice::<Value>(&got).unwrap(), body);
        }
    };
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let (listed, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            async { drive.get(DRIVE_FILES, &json!({"files":[alias("Old/Name", "canonical-root"), destination_shortcut]}).to_string()).await },
        );
        let listed = listed.unwrap();
        let source = &listed.iter().find(|entry| entry.is_symlink).unwrap().object_ref;
        assert!(source.display_path.ends_with("Old%2FName.svg"));
        let (renamed, ()) = tokio::join!(drive.runtime.rename_object(source, "100% new", &guidance), async {
            drive.get(ALIAS, &alias("Old/Name", "canonical-root").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
            drive.get(DRIVE_FILES, &json!({"files":[alias("Old/Name", "canonical-root"), destination_shortcut]}).to_string()).await;
            patch(json!({"name":"100% new"}), alias("100% new", "canonical-root"), None).await;
        });
        let renamed = renamed.unwrap().unwrap();
        assert_eq!(renamed.after.object.key, source.key);
        assert!(renamed.after.object.display_path.ends_with("100%25 new.svg"));
        assert_eq!(renamed.before.name, "Old/Name");
        assert_eq!(renamed.after.name, "100% new");
        let (refreshed, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            async { drive.get(DRIVE_FILES, &json!({"files":[alias("100% new", "canonical-root"), destination_shortcut]}).to_string()).await },
        );
        assert!(refreshed.unwrap().iter().any(|entry| {
            entry.object_ref.key == renamed.after.object.key
                && entry.object_ref.parent_stable_id == renamed.after.object.parent_stable_id
                && entry.object_ref.display_path == renamed.after.object.display_path
        }));
        let parent = Path::new(&drive.root).join("Destination");
        let destination = drive.runtime.transfer_destination_for_source(&parent, &renamed.after.object).unwrap();
        let item = PendingFileItem {
            source: renamed.after.object.clone(), destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None, undoable: true,
        };
        let (blocked, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(JobId(20), 0, item.clone(), true, ConflictResolution::Overwrite, 0),
            async {
                drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, &json!({"files":[{"id":"occupied", "name":"100% new.svg", "mimeType":"text/plain", "parents":["folder-id"]}]}).to_string()).await;
            }
        );
        assert!(blocked.is_err());
        let (outcome, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(JobId(21), 0, item, true, ConflictResolution::Fail, 0),
            async {
                drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, "{\"files\":[]}").await;
                patch(json!({}), alias("100% new", "folder-id"), Some("canonical-root")).await;
            }
        );
        let outcome = outcome.unwrap();
        assert!(outcome.applied && outcome.undoable);
        let receipt = outcome.exact_move.unwrap();
        assert_eq!(receipt.after.object.key, source.key);
        assert_eq!(receipt.after.object.parent_stable_id, Some(StableId("folder-alias".into())));
        assert_eq!(outcome.installed_path.as_deref(), destination.to_str());
        for (from, to, previous, next) in [
            (&receipt.after, &receipt.before, "folder-id", "canonical-root"),
            (&receipt.before, &receipt.after, "canonical-root", "folder-id"),
        ] {
            let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(from, to, &guidance), async {
                drive.get(ALIAS, &alias("100% new", previous).to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, "{\"files\":[]}").await;
                patch(json!({}), alias("100% new", next), Some(previous)).await;
            });
            result.unwrap();
        }
        // The file is still in the moved-to folder: a stale rename Undo must stop before PATCH.
        let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(&renamed.after, &renamed.before, &guidance), async {
            drive.get(ALIAS, &alias("100% new", "folder-id").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
        });
        assert!(result.is_err());
        // After the file is back under its original parent, replay restores the raw
        // name, including the slash, not its encoded or export-suffixed display name.
        let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(&renamed.after, &renamed.before, &guidance), async {
            drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
            drive.get(DRIVE_FILES, &json!({"files":[alias("100% new", "canonical-root"), destination_shortcut]}).to_string()).await;
            patch(json!({"name":"Old/Name"}), alias("Old/Name", "canonical-root"), None).await;
        });
        result.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn pane_opens_a_folder_shortcut_by_alias_and_revalidates_an_empty_listing() {
    use crate::messages::{Message, PaneMessage};
    use crate::state::{AppState, DirectoryTarget};
    use serde_json::json;
    tokio::time::timeout(StdDuration::from_secs(5), async {
        const FOLDER: &str = "application/vnd.google-apps.folder";
        let drive = DriveRelayFixture::new().await;
        let runtime = &drive.runtime;
        let guidance = runtime.backend_error_guidance();
        let mut alias = json!({
            "id":"shortcut-id", "name":"Team/Docs", "mimeType":"application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetMimeType": FOLDER},
        });
        let listing = json!({"files": [&alias]}).to_string();
        alias["shortcutDetails"] = json!({"targetId": "physical-id"});
        let mut folder = json!({"id":"physical-id", "name":"Different name", "mimeType": FOLDER});
        let (listed, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let [entry] = listed.unwrap().try_into().expect("one shortcut row");
        assert!(entry.is_dir && entry.is_symlink);
        let object = entry.object_ref.clone();
        assert_eq!(object.key.stable_id.0, "shortcut-id");
        assert_eq!(object.display_path, format!("{}/Team%2FDocs", drive.root));
        let mut state = AppState::default();
        state.pane_mut(0).replace_entries(vec![entry]);
        let _task = crate::update::update(&mut state, Message::Pane(0, PaneMessage::NavigateTo(0)));
        let DirectoryTarget::Object(target) = state.pane(0).directory_target() else {
            panic!("opening a Drive folder must use its exact object reference");
        };
        assert_eq!(target.key, object.key);
        assert_eq!(target.display_path, object.display_path);
        assert_eq!(target.parent_stable_id, object.parent_stable_id);
        let (children, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            async {
                drive.get_folder_shortcut(&alias, &folder).await;
                drive.get(DRIVE_FILES, r#"{"files": [{"id":"child-id","name":"Example.txt","mimeType":"text/plain"}]}"#).await;
            },
        );
        let [child] = children.unwrap().try_into().expect("one target child");
        assert_eq!(child.object_ref.key.stable_id.0, "child-id");
        assert_eq!(child.object_ref.parent_stable_id.as_ref(), Some(&target.key.stable_id));
        assert_eq!(child.object_ref.display_path, format!("{}/Example.txt", target.display_path));
        let (empty, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            async {
                drive.get_folder_shortcut(&alias, &folder).await;
                drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
            },
        );
        assert!(empty.unwrap().is_empty());
        // Reopening with a recent empty snapshot must still check the now-trashed target.
        folder["trashed"] = json!(true);
        let (stale, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            drive.get_folder_shortcut(&alias, &folder),
        );
        assert!(stale.is_err());
    }).await.unwrap();
}

const DRIVE_LOCAL_SOURCE: &str = "/drive/v3/files/download-id";

impl DriveRelayFixture {
    fn download_source(&self) -> PendingFileItem {
        PendingFileItem {
            source: ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId(ID.into()),
                    stable_id: StableId("download-id".into()),
                },
                parent_stable_id: Some(StableId("canonical-root".into())),
                display_path: Path::new(&self.root)
                    .join("source.bin")
                    .to_string_lossy()
                    .into_owned(),
                context: None,
                local_path_is_lossy: false,
            },
            destination_path: self.download_path().to_string_lossy().into_owned(),
            undoable: true,
            installed_path: None,
        }
    }

    fn download_path(&self) -> PathBuf {
        self.source.with_file_name("download.bin")
    }

    async fn seed_download_move(
        &self,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        crate::runtime::transfer_driver::tests::seed_legacy_drive_move(
            &self.runtime,
            self.download_source(),
        )
        .await
    }

    async fn download_metadata(&self, version: u64, trashed: bool) {
        self.get(
            DRIVE_LOCAL_SOURCE,
            &download_metadata(version, trashed).to_string(),
        )
        .await;
    }

    async fn serve_download_copy(&self) {
        self.download_metadata(1, false).await;
        self.get(
            DRIVE_FILES,
            &serde_json::json!({"files":[download_metadata(1, false)]}).to_string(),
        )
        .await;
        for metadata_reads in [1, 2] {
            for _ in 0..metadata_reads {
                self.download_metadata(1, false).await;
            }
            let (socket, _) = drive_request(
                &self.listener,
                "GET",
                &format!("{DRIVE_LOCAL_SOURCE}?alt=media&supportsAllDrives=true"),
            )
            .await;
            drive_reply(socket, "200 OK", "", DRIVE_PAYLOAD).await;
        }
    }

    async fn download_patch(&self, version: u64, trashed: bool) {
        self.download_patch_response(trashed, &download_metadata(version, trashed))
            .await;
    }

    async fn download_patch_response(&self, trashed: bool, response: &serde_json::Value) {
        // Pin the whole query: compensation must never add or remove a parent.
        let fields = "id,name,mimeType,parents,size,driveId,trashed,explicitlyTrashed,headRevisionId,version,resourceKey";
        let route = format!(
            "{DRIVE_LOCAL_SOURCE}?fields={}&supportsAllDrives=true",
            fields.replace(',', "%2C")
        );
        let body = drive_exchange(
            &self.listener,
            "PATCH",
            &route,
            "",
            response.to_string().as_bytes(),
        )
        .await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"trashed":trashed})
        );
    }
}

fn download_metadata(version: u64, trashed: bool) -> serde_json::Value {
    serde_json::json!({
        "id":"download-id", "name":"source.bin", "mimeType":"application/octet-stream",
        "parents":["canonical-root"], "version":version.to_string(), "headRevisionId":"revision-a",
        "size":DRIVE_PAYLOAD.len().to_string(), "trashed":trashed, "explicitlyTrashed":trashed,
    })
}

async fn bounded_download<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(StdDuration::from_secs(8), future)
        .await
        .expect("Drive Move loopback timed out")
}

#[tokio::test]
async fn drive_to_local_move_preserves_destination_on_racing_drive_trash() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            // Another client trashed it first. No PATCH or DELETE is authorized.
            f.download_metadata(2, true).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(receipts.len(), 1);
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_compensates_trash_of_newer_revision() {
    let f = DriveRelayFixture::new().await;
    let mut newer = download_metadata(3, true);
    newer["headRevisionId"] = serde_json::json!("revision-b");
    newer["size"] = serde_json::json!((DRIVE_PAYLOAD.len() + 1).to_string());
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch_response(true, &newer).await;
            f.get(DRIVE_LOCAL_SOURCE, &newer.to_string()).await;
            newer["version"] = serde_json::json!("4");
            newer["trashed"] = serde_json::json!(false);
            newer["explicitlyTrashed"] = serde_json::json!(false);
            f.download_patch_response(false, &newer).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
    assert_eq!(receipts.len(), 1);
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    // There is no server response scripted for Redo: it must not even try Drive.
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, false, &guidance)
    )
    .await
    .is_err());
}

#[tokio::test]
async fn drive_to_local_move_does_not_reattach_newer_trashed_revision() {
    let f = DriveRelayFixture::new().await;
    let mut newer = download_metadata(3, true);
    newer["headRevisionId"] = serde_json::json!("revision-b");
    newer["size"] = serde_json::json!((DRIVE_PAYLOAD.len() + 1).to_string());
    newer["parents"] = serde_json::json!([]);
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch_response(true, &newer).await;
            f.get(DRIVE_LOCAL_SOURCE, &newer.to_string()).await;
        })
    })
    .await;
    assert!(result.is_err());
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let newer = newer.to_string();
    let (undo, ()) = bounded_download(async {
        tokio::join!(
            f.runtime
                .replay_drive_transfer_move(receipt, true, &guidance),
            f.get(DRIVE_LOCAL_SOURCE, &newer),
        )
    })
    .await;
    assert!(undo.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_checks_destination_identity_and_content_before_undo() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(result.unwrap().applied);
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let path = f.download_path();
    let guidance = f.runtime.backend_error_guidance();
    let edited = vec![b'x'; DRIVE_PAYLOAD.len()];
    std::fs::write(&path, &edited).unwrap();
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, true, &guidance)
    )
    .await
    .unwrap_err()
    .contains("content changed"));
    assert_eq!(std::fs::read(&path).unwrap(), edited);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, DRIVE_PAYLOAD).unwrap();
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, true, &guidance)
    )
    .await
    .unwrap_err()
    .contains("identity changed"));
    assert_eq!(std::fs::read(path).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_retries_exact_fake_trash_receipt_after_conflicts() {
    use iris_backends::common::rename_no_replace;
    use iris_platform_integration::trash::TrashReceipt;
    use std::cell::{Cell, RefCell};

    let f = DriveRelayFixture::new().await;
    let ((outcome, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(outcome.unwrap().applied);
    let Some(crate::runtime::drive_transfer_move::DriveTransferMove::Local(receipt)) =
        &receipts[0].drive_transfer_move
    else {
        panic!("expected a Drive-to-local receipt");
    };
    let destination = f.download_path();
    let id = get_local_stable_id(&destination).unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let fake_trash = tempfile::tempdir_in(destination.parent().unwrap()).unwrap();
    let trashed_path = fake_trash.path().join("entry");
    let issued = RefCell::new(None);
    let restores = Cell::new(0);
    let replay = |undo| {
        f.runtime.replay_drive_local_move_with_trash(
            receipt,
            undo,
            &guidance,
            async |original_path: PathBuf| {
                rename_no_replace(&original_path, &trashed_path).unwrap();
                let exact = TrashReceipt {
                    original_path,
                    trashed_path: Some(trashed_path.clone()),
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: Some("synthetic-deletion".into()),
                };
                assert!(issued.replace(Some(exact.clone())).is_none());
                Ok(exact)
            },
            async |exact: TrashReceipt| {
                assert_eq!(Some(&exact), issued.borrow().as_ref());
                restores.set(restores.get() + 1);
                if restores.get() == 1 {
                    return Err("synthetic restore failure".into());
                }
                rename_no_replace(exact.trashed_path.as_deref().unwrap(), &exact.original_path)
                    .unwrap();
                Ok(())
            },
        )
    };

    let (undo, ()) = bounded_download(async {
        tokio::join!(replay(true), async {
            f.download_metadata(2, true).await;
            f.download_patch(3, false).await;
        })
    })
    .await;
    undo.unwrap();
    assert!(!destination.exists());
    assert_eq!(get_local_stable_id(&trashed_path).unwrap(), id);
    let staged = issued.borrow().as_ref().unwrap().original_path.clone();
    assert!(!staged.exists());

    std::fs::write(&destination, b"occupied").unwrap();
    // No Drive response is scripted: a destination conflict must stop replay first.
    assert!(bounded_download(replay(false))
        .await
        .unwrap_err()
        .contains("occupied"));
    assert_eq!(std::fs::read(&destination).unwrap(), b"occupied");
    std::fs::remove_file(&destination).unwrap();

    // Even identical bytes at the staging path are not the trashed file.
    std::fs::write(&staged, DRIVE_PAYLOAD).unwrap();
    let conflict_id = get_local_stable_id(&staged).unwrap();
    let (redo, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert!(redo.unwrap_err().contains("identity changed"));
    assert_eq!(get_local_stable_id(&staged).unwrap(), conflict_id);
    assert_eq!(std::fs::read(&staged).unwrap(), DRIVE_PAYLOAD);
    assert!(!destination.exists());
    assert_eq!(restores.get(), 0);
    std::fs::remove_file(&staged).unwrap();

    let (redo, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert_eq!(redo.unwrap_err(), "synthetic restore failure");
    assert_eq!(get_local_stable_id(&trashed_path).unwrap(), id);
    assert!(!destination.exists());

    let (redo, ()) = bounded_download(async {
        tokio::join!(replay(false), async {
            f.download_metadata(3, false).await;
            f.download_metadata(3, false).await;
            f.download_patch(4, true).await;
        })
    })
    .await;
    redo.unwrap();
    assert_eq!(restores.get(), 2);
    assert!(!trashed_path.exists());
    assert_eq!(get_local_stable_id(&destination).unwrap(), id);
    assert_eq!(std::fs::read(destination).unwrap(), DRIVE_PAYLOAD);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn drive_to_local_move_undo_redo_reuses_exact_os_trash_receipt() {
    // Use an isolated Trash in a child process; avoid changing process-global env
    // or placing synthetic files in a user's actual Trash during a test run.
    const CHILD: &str = "IRIS_DRIVE_LOCAL_MOVE_TRASH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let data = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["drive_to_local_move_undo_redo_reuses_exact_os_trash_receipt"])
            .env(CHILD, "1")
            .env("XDG_DATA_HOME", data.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let f = DriveRelayFixture::new().await;
    let ((outcome, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(!outcome.unwrap().undoable); // No path-based fallback.
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let replay = |undo| {
        f.runtime
            .replay_drive_transfer_move(receipt, undo, &guidance)
    };
    for version in [2, 3] {
        let (result, ()) = bounded_download(async {
            tokio::join!(replay(true), async {
                f.download_metadata(version, version == 2).await;
                if version == 2 {
                    f.download_patch(3, false).await;
                }
            })
        })
        .await;
        result.unwrap();
        assert!(!f.download_path().exists());
    }
    let destination = f.download_path();
    let parent = destination.parent().unwrap();
    let stage = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".iris-drive-move-"))
        })
        .expect("retained Drive Move staging directory");
    let staged = stage.join("file");
    std::fs::write(&staged, b"conflicting staging entry").unwrap();
    let (result, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(&staged).unwrap(),
        b"conflicting staging entry"
    );
    std::fs::remove_file(&staged).unwrap();

    std::fs::write(f.download_path(), b"occupied").unwrap();
    assert!(bounded_download(replay(false))
        .await
        .unwrap_err()
        .contains("occupied"));
    assert_eq!(std::fs::read(f.download_path()).unwrap(), b"occupied");
    std::fs::remove_file(f.download_path()).unwrap();
    let (result, ()) = bounded_download(async {
        tokio::join!(replay(false), async {
            f.download_metadata(3, false).await;
            f.download_metadata(3, false).await;
            let (socket, _) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            drop(socket); // Lost PATCH response. First reconciliation still sees old state.
            f.download_metadata(3, false).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
    let (result, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(4, true)) }).await;
    result.unwrap(); // Retry observes the settled PATCH; does not restore/trash a second time.
}

#[tokio::test]
async fn drive_to_local_move_retry_reconciles_without_second_install_or_journal_entry() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            let (socket, _) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            drop(socket);
            f.download_metadata(1, false).await;
        })
    })
    .await;
    assert!(result.is_err());
    let id = get_local_stable_id(&f.download_path()).unwrap();
    let receipt = receipts[0].drive_transfer_move.clone().unwrap();
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(
            f.runtime.clone().apply_pending_item_recording(
                JobId(7801),
                0,
                (f.download_source(), None, Some(receipt)),
                true,
                false,
                ConflictResolution::Fail,
                0,
            ),
            f.download_metadata(2, true)
        )
    })
    .await;
    let outcome = result.unwrap();
    assert!(outcome.applied);
    assert_eq!(outcome.bytes_completed, 0); // Retry only reconciles Drive Trash.
    assert!(receipts.is_empty());
    assert_eq!(get_local_stable_id(&f.download_path()).unwrap(), id);
}

#[tokio::test]
async fn drive_to_local_move_restores_source_when_destination_is_replaced_during_trash() {
    let f = DriveRelayFixture::new().await;
    let ((result, _), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            let (socket, body) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"trashed":true})
            );
            std::fs::rename(f.download_path(), f.download_path().with_extension("saved")).unwrap();
            std::fs::write(f.download_path(), b"unrelated").unwrap();
            drive_reply(
                socket,
                "200 OK",
                "",
                download_metadata(2, true).to_string().as_bytes(),
            )
            .await;
            f.download_metadata(2, true).await;
            f.download_patch(3, false).await;
        })
    })
    .await;
    assert!(result
        .unwrap_err()
        .message()
        .contains("Google Drive source restored"));
    assert_eq!(std::fs::read(f.download_path()).unwrap(), b"unrelated");
    assert_eq!(
        std::fs::read(f.download_path().with_extension("saved")).unwrap(),
        DRIVE_PAYLOAD
    );
}

#[tokio::test]
async fn new_drive_to_local_move_refuses_without_copy_or_trash_but_can_skip() {
    let f = DriveRelayFixture::new().await;
    let path = f.download_path();
    let unsupported = &f
        .runtime
        .backend_error_guidance()
        .drive_source_move_unsupported;
    for (policy, occupied) in [
        (ConflictResolution::Fail, false),
        (ConflictResolution::Skip, false),
        (ConflictResolution::Skip, true),
        (ConflictResolution::Overwrite, true),
    ] {
        if occupied {
            std::fs::write(&path, b"existing").unwrap();
        }
        let skip = matches!(policy, ConflictResolution::Skip) && occupied;
        let (result, receipts) = bounded_download(async {
            tokio::select! {
                biased;
                request = f.listener.accept() => panic!("unexpected Drive request: {request:?}"),
                result = f.runtime.clone().apply_pending_item_recording(
                    JobId(7801),
                    0,
                    (f.download_source(), None, None),
                    true,
                    false,
                    policy,
                    0,
                ) => result,
            }
        })
        .await;
        assert!(receipts.is_empty());
        if skip {
            assert!(!result.unwrap().applied);
        } else {
            assert_eq!(result.unwrap_err().message(), unsupported);
        }
        if occupied {
            assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        } else {
            assert!(!path.exists());
        }
    }
}

#[tokio::test]
async fn drive_path_routing_keeps_live_resource_context_until_listing_replaces_it() {
    use serde_json::json;
    let drive = DriveRelayFixture::new().await;
    let runtime = &drive.runtime;
    let guidance = runtime.backend_error_guidance();
    let path = Path::new(&drive.destination);
    let resolved = runtime.resolve_backend(path);
    let mut file = DriveRelayFixture::file_metadata(1);
    file["resourceKey"] = json!("synthetic-ui-resource-key");
    let (drive, guidance) = (&drive, &guidance);
    let list = |file| async move {
        let body = json!({"files": [file]}).to_string();
        let (entries, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, guidance),
            drive.get(DRIVE_FILES, &body),
        );
        entries.unwrap()
    };
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let entries = list(file.clone()).await;
        let listed = &entries[0].object_ref;
        let routed = runtime.object_ref_for_path(path, &resolved).unwrap();
        assert_eq!(routed.key, listed.key);
        assert!(routed.context.is_some());
        assert!(!format!("{routed:?} {:?}", routed.context).contains("synthetic-ui-resource-key"));

        let renamed = resolved
            .adapter
            .rename_destination(&routed, "renamed.bin")
            .unwrap()
            .unwrap();
        assert!(renamed.context.is_some());

        file.as_object_mut().unwrap().remove("resourceKey");
        list(file).await;
        let routed = runtime.object_ref_for_path(path, &resolved).unwrap();
        assert_eq!(routed.key, listed.key);
        assert!(routed.context.is_none());
    })
    .await
    .unwrap();
}
