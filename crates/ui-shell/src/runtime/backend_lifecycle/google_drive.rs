//! Drive account lifecycle. Only public settings are serialized in the account file;
//! the OS credential store owns refresh tokens and their grants.

use super::*;
use iris_auth::credential_manager::GoogleDriveSecret;
use iris_backends::google_drive::oauth::{DriveOAuth, DriveScope, OAuthError, OAuthTokens};
use iris_backends::google_drive::{
    AccessTokenProvider, DriveClient, DriveError, DriveLimits, GoogleDriveAdapter,
};

const ACCESS_TOKEN_REFRESH_SKEW: StdDuration = StdDuration::from_secs(30);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime) struct DriveAccount {
    pub(in crate::runtime) backend_id: String,
    display_name: String,
    client_id: String,
    scope_uri: String,
}

pub(in crate::runtime) trait DriveSecretStore: Send + Sync {
    fn load(&self, id: &str) -> Result<GoogleDriveSecret, CredentialError>;
    fn save(&self, id: &str, secret: GoogleDriveSecret) -> Result<(), CredentialError>;
    fn delete(&self, id: &str) -> Result<(), CredentialError>;
}

impl DriveSecretStore for CredentialManager {
    fn load(&self, id: &str) -> Result<GoogleDriveSecret, CredentialError> {
        self.load_google_drive_secret(id)
    }
    fn save(&self, id: &str, secret: GoogleDriveSecret) -> Result<(), CredentialError> {
        self.save_google_drive_secret(id, &secret)
    }
    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        self.delete_google_drive_secret(id)
    }
}

trait DriveRefresh: Send + Sync + 'static {
    fn refresh(
        &self,
        refresh_token: &str,
        grant: DriveScope,
    ) -> impl Future<Output = Result<OAuthTokens, OAuthError>> + Send;
}

impl DriveRefresh for DriveOAuth {
    async fn refresh(
        &self,
        refresh_token: &str,
        grant: DriveScope,
    ) -> Result<OAuthTokens, OAuthError> {
        DriveOAuth::refresh(self, refresh_token, grant).await
    }
}

fn oauth_error(error: OAuthError) -> DriveError {
    use reqwest::StatusCode;
    match error {
        OAuthError::InvalidClientId | OAuthError::Configuration => DriveError::Client,
        OAuthError::TokenTimeout => DriveError::Timeout,
        OAuthError::TokenTransport => DriveError::Transport,
        OAuthError::TokenStatus(status)
            if status.is_server_error()
                || matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                ) =>
        {
            DriveError::Status(status)
        }
        _ => DriveError::TokenUnavailable,
    }
}

fn usable_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn load_secret(
    store: &dyn DriveSecretStore,
    id: &str,
    configured: DriveScope,
) -> Result<(String, String, DriveScope), DriveError> {
    let (refresh_token, grant_uri) = store
        .load(id)
        .map_err(|_| DriveError::TokenUnavailable)?
        .into_parts();
    let grant = DriveScope::from_uri(&grant_uri)
        .filter(|grant| *grant == configured && usable_token(&refresh_token))
        .ok_or(DriveError::TokenUnavailable)?;
    Ok((refresh_token, grant_uri, grant))
}

struct CachedAccess {
    token: String,
    refresh_at: SystemTime,
}

impl CachedAccess {
    fn new(token: String, expires_at: SystemTime) -> Result<Self, DriveError> {
        Self::new_at(token, expires_at, SystemTime::now())
    }

    fn new_at(token: String, expires_at: SystemTime, now: SystemTime) -> Result<Self, DriveError> {
        if expires_at <= now || !usable_token(&token) {
            return Err(DriveError::InvalidToken);
        }
        let lifetime = expires_at
            .duration_since(now)
            .map_err(|_| DriveError::InvalidToken)?;
        // Refresh before expiry to leave time for token exchange and the next API request,
        // while scaling the margin for unusually short-lived access tokens.
        let skew = ACCESS_TOKEN_REFRESH_SKEW.min(lifetime / 2);
        let refresh_at = expires_at.checked_sub(skew).unwrap_or(now);
        Ok(Self { token, refresh_at })
    }

    fn is_fresh(&self, now: SystemTime) -> bool {
        now < self.refresh_at
    }
}

struct DriveTokenProvider<R>(Arc<DriveTokenState<R>>);

struct DriveTokenState<R> {
    refresher: R,
    store: Arc<dyn DriveSecretStore>,
    accounts_path: PathBuf,
    backend_id: String,
    grant: DriveScope,
    validity: Arc<DriveTokenValidity>,
}

struct DriveTokenValidity {
    revoked: std::sync::atomic::AtomicBool,
    access: Arc<tokio::sync::Mutex<Option<CachedAccess>>>,
}

impl DriveTokenValidity {
    fn new(access: Option<CachedAccess>) -> Self {
        Self {
            revoked: std::sync::atomic::AtomicBool::new(false),
            access: Arc::new(tokio::sync::Mutex::new(access)),
        }
    }

    fn ensure_active(&self) -> Result<(), DriveError> {
        if self.revoked.load(std::sync::atomic::Ordering::Acquire) {
            Err(DriveError::TokenUnavailable)
        } else {
            Ok(())
        }
    }

    fn revoke(&self) {
        self.revoked
            .store(true, std::sync::atomic::Ordering::Release);
        if let Ok(mut access) = self.access.try_lock() {
            *access = None;
        }
    }
}

#[derive(Clone)]
pub(in crate::runtime) struct DriveTokenRevoker(Arc<DriveTokenValidity>);

impl DriveTokenRevoker {
    pub(super) fn revoke(&self) {
        self.0.revoke();
    }

    pub(super) fn same_provider(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<R> Clone for DriveTokenProvider<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R> DriveTokenProvider<R> {
    fn revoker(&self) -> DriveTokenRevoker {
        DriveTokenRevoker(Arc::clone(&self.0.validity))
    }
}

impl<R: DriveRefresh> DriveTokenState<R> {
    async fn refresh(&self) -> Result<CachedAccess, DriveError> {
        self.validity.ensure_active()?;
        let id = self.backend_id.clone();
        let store = Arc::clone(&self.store);
        let expected = self.grant;
        let (refresh_token, grant_uri, grant) =
            tokio::task::spawn_blocking(move || load_secret(store.as_ref(), &id, expected))
                .await
                .map_err(|_| DriveError::TokenUnavailable)??;
        self.validity.ensure_active()?;
        let tokens = self
            .refresher
            .refresh(&refresh_token, grant)
            .await
            .map_err(oauth_error)?;
        self.validity.ensure_active()?;
        if tokens.scope != grant {
            return Err(DriveError::TokenUnavailable);
        }
        if let Some(rotated) = tokens.refresh_token.filter(|token| *token != refresh_token) {
            if !usable_token(&rotated) {
                return Err(DriveError::TokenUnavailable);
            }
            let path = self.accounts_path.clone();
            let id = self.backend_id.clone();
            let store = Arc::clone(&self.store);
            let validity = Arc::clone(&self.validity);
            tokio::task::spawn_blocking(move || {
                // Share the writer lock with connect/disconnect. A late refresh must not
                // recreate a deleted secret or overwrite a credential changed elsewhere.
                let lock =
                    open_cloud_accounts_lock(&path).map_err(|_| DriveError::TokenUnavailable)?;
                lock.lock().map_err(|_| DriveError::TokenUnavailable)?;
                validity.ensure_active()?;
                let (current, _, _) = load_secret(store.as_ref(), &id, grant)?;
                if current != refresh_token {
                    return Err(DriveError::TokenUnavailable);
                }
                validity.ensure_active()?;
                store
                    .save(&id, GoogleDriveSecret::new(rotated, grant_uri))
                    .map_err(|_| DriveError::TokenUnavailable)
            })
            .await
            .map_err(|_| DriveError::TokenUnavailable)??;
        }
        self.validity.ensure_active()?;
        CachedAccess::new(tokens.access_token, tokens.expires_at)
    }
}

#[async_trait::async_trait]
impl<R: DriveRefresh> AccessTokenProvider for DriveTokenProvider<R> {
    async fn access_token(&self) -> Result<String, DriveError> {
        self.0.validity.ensure_active()?;
        let mut cached = Arc::clone(&self.0.validity.access).lock_owned().await;
        self.0.validity.ensure_active()?;
        if let Some(access) = cached
            .as_ref()
            .filter(|access| access.is_fresh(SystemTime::now()))
        {
            let token = access.token.clone();
            self.0.validity.ensure_active()?;
            return Ok(token);
        }
        *cached = None;
        let provider = Arc::clone(&self.0);
        // Once refreshing, finish rotation even if the initiating request is cancelled.
        tokio::spawn(async move {
            let access = provider.refresh().await?;
            provider.validity.ensure_active()?;
            let token = access.token.clone();
            *cached = Some(access);
            if let Err(error) = provider.validity.ensure_active() {
                *cached = None;
                return Err(error);
            }
            Ok(token)
        })
        .await
        .map_err(|_| DriveError::TokenUnavailable)?
    }

    fn ensure_request_admission(&self) -> Result<(), DriveError> {
        self.0.validity.ensure_active()
    }
}

impl DriveAccount {
    fn id(&self) -> Result<BackendId, DriveError> {
        let valid = self
            .backend_id
            .strip_prefix("google-drive:")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        valid
            .then(|| BackendId(self.backend_id.clone()))
            .ok_or(DriveError::Client)
    }
}

impl AppRuntime {
    /// Connects with tokens supplied by a completed public-client OAuth flow. The caller owns
    /// authorization; this validates the account and saves only the refresh token and grant.
    pub async fn connect_google_drive_account(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        selected_scope: DriveScope,
        tokens: OAuthTokens,
    ) -> Result<CloudSidebarLocation, String> {
        let refresher =
            DriveOAuth::new(&client_id).map_err(|error| oauth_error(error).to_string())?;
        self.connect_google_drive_with(
            display_name,
            client_id,
            selected_scope,
            tokens,
            refresher,
            async |adapter| {
                adapter
                    .connect()
                    .await
                    .map(|_| ())
                    .map_err(|_| "could not validate the Google Drive account".into())
            },
        )
        .await
    }

    async fn connect_google_drive_with(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        selected_scope: DriveScope,
        tokens: OAuthTokens,
        refresher: impl DriveRefresh,
        validate: impl AsyncFnOnce(&GoogleDriveAdapter) -> Result<(), String>,
    ) -> Result<CloudSidebarLocation, String> {
        if tokens.scope != selected_scope {
            return Err("Google Drive grant does not match the selected scope".into());
        }
        let refresh_token = tokens
            .refresh_token
            .filter(|token| usable_token(token))
            .ok_or("Google Drive authorization did not provide a usable refresh token")?;
        let access = CachedAccess::new(tokens.access_token, tokens.expires_at)
            .map_err(|error| error.to_string())?;
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| "could not generate a Google Drive account ID")?;
        let backend_id = BackendId(format!("google-drive:{:032x}", u128::from_be_bytes(id)));
        let account = DriveAccount {
            backend_id: backend_id.0.clone(),
            display_name,
            client_id,
            scope_uri: selected_scope.as_str().into(),
        };
        let validation_client =
            DriveClient::new(&access.token).map_err(|error| error.to_string())?;
        validate(&GoogleDriveAdapter::new(
            validation_client,
            backend_id.clone(),
        ))
        .await?;
        let (adapter, revoker) = self
            .google_drive_adapter(backend_id.clone(), selected_scope, refresher, Some(access))
            .map_err(|error| error.to_string())?;
        let secret = GoogleDriveSecret::new(refresh_token, account.scope_uri.clone());

        self.mutate_cloud_accounts(move |runtime| {
            let mut configs = runtime
                .load_cloud_accounts()
                .map_err(|_| "could not read cloud account configuration")?;
            if configs
                .iter()
                .any(|config| cloud_account_backend_id(config) == backend_id.0)
            {
                return Err("Google Drive account ID is already in use".into());
            }
            configs.push(CloudAccountConfig::GoogleDrive(account.clone()));
            let pending = runtime
                .stage_cloud_accounts(&configs)
                .map_err(|_| "could not stage cloud account configuration")?;
            let result = runtime
                .drive_secrets
                .save(&backend_id.0, secret)
                .map_err(|_| "could not save the Google Drive secret")
                .and_then(|()| {
                    runtime
                        .publish_cloud_accounts(pending)
                        .map_err(|_| "could not publish cloud account configuration")
                });
            if let Err(error) = result {
                return match runtime.delete_google_drive_secret(&backend_id.0) {
                    Ok(()) => Err(error.into()),
                    Err(cleanup_error) => Err(format!("{error}; {cleanup_error}")),
                };
            }
            Ok(runtime.register_google_drive_backend(
                account,
                backend_id,
                selected_scope,
                Arc::new(adapter),
                revoker,
            ))
        })
        .await
    }

    pub(super) async fn restore_google_drive_account(
        &self,
        account: DriveAccount,
    ) -> Result<CloudSidebarLocation, DriveError> {
        let backend_id = account.id()?;
        let result = self
            .build_restored_google_drive(&account, &backend_id)
            .await;
        match result {
            Ok((adapter, grant, revoker)) => Ok(
                self.register_google_drive_backend(account, backend_id, grant, adapter, revoker)
            ),
            Err(error) => {
                self.unregister_mount(&virtual_root_path(&backend_id));
                Err(error)
            }
        }
    }

    async fn build_restored_google_drive(
        &self,
        account: &DriveAccount,
        backend_id: &BackendId,
    ) -> Result<(Arc<dyn BackendAdapter>, DriveScope, DriveTokenRevoker), DriveError> {
        let configured =
            DriveScope::from_uri(&account.scope_uri).ok_or(DriveError::TokenUnavailable)?;
        let store = Arc::clone(&self.drive_secrets);
        let id = backend_id.0.clone();
        let saved_grant_matches =
            tokio::task::spawn_blocking(move || load_secret(store.as_ref(), &id, configured))
                .await
                .ok()
                .and_then(Result::ok)
                .is_some_and(|(_, _, grant)| grant == configured);
        // Keep a configured account visible when its credential is missing or stale so it
        // can be disconnected or reconnected. Reuse the provider only when both its grant
        // and token invalidation handle still match the account.
        let grant = configured;
        if saved_grant_matches {
            let backends = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = backends.iter().find(|entry| {
                entry.backend_id == *backend_id
                    && entry.drive_oauth.as_ref().is_some_and(|(client, scope)| {
                        *client == account.client_id && *scope == configured
                    })
            }) {
                if let (Some(revoker), Some(adapter)) = (
                    existing.drive_token_revoker.clone(),
                    self.registry
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .get(backend_id),
                ) {
                    return Ok((adapter, grant, revoker));
                }
            }
        }
        let refresher = DriveOAuth::new(&account.client_id).map_err(oauth_error)?;
        let (adapter, revoker) =
            self.google_drive_adapter(backend_id.clone(), grant, refresher, None)?;
        Ok((Arc::new(adapter), grant, revoker))
    }

    fn google_drive_adapter(
        &self,
        backend_id: BackendId,
        grant: DriveScope,
        refresher: impl DriveRefresh,
        access: Option<CachedAccess>,
    ) -> Result<(GoogleDriveAdapter, DriveTokenRevoker), DriveError> {
        let validity = Arc::new(DriveTokenValidity::new(access));
        let provider = DriveTokenProvider(Arc::new(DriveTokenState {
            refresher,
            store: Arc::clone(&self.drive_secrets),
            accounts_path: self.cloud_accounts_path.clone(),
            backend_id: backend_id.0.clone(),
            grant,
            validity,
        }));
        let revoker = provider.revoker();
        DriveClient::with_token_provider(provider, DriveLimits::default())
            .map(|client| (GoogleDriveAdapter::new(client, backend_id), revoker))
    }

    fn register_google_drive_backend(
        &self,
        account: DriveAccount,
        backend_id: BackendId,
        grant: DriveScope,
        adapter: Arc<dyn BackendAdapter>,
        revoker: DriveTokenRevoker,
    ) -> CloudSidebarLocation {
        self.register_remote_backend_entry(
            RegisteredBackend {
                root_path: virtual_root_path(&backend_id),
                backend_id,
                display_name: account.display_name,
                kind: VolumeKind::OtherNetwork,
                root_stable_id: StableId("root".into()),
                drive_oauth: Some((account.client_id, grant)),
                drive_token_revoker: Some(revoker),
            },
            adapter,
        )
    }

    pub(super) fn delete_google_drive_secret(&self, backend_id: &str) -> Result<(), String> {
        self.drive_secrets
            .delete(backend_id)
            .map_err(|_| "could not delete the Google Drive secret".into())
    }
}

#[cfg(test)]
mod tests;
