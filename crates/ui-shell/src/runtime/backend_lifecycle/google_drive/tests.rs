use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::sync::Notify;

const CLIENT: &str = "test-public-id.apps.googleusercontent.com";
const ID: &str = "google-drive:0123456789abcdef0123456789abcdef";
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

impl DriveSecretStore for FakeStore {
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

struct FakeRefresh {
    replies: Mutex<VecDeque<(&'static str, Result<OAuthTokens, OAuthError>)>>,
    gate: Option<Arc<(Notify, Notify)>>,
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
        assert_eq!(refresh_token, expected);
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
    let runtime = AppRuntime::initialize_with_drive_store(temp.path(), store.clone());
    (temp, runtime, store)
}

fn seed_secret(store: &FakeStore, grant: &str) {
    store
        .values
        .lock()
        .unwrap()
        .insert(ID.into(), (REFRESH.into(), grant.into()));
}

fn seed_account(runtime: &AppRuntime) {
    runtime
        .publish_cloud_accounts(
            runtime
                .stage_cloud_accounts(&[CloudAccountConfig::GoogleDrive(DriveAccount {
                    backend_id: ID.into(),
                    display_name: "Drive".into(),
                    client_id: CLIENT.into(),
                    scope_uri: SCOPE.as_str().into(),
                })])
                .unwrap(),
        )
        .unwrap();
}

fn provider(runtime: &AppRuntime, refresher: FakeRefresh) -> DriveTokenProvider<FakeRefresh> {
    DriveTokenProvider(Arc::new(DriveTokenState {
        refresher,
        store: Arc::clone(&runtime.drive_secrets),
        accounts_path: runtime.cloud_accounts_path.clone(),
        backend_id: ID.into(),
        grant: SCOPE,
        validity: Arc::new(DriveTokenValidity::new(None)),
    }))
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
    let adapter = Arc::new(GoogleDriveAdapter::new(client, backend_id.clone()));
    let root = virtual_root_path(&backend_id);
    runtime.register_google_drive_backend(
        test_account(),
        backend_id,
        SCOPE,
        adapter,
        provider.revoker(),
    );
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
            replies: Mutex::new(VecDeque::from([
                (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
                (ROTATED, Ok(fake_tokens(None, SCOPE))),
            ])),
            gate: Some(gate.clone()),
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
        .access
        .lock()
        .await
        .as_mut()
        .unwrap()
        .refresh_at = SystemTime::UNIX_EPOCH;
    gate.1.notify_one();
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert!(provider.0.refresher.replies.lock().unwrap().is_empty());
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn provider_fails_closed_on_scope_and_credential_errors() {
    let (_temp, runtime, store) = test_runtime();
    let provider = provider(
        &runtime,
        FakeRefresh {
            replies: Mutex::new(VecDeque::from([
                (REFRESH, Err(OAuthError::TokenTimeout)),
                (
                    REFRESH,
                    Ok(fake_tokens(Some(ROTATED), DriveScope::FullDrive)),
                ),
                (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
            ])),
            gate: None,
        },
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
    assert!(provider.0.validity.access.lock().await.is_none());
    assert!(provider.0.refresher.replies.lock().unwrap().is_empty());
}

async fn connect(
    runtime: &Arc<AppRuntime>,
    tokens: OAuthTokens,
    validate: impl AsyncFnOnce(&GoogleDriveAdapter) -> Result<(), String>,
) -> Result<CloudSidebarLocation, String> {
    runtime
        .connect_google_drive_with(
            "Drive".into(),
            CLIENT.into(),
            SCOPE,
            tokens,
            FakeRefresh {
                replies: Mutex::default(),
                gate: None,
            },
            validate,
        )
        .await
}

fn disconnect(runtime: &AppRuntime, root: &Path) -> Result<(), String> {
    runtime.disconnect_cloud_account(root, "not saved".into(), &runtime.backend_error_guidance())
}

#[tokio::test]
async fn disconnect_revokes_cached_access_from_a_retained_drive_provider() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh {
            replies: Mutex::new(VecDeque::from([(REFRESH, Ok(fake_tokens(None, SCOPE)))])),
            gate: None,
        },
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
    assert!(provider.0.validity.access.lock().await.is_none());
}

#[tokio::test]
async fn restoring_the_same_grant_keeps_the_existing_provider_active() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh {
            replies: Mutex::new(VecDeque::from([(REFRESH, Ok(fake_tokens(None, SCOPE)))])),
            gate: None,
        },
    );
    register_provider(&runtime, &provider);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));

    runtime
        .restore_google_drive_account(test_account())
        .await
        .unwrap();

    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert!(provider.0.refresher.replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejected_grant_replacement_revokes_the_old_cached_provider() {
    let (_temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    seed_secret(&store, SCOPE.as_str());
    let provider = provider(
        &runtime,
        FakeRefresh {
            replies: Mutex::new(VecDeque::from([(REFRESH, Ok(fake_tokens(None, SCOPE)))])),
            gate: None,
        },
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
    assert!(provider.0.validity.access.lock().await.is_none());
}

#[tokio::test]
async fn refresh_racing_with_revocation_neither_returns_nor_persists_a_token() {
    let (_temp, runtime, store) = test_runtime();
    seed_secret(&store, SCOPE.as_str());
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = provider(
        &runtime,
        FakeRefresh {
            replies: Mutex::new(VecDeque::from([(
                REFRESH,
                Ok(fake_tokens(Some(ROTATED), SCOPE)),
            )])),
            gate: Some(gate.clone()),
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
    assert!(provider.0.validity.access.lock().await.is_none());
}

#[tokio::test]
async fn connect_persists_only_public_settings_and_disconnect_deletes_its_secret() {
    let (_temp, runtime, store) = test_runtime();
    let one = connect(&runtime, fake_tokens(Some(REFRESH), SCOPE), async |_| {
        assert!(store.values.lock().unwrap().is_empty());
        assert!(!runtime.cloud_accounts_path.exists());
        Ok(())
    })
    .await
    .unwrap();
    let two = connect(
        &runtime,
        fake_tokens(Some(REFRESH), SCOPE),
        async |_| Ok(()),
    )
    .await
    .unwrap();
    let root = PathBuf::from(one.path);
    let id = cloud_backend_id_for_root(&root).unwrap();
    assert_ne!(root, Path::new(&two.path));
    assert_eq!(runtime.resolve_backend(&root).backend_id, id);
    let public: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&runtime.cloud_accounts_path).unwrap()).unwrap();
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
        let remaining = cloud_backend_id_for_root(Path::new(&two.path)).unwrap();
        assert_eq!(cloud_account_backend_id(&configs[0]), remaining.0);
        assert!(store.load(&remaining.0).is_ok());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_rejects_invalid_or_unverified_grants_before_any_writes() {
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
            connect(&runtime, tokens, async |_| panic!(
                "invalid grant reached validation"
            ))
            .await
            .unwrap_err(),
            expected
        );
    }
    assert_eq!(
        connect(&runtime, fake_tokens(Some(REFRESH), SCOPE), async |_| Err(
            "validation rejected".into()
        ))
        .await
        .unwrap_err(),
        "validation rejected"
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    assert!(!runtime.cloud_accounts_path.exists());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn connect_rolls_back_partial_secret_writes_and_failed_config_publication() {
    let (temp, runtime, store) = test_runtime();
    seed_account(&runtime);
    let previous = std::fs::read(&runtime.cloud_accounts_path).unwrap();
    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(
        connect(
            &runtime,
            fake_tokens(Some(REFRESH), SCOPE),
            async |_| Ok(())
        )
        .await
        .unwrap_err(),
        "could not save the Google Drive secret"
    );
    assert_eq!(
        std::fs::read(&runtime.cloud_accounts_path).unwrap(),
        previous
    );
    assert!(store.values.lock().unwrap().is_empty());

    std::fs::remove_file(&runtime.cloud_accounts_path).unwrap();
    store.fail_save.store(false, Ordering::Relaxed);
    *store.block_publish_at.lock().unwrap() = Some(runtime.cloud_accounts_path.clone());
    assert_eq!(
        connect(
            &runtime,
            fake_tokens(Some(REFRESH), SCOPE),
            async |_| Ok(())
        )
        .await
        .unwrap_err(),
        "could not publish cloud account configuration"
    );
    std::fs::remove_dir(&runtime.cloud_accounts_path).unwrap();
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
            replies: Mutex::new(VecDeque::from([(
                REFRESH,
                Ok(fake_tokens(Some(ROTATED), SCOPE)),
            )])),
            gate: Some(gate.clone()),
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

#[tokio::test]
async fn local_relay_overwrites_the_exact_listed_drive_file_for_copy_and_move() {
    use tokio::net::TcpListener;

    const FILE: &str = "/drive/v3/files/listed-id";
    const UPLOAD: &str = "/upload/drive/v3/files/listed-id";
    const PAYLOAD: &[u8] = b"replacement bytes";

    for is_move in [false, true] {
        let (temp, runtime, _store) = test_runtime();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let backend_id = BackendId(ID.into());
        let client = DriveClient::with_loopback(ACCESS, DriveLimits::default(), addr).unwrap();
        let location = runtime.register_remote_backend(
            backend_id.clone(),
            "Loopback Drive".into(),
            StableId("root".into()),
            VolumeKind::OtherNetwork,
            Arc::new(GoogleDriveAdapter::new(client, backend_id)),
        );
        let root = Path::new(&location.path);
        let source = temp.path().join("source.bin");
        std::fs::write(&source, PAYLOAD).unwrap();
        let source_ref = crate::test_support::local_object_ref(&source.to_string_lossy());
        let destination = root.join("existing.bin").to_string_lossy().into_owned();
        let before = serde_json::json!({
            "id": "listed-id", "name": "existing.bin", "mimeType": "application/octet-stream",
            "parents": ["canonical-root"], "trashed": false, "size": "1",
        });
        let mut after = before.clone();
        after["size"] = serde_json::json!(PAYLOAD.len().to_string());

        tokio::time::timeout(StdDuration::from_secs(10), async {
            let guidance = runtime.backend_error_guidance();
            let listing = serde_json::json!({"files": [before.clone()]}).to_string();
            let (entries, _) = tokio::join!(
                runtime.read_directory_entries(&location.path, true, None, &guidance),
                drive_exchange(&listener, "GET", "/drive/v3/files", "", listing.as_bytes()),
            );
            assert_eq!(entries.unwrap()[0].object_ref.key.stable_id.0, "listed-id");

            let transfer = Arc::clone(&runtime).apply_pending_item(
                JobId(9_001_001),
                0,
                PendingFileItem {
                    source: source_ref,
                    destination_path: destination.clone(),
                    installed_path: None,
                    undoable: true,
                },
                is_move,
                ConflictResolution::Overwrite,
                0,
            );
            let server = async {
                let before = before.to_string();
                drive_exchange(&listener, "GET", FILE, "", before.as_bytes()).await;
                let root_metadata = serde_json::json!({
                    "id": "canonical-root", "name": "My Drive",
                    "mimeType": "application/vnd.google-apps.folder",
                })
                .to_string();
                drive_exchange(
                    &listener,
                    "GET",
                    "/drive/v3/files/root",
                    "",
                    root_metadata.as_bytes(),
                )
                .await;
                drive_exchange(&listener, "GET", FILE, "", before.as_bytes()).await;

                let session = format!("{UPLOAD}?upload_id=synthetic");
                let location = format!("Location: http://{addr}{session}\r\n");
                assert_eq!(
                    drive_exchange(&listener, "PATCH", UPLOAD, &location, b"").await,
                    b"{}"
                );
                let metadata = after.to_string();
                let stored =
                    drive_exchange(&listener, "PUT", &session, "", metadata.as_bytes()).await;
                assert_eq!(stored, PAYLOAD);
                if is_move {
                    // Verify by reading the newly written object back by the same Drive ID.
                    for _ in 0..2 {
                        drive_exchange(&listener, "GET", FILE, "", metadata.as_bytes()).await;
                    }
                    drive_exchange(
                        &listener,
                        "GET",
                        &format!("{FILE}?alt=media"),
                        "Content-Type: application/octet-stream\r\n",
                        &stored,
                    )
                    .await;
                }
                Ok(())
            };
            let (result, ()) = tokio::try_join!(transfer, server).unwrap();
            assert_eq!(result.bytes_completed, PAYLOAD.len() as u64);
            assert_eq!(result.installed_path.as_deref(), Some(destination.as_str()));
        })
        .await
        .expect("loopback Drive transfer completed");

        if is_move {
            assert!(!source.exists());
        } else {
            assert_eq!(std::fs::read(source).unwrap(), PAYLOAD);
        }
    }
}

/// Serve one request and return its body. A path with no query only pins the endpoint.
async fn drive_exchange(
    listener: &tokio::net::TcpListener,
    method: &str,
    route: &str,
    extra_headers: &str,
    response: &[u8],
) -> Vec<u8> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    assert_eq!(parts.next(), Some(method));
    let target = parts.next().unwrap();
    if route.contains('?') {
        assert_eq!(target, route);
    } else {
        assert_eq!(target.split('?').next(), Some(route));
    }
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
    let headers = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n",
        response.len()
    );
    socket
        .get_mut()
        .write_all(headers.as_bytes())
        .await
        .unwrap();
    socket.get_mut().write_all(response).await.unwrap();
    body
}
