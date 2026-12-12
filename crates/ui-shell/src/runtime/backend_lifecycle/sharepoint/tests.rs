use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const CLIENT: &str = "00000000-1111-2222-3333-444444444444";
const SITE: &str =
    "example.test,00000000-0000-0000-0000-000000000001,00000000-0000-0000-0000-000000000002";
const LIBRARY: &str = "Team Documents";
const DRIVE: &str = "b!sample-library";
const ROOT: &str = "sample-root";
const ACCESS: &str = "sample-access";
const REFRESH: &str = "sample-refresh";
const ROTATED: &str = "sample-rotated";

#[derive(Default)]
struct FakeStore {
    saved: Mutex<HashMap<String, String>>,
    writes: AtomicUsize,
    fail_save: AtomicBool,
    fail_delete: AtomicBool,
}

impl OAuthSecretStore<SharePointSecret> for FakeStore {
    fn load(&self, id: &str) -> Result<SharePointSecret, CredentialError> {
        self.saved
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .map(SharePointSecret::new)
            .ok_or_else(|| CredentialError::NotFound { key: id.into() })
    }

    fn save(&self, id: &str, secret: SharePointSecret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if self.fail_save.load(Ordering::Relaxed) {
            return Err(store_failure());
        }
        self.saved
            .lock()
            .unwrap()
            .insert(id.into(), secret.into_refresh_token());
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        if self.fail_delete.load(Ordering::Relaxed) {
            return Err(store_failure());
        }
        self.saved.lock().unwrap().remove(id);
        Ok(())
    }
}

fn store_failure() -> CredentialError {
    CredentialError::StoreUnavailable {
        message: "synthetic store failure".into(),
    }
}

struct FakeRefresh<F>(&'static str, F);

impl<F> RefreshSession for FakeRefresh<F>
where
    F: Fn() -> Result<RefreshedTokens, TokenError> + Send + Sync + 'static,
{
    type Secret = SharePointSecret;
    fn unpack(&self, secret: Self::Secret) -> Option<String> {
        Some(secret.into_refresh_token())
    }
    fn secret(&self, token: String) -> Self::Secret {
        SharePointSecret::new(token)
    }
    async fn refresh(&self, refresh_token: &str) -> Result<RefreshedTokens, TokenError> {
        assert_eq!(refresh_token, self.0);
        (self.1)()
    }
}

fn tokens(refresh: Option<&str>) -> OAuthTokens {
    OAuthTokens {
        access_token: ACCESS.into(),
        refresh_token: refresh.map(str::to_owned),
        expires_at: SystemTime::now() + StdDuration::from_secs(3600),
    }
}

fn library(id: &str) -> DocumentLibrary {
    DocumentLibrary {
        id: id.into(),
        name: LIBRARY.into(),
    }
}

fn runtime_in(path: &Path, store: Arc<FakeStore>) -> Arc<AppRuntime> {
    let credentials = Arc::new(CredentialManager::new());
    AppRuntime::initialize_with_oauth_stores(
        Some(path),
        None,
        credentials.clone(),
        credentials,
        store,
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

fn selected_drive(adapter: &dyn BackendAdapter) -> &str {
    (adapter as &dyn std::any::Any)
        .downcast_ref::<OneDriveAdapter>()
        .unwrap()
        .drive_id()
        .expect("SharePoint must not use the signed-in user's default drive")
}

#[tokio::test]
async fn sharepoint_rejects_missing_refresh_or_invalid_drive_before_root_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    assert!(matches!(
        PendingTokens::new(tokens(None)),
        Err(TokenError::Unavailable)
    ));
    let error = runtime
        .connect_sharepoint_with(
            "Team".into(),
            CLIENT.into(),
            (SITE.into(), library("invalid/drive")),
            PendingTokens::new(tokens(Some(REFRESH))).unwrap(),
            FakeRefresh(REFRESH, || {
                panic!("invalid connection inputs must not refresh")
            }),
            async |_| panic!("invalid connection inputs must not reach Graph"),
        )
        .await
        .unwrap_err();
    assert_eq!(error, GraphError::InvalidLibrary.to_string());
    assert_unpersisted(&runtime, &store);
}

fn expired_tokens() -> OAuthTokens {
    OAuthTokens {
        access_token: "expired-access".into(),
        expires_at: SystemTime::UNIX_EPOCH,
        ..tokens(Some(REFRESH))
    }
}

fn assert_unpersisted(runtime: &AppRuntime, store: &FakeStore) {
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    assert!(!runtime.cloud_accounts_path().unwrap().exists());
    assert!(runtime.registered_backends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sharepoint_picker_keeps_rotation_in_memory_until_selected_root_is_valid() {
    for root_is_valid in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(FakeStore::default());
        let runtime = runtime_in(temp.path(), store.clone());
        // Use the same access provider the picker Graph client uses for discovery. Neither
        // the first request nor a later one that omits rotation can write credentials.
        let access = PendingAccess::new(
            FakeRefresh(REFRESH, || Ok(tokens(Some(ROTATED)).into())),
            PendingTokens::new(expired_tokens()).unwrap(),
        );
        assert_eq!(access.access_token().await.unwrap(), ACCESS);
        assert_unpersisted(&runtime, &store);
        let mut pending_tokens = access.take_tokens().await.unwrap();
        pending_tokens.access = None;
        let access = PendingAccess::new(
            FakeRefresh(ROTATED, || Ok(tokens(None).into())),
            pending_tokens,
        );
        assert_eq!(access.access_token().await.unwrap(), ACCESS);
        assert_unpersisted(&runtime, &store);

        let tokens = access.take_tokens().await.unwrap();
        assert_eq!(
            access.access_token().await,
            Err(GraphError::TokenUnavailable)
        );
        let result = runtime
            .connect_sharepoint_with(
                "Team".into(),
                CLIENT.into(),
                (SITE.into(), library(DRIVE)),
                tokens,
                FakeRefresh(ROTATED, || panic!("fresh picker access must not refresh")),
                async |adapter| {
                    assert_eq!(selected_drive(adapter), DRIVE);
                    assert_unpersisted(&runtime, &store);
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
                panic!("expected one library root");
            };
            let path = Path::new(&location.path);
            let id = cloud_backend_id_for_root(path).unwrap();
            assert_eq!(store.writes.load(Ordering::Relaxed), 1);
            assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), ROTATED);
            assert_eq!(runtime.resolve_backend(path).root_stable_id.0, ROOT);
            assert_eq!(runtime.load_cloud_accounts().unwrap().len(), 1);
        } else {
            assert_eq!(result.unwrap_err(), "synthetic invalid root");
            assert_unpersisted(&runtime, &store);
        }
    }
}

#[tokio::test]
async fn sharepoint_refreshes_stale_access_and_keeps_refresh_token_when_rotation_is_omitted() {
    let now = SystemTime::now();
    let access = CachedAccess::new_at(
        "stale-access".into(),
        now + StdDuration::from_secs(10),
        now - StdDuration::from_secs(60),
    )
    .unwrap();
    let mut cached = PendingTokens {
        access: Some(access),
        refresh: REFRESH.into(),
    };
    let access = cached
        .ensure_fresh(&FakeRefresh(REFRESH, || Ok(tokens(None).into())))
        .await
        .unwrap();
    assert_eq!(access.token, ACCESS);
    assert_eq!(cached.refresh, REFRESH);
}

#[tokio::test]
async fn sharepoint_refresh_failure_or_invalid_response_does_not_reach_root_or_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    type Refresh = fn() -> Result<RefreshedTokens, TokenError>;
    let cases: [(Refresh, GraphError); 4] = [
        (|| Err(TokenError::Timeout), GraphError::Timeout),
        (|| Ok(expired_tokens().into()), GraphError::InvalidToken),
        (
            || {
                Ok(OAuthTokens {
                    access_token: "bad access".into(),
                    ..tokens(Some(ROTATED))
                }
                .into())
            },
            GraphError::InvalidToken,
        ),
        (
            || Ok(tokens(Some("bad refresh")).into()),
            GraphError::TokenUnavailable,
        ),
    ];
    for (refresh, expected) in cases {
        let error = runtime
            .connect_sharepoint_with(
                "Team".into(),
                CLIENT.into(),
                (SITE.into(), library(DRIVE)),
                PendingTokens::new(expired_tokens()).unwrap(),
                FakeRefresh(REFRESH, refresh),
                async |_| panic!("failed refresh must not reach root discovery"),
            )
            .await
            .unwrap_err();
        assert_eq!(error, expected.to_string());
        assert_unpersisted(&runtime, &store);
    }
}

#[tokio::test]
async fn sharepoint_connect_restore_and_replace_use_the_saved_drive_and_only_public_config() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    let locations = runtime
        .connect_sharepoint_with(
            "Team".into(),
            CLIENT.into(),
            (SITE.into(), library(DRIVE)),
            PendingTokens::new(tokens(Some(REFRESH))).unwrap(),
            FakeRefresh(REFRESH, || panic!("fresh access must not refresh")),
            async |adapter| {
                assert_eq!(selected_drive(adapter), DRIVE);
                assert_unpersisted(&runtime, &store);
                Ok(StableId(ROOT.into()))
            },
        )
        .await
        .unwrap();
    let [location] = locations.as_slice() else {
        panic!("expected one library root");
    };
    let path = Path::new(&location.path);
    let id = cloud_backend_id_for_root(path).unwrap();
    assert!(id.0.starts_with(SHAREPOINT_PREFIX));
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        config,
        serde_json::json!([{
            "provider": "sharepoint", "backend_id": id.0, "display_name": "Team",
            "client_id": CLIENT, "site_id": SITE, "library_name": LIBRARY,
            "drive_id": DRIVE, "root_stable_id": ROOT,
        }])
    );
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), REFRESH);
    assert_eq!(runtime.resolve_backend(path).root_stable_id.0, ROOT);
    drop(runtime);

    let restored = runtime_in(temp.path(), store.clone());
    let locations = restored.restore_cloud_backends().await;
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].name, "Team");
    assert_eq!(locations[0].path, location.path);
    let old = restored.resolve_backend(path);
    assert_eq!(old.backend_id, id);
    assert_eq!(old.root_stable_id.0, ROOT);
    assert_eq!(selected_drive(old.adapter.as_ref()), DRIVE);
    assert_eq!(restored.restore_cloud_backends().await.len(), 1);
    assert!(Arc::ptr_eq(
        &old.adapter,
        &restored.resolve_backend(path).adapter
    ));

    // A new drive must not reuse the prior adapter even with the same root ID and client.
    let mut replacement = config;
    replacement[0]["drive_id"] = serde_json::json!("b!another-library");
    std::fs::write(
        restored.cloud_accounts_path().unwrap(),
        serde_json::to_vec(&replacement).unwrap(),
    )
    .unwrap();
    assert_eq!(restored.restore_cloud_backends().await.len(), 1);
    let new = restored.resolve_backend(path);
    assert!(!Arc::ptr_eq(&old.adapter, &new.adapter));
    assert_eq!(selected_drive(new.adapter.as_ref()), "b!another-library");

    store.fail_delete.store(true, Ordering::Relaxed);
    assert_eq!(
        disconnect(&restored, path).await,
        Err("could not delete the SharePoint secret".into())
    );
    assert_eq!(restored.load_cloud_accounts().unwrap().len(), 1);
    assert!(Arc::ptr_eq(
        &new.adapter,
        &restored.resolve_backend(path).adapter
    ));
    store.fail_delete.store(false, Ordering::Relaxed);
    // An account with a missing credential still restores offline and can be disconnected.
    store.delete(&id.0).unwrap();
    assert_eq!(restored.restore_cloud_backends().await.len(), 1);
    assert_eq!(
        selected_drive(restored.resolve_backend(path).adapter.as_ref()),
        "b!another-library"
    );
    disconnect(&restored, path).await.unwrap();
    assert!(restored.restore_cloud_backends().await.is_empty());
    assert_ne!(restored.resolve_backend(path).backend_id, id);
}

#[tokio::test]
async fn sharepoint_rotation_must_persist_before_admission_and_disconnect_revokes_it() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = runtime_in(temp.path(), store.clone());
    let id = oauth_backend_id(SHAREPOINT_PREFIX).unwrap();
    let account = SharePointAccount {
        backend_id: id.0.clone(),
        display_name: "Team".into(),
        client_id: CLIENT.into(),
        site_id: SITE.into(),
        library_name: LIBRARY.into(),
        drive_id: DRIVE.into(),
        root_stable_id: StableId(ROOT.into()),
    };
    let config = CloudAccountConfig::SharePoint(account.clone());
    runtime
        .mutate_cloud_accounts(move |runtime| {
            runtime.persist_oauth_account(
                config,
                runtime.sharepoint_secrets.as_ref(),
                SharePointSecret::new(REFRESH.into()),
                "SharePoint",
            )
        })
        .await
        .unwrap();
    let provider = runtime.graph_token_provider(
        &id,
        FakeRefresh(REFRESH, || Ok(tokens(Some(ROTATED)).into())),
        &runtime.sharepoint_secrets,
        None,
    );
    let (adapter, revoker) =
        graph_adapter(&id, provider.clone(), Some(&account.library())).unwrap();
    let location =
        runtime.register_sharepoint_backend(account, id.clone(), Arc::new(adapter), revoker);

    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(
        provider.access_token().await,
        Err(GraphError::TokenUnavailable)
    );
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), REFRESH);
    store.fail_save.store(false, Ordering::Relaxed);
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert_eq!(store.load(&id.0).unwrap().into_refresh_token(), ROTATED);
    assert_eq!(provider.ensure_request_admission(), Ok(()));

    disconnect(&runtime, Path::new(&location.path))
        .await
        .unwrap();
    assert!(matches!(
        store.load(&id.0),
        Err(CredentialError::NotFound { .. })
    ));
    assert_eq!(
        provider.ensure_request_admission(),
        Err(GraphError::TokenUnavailable)
    );
    assert_eq!(
        provider.access_token().await,
        Err(GraphError::TokenUnavailable)
    );
}
