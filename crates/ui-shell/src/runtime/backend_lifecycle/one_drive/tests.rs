use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::sync::{oneshot, Notify};

const CLIENT: &str = "00000000-1111-2222-3333-444444444444";
const ROOT: &str = "sample-drive!root-id";
const ACCESS: &str = "sample-access";
const REFRESH: &str = "sample-refresh";
const ROTATED: &str = "sample-rotated";
const WAIT: StdDuration = StdDuration::from_secs(5);

#[derive(Default)]
struct FakeStore {
    saved: Mutex<HashMap<String, String>>,
    writes: AtomicUsize,
    fail_delete: AtomicBool,
    before_save: Mutex<Option<SaveGate>>,
}

struct SaveGate {
    entered: oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl OAuthSecretStore<OneDriveSecret> for FakeStore {
    fn load(&self, id: &str) -> Result<OneDriveSecret, CredentialError> {
        self.saved
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .map(OneDriveSecret::new)
            .ok_or_else(|| CredentialError::NotFound { key: id.into() })
    }

    fn save(&self, id: &str, secret: OneDriveSecret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if let Some(gate) = self.before_save.lock().unwrap().take() {
            gate.entered.send(()).unwrap();
            gate.release.recv_timeout(WAIT).unwrap();
        }
        self.saved
            .lock()
            .unwrap()
            .insert(id.into(), secret.into_refresh_token());
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        if self.fail_delete.load(Ordering::Relaxed) {
            return Err(CredentialError::StoreUnavailable {
                message: REFRESH.into(),
            });
        }
        self.saved.lock().unwrap().remove(id);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeRefresh {
    expected: &'static str,
    gate: Option<Arc<(Notify, Notify)>>,
}

impl RefreshSession for FakeRefresh {
    type Secret = OneDriveSecret;

    fn unpack(&self, secret: Self::Secret) -> Option<String> {
        Some(secret.into_refresh_token())
    }

    fn secret(&self, refresh_token: String) -> Self::Secret {
        OneDriveSecret::new(refresh_token)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<RefreshedTokens, TokenError> {
        assert_eq!(refresh_token, self.expected);
        if let Some(gate) = &self.gate {
            gate.0.notify_one();
            tokio::time::timeout(WAIT, gate.1.notified()).await.unwrap();
        }
        Ok(RefreshedTokens {
            access_token: ACCESS.into(),
            refresh_token: Some(
                if refresh_token == ROTATED {
                    "sample-late-rotation"
                } else {
                    ROTATED
                }
                .into(),
            ),
            expires_at: SystemTime::now() + StdDuration::from_secs(3600),
        })
    }
}

fn tokens(refresh: Option<&str>) -> OAuthTokens {
    OAuthTokens {
        access_token: ACCESS.into(),
        refresh_token: refresh.map(str::to_owned),
        expires_at: SystemTime::now() + StdDuration::from_secs(3600),
    }
}

fn runtime_in(path: &Path, store: Arc<FakeStore>) -> Arc<AppRuntime> {
    let credentials = Arc::new(CredentialManager::new());
    AppRuntime::initialize_with_oauth_stores(
        Some(path),
        None,
        credentials.clone(),
        store,
        credentials,
    )
}

async fn disconnect(runtime: &Arc<AppRuntime>, path: &Path) -> Result<(), String> {
    let runtime = Arc::clone(runtime);
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        runtime.disconnect_cloud_account(
            &path,
            "not saved".into(),
            &runtime.backend_error_guidance(),
        )
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn one_drive_rejects_missing_refresh_before_verification_or_any_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    // Use the production entry point: no Graph request can occur with these tokens.
    for missing in [None, Some("")] {
        assert_eq!(
            runtime
                .connect_one_drive_account("Sample".into(), CLIENT.into(), tokens(missing))
                .await
                .unwrap_err(),
            "OneDrive authorization did not provide a usable refresh token"
        );
    }
    assert!(store.saved.lock().unwrap().is_empty());
    assert!(!runtime.cloud_accounts_path().unwrap().exists());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn one_drive_refreshes_pending_access_and_saves_rotation_only_after_root_validation() {
    for expired in [false, true] {
        for root_is_valid in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = Arc::new(FakeStore::default());
            let runtime = runtime_in(temp.path(), store.clone());
            let assert_unpersisted = || {
                assert_eq!(store.writes.load(Ordering::Relaxed), 0);
                assert!(!runtime.cloud_accounts_path().unwrap().exists());
                assert!(runtime.registered_backends.lock().unwrap().is_empty());
            };
            let mut tokens = tokens(Some(REFRESH));
            tokens.access_token = "sample-initial-access".into();
            if expired {
                tokens.expires_at = SystemTime::UNIX_EPOCH;
            }
            let result = runtime
                .connect_one_drive_with(
                    "Sample".into(),
                    CLIENT.into(),
                    tokens,
                    FakeRefresh {
                        expected: REFRESH,
                        gate: None,
                    },
                    async |_, pending| {
                        assert_unpersisted();
                        if !expired {
                            // Model crossing the refresh deadline after constructing the adapter.
                            pending
                                .tokens
                                .lock()
                                .await
                                .as_mut()
                                .unwrap()
                                .access
                                .as_mut()
                                .unwrap()
                                .refresh_at = SystemTime::UNIX_EPOCH;
                        }
                        // Exercise the validation adapter's token provider without sending a request.
                        assert_eq!(pending.access_token().await, Ok(ACCESS.into()));
                        assert_unpersisted();
                        if root_is_valid {
                            Ok(StableId(ROOT.into()))
                        } else {
                            Err("synthetic invalid root".into())
                        }
                    },
                )
                .await;
            if root_is_valid {
                let locations = result.unwrap();
                let [location] = locations.as_slice() else {
                    panic!("expected one OneDrive root");
                };
                let path = Path::new(&location.path);
                let id = cloud_backend_id_for_root(path).unwrap();
                assert_eq!(store.writes.load(Ordering::Relaxed), 1);
                assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), ROTATED);
                assert_eq!(runtime.resolve_backend(path).root_stable_id.0, ROOT);
                assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 1);
            } else {
                assert_eq!(result.unwrap_err(), "synthetic invalid root");
                assert_unpersisted();
            }
        }
    }
}

#[tokio::test]
async fn one_drive_connect_restore_and_disconnect_keep_public_settings_and_secret_separate() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    let oauth = OneDriveOAuth::new(CLIENT).unwrap();
    let mut locations = runtime
        .connect_one_drive_with(
            "Sample".into(),
            CLIENT.into(),
            tokens(Some(REFRESH)),
            oauth,
            async |_, _| {
                assert!(store.saved.lock().unwrap().is_empty());
                assert!(!runtime.cloud_accounts_path().unwrap().exists());
                Ok(StableId(ROOT.into()))
            },
        )
        .await
        .unwrap();
    let location = locations.pop().unwrap();
    assert!(locations.is_empty());
    let path = Path::new(&location.path);
    let id = cloud_backend_id_for_root(path).unwrap();
    assert!(id.0.starts_with("onedrive:"));
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        config,
        serde_json::json!([{
            "provider": "onedrive", "backend_id": id.0, "display_name": "Sample",
            "client_id": CLIENT, "root_stable_id": ROOT,
        }])
    );
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), REFRESH);
    assert_eq!(runtime.resolve_backend(path).root_stable_id.0, ROOT);
    drop(runtime);

    let restored = runtime_in(temp.path(), store.clone());
    let locations = restored.restore_cloud_backends().await;
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].path, location.path);
    let retained = restored.resolve_backend(path);
    assert_eq!(retained.backend_id, id);
    assert_eq!(retained.root_stable_id.0, ROOT);
    assert_eq!(restored.restore_cloud_backends().await.len(), 1);
    assert!(Arc::ptr_eq(
        &retained.adapter,
        &restored.resolve_backend(path).adapter
    ));

    store.fail_delete.store(true, Ordering::Relaxed);
    assert_eq!(
        disconnect(&restored, path).await,
        Err("could not delete the OneDrive secret".into())
    );
    assert_eq!(restored.load_cloud_accounts().unwrap().len(), 1);
    assert_eq!(restored.resolve_backend(path).backend_id, id);
    store.fail_delete.store(false, Ordering::Relaxed);
    disconnect(&restored, path).await.unwrap();
    assert!(store.load(&id.0).is_err());
    assert!(restored.restore_cloud_backends().await.is_empty());
    assert_ne!(restored.resolve_backend(path).backend_id, id);
    // Even a caller retaining an adapter cannot start a new Graph request.
    assert!(matches!(
        retained.adapter.connect().await,
        Err(BackendError::Auth(_))
    ));
}

#[tokio::test]
async fn one_drive_rotation_is_saved_before_access_and_disconnect_closes_admission() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    let id = oauth_backend_id(ONE_DRIVE_PREFIX).unwrap();
    let account = OneDriveAccount {
        backend_id: id.0.clone(),
        display_name: "Sample".into(),
        client_id: CLIENT.into(),
        root_stable_id: StableId(ROOT.into()),
    };
    runtime
        .mutate_cloud_accounts({
            let account = account.clone();
            move |runtime| {
                runtime.persist_oauth_account(
                    CloudAccountConfig::OneDrive(account),
                    runtime.one_drive_secrets.as_ref(),
                    OneDriveSecret::new(REFRESH.into()),
                    "OneDrive",
                )
            }
        })
        .await
        .unwrap();

    let provider = TokenProvider::new(
        FakeRefresh {
            expected: REFRESH,
            gate: None,
        },
        Arc::clone(&runtime.one_drive_secrets),
        runtime.cloud_accounts_path(),
        id.0.clone(),
        None,
    );
    let client =
        GraphClient::with_token_provider(provider.clone(), GraphLimits::default()).unwrap();
    let location = runtime.register_one_drive_backend(
        account.clone(),
        id.clone(),
        Arc::new(OneDriveAdapter::new(client, id.clone())),
        provider.revoker(),
    );
    let (entered, saving) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *store.before_save.lock().unwrap() = Some(SaveGate {
        entered,
        release: wait,
    });
    let request = tokio::spawn({
        let provider = provider.clone();
        async move { provider.access_token().await }
    });
    tokio::time::timeout(WAIT, saving).await.unwrap().unwrap();
    assert!(!request.is_finished());
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), REFRESH);
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, request).await.unwrap().unwrap(),
        Ok(ACCESS.into())
    );
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), ROTATED);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert_eq!(provider.ensure_request_admission(), Ok(()));

    let gate = Arc::new((Notify::new(), Notify::new()));
    let pending = TokenProvider::new(
        FakeRefresh {
            expected: ROTATED,
            gate: Some(gate.clone()),
        },
        Arc::clone(&runtime.one_drive_secrets),
        runtime.cloud_accounts_path(),
        id.0.clone(),
        None,
    );
    let client = GraphClient::with_token_provider(pending.clone(), GraphLimits::default()).unwrap();
    runtime.register_one_drive_backend(
        account,
        id.clone(),
        Arc::new(OneDriveAdapter::new(client, id.clone())),
        pending.revoker(),
    );
    assert_eq!(
        provider.ensure_request_admission(),
        Err(GraphError::TokenUnavailable)
    );
    let request = tokio::spawn({
        let pending = pending.clone();
        async move { pending.access_token().await }
    });
    tokio::time::timeout(WAIT, gate.0.notified()).await.unwrap();
    disconnect(&runtime, Path::new(&location.path))
        .await
        .unwrap();
    assert_eq!(
        pending.ensure_request_admission(),
        Err(GraphError::TokenUnavailable)
    );
    gate.1.notify_one();
    assert_eq!(
        tokio::time::timeout(WAIT, request).await.unwrap().unwrap(),
        Err(GraphError::TokenUnavailable)
    );
    assert!(store.saved.lock().unwrap().is_empty());
}
