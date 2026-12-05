//! Drive account lifecycle. Only public settings are serialized in the account file;
//! the OS credential store owns refresh tokens and their grants.

use super::{oauth::*, *};
use iris_auth::credential_manager::GoogleDriveSecret;
use iris_backends::google_drive::oauth::{DriveOAuth, DriveScope, OAuthError, OAuthTokens};
use iris_backends::google_drive::{
    AccessTokenProvider, DriveClient, DriveError, DriveLimits, GoogleDriveAdapter,
    SHARED_DRIVE_CATALOG_ROOT_ID,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime) struct DriveAccount {
    pub(in crate::runtime) backend_id: String,
    display_name: String,
    client_id: String,
    scope_uri: String,
}

impl OAuthSecretStore<GoogleDriveSecret> for CredentialManager {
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

#[derive(Clone)]
struct DriveRefreshSession<R> {
    refresher: R,
    grant: DriveScope,
}

impl<R: DriveRefresh> RefreshSession for DriveRefreshSession<R> {
    type Secret = GoogleDriveSecret;

    fn unpack(&self, secret: Self::Secret) -> Option<String> {
        unpack_drive_secret(secret, self.grant)
    }

    fn secret(&self, refresh_token: String) -> Self::Secret {
        GoogleDriveSecret::new(refresh_token, self.grant.as_str().into())
    }

    async fn refresh(&self, refresh_token: &str) -> Result<RefreshedTokens, TokenError> {
        let tokens = self
            .refresher
            .refresh(refresh_token, self.grant)
            .await
            .map_err(|error| oauth_error(&error))?;
        if tokens.scope != self.grant {
            return Err(TokenError::Unavailable);
        }
        Ok(tokens.into())
    }
}

impl From<OAuthTokens> for RefreshedTokens {
    fn from(tokens: OAuthTokens) -> Self {
        Self {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at: tokens.expires_at,
        }
    }
}

fn unpack_drive_secret(secret: GoogleDriveSecret, grant: DriveScope) -> Option<String> {
    let (token, scope_uri) = secret.into_parts();
    (scope_uri == grant.as_str() && usable_token(&token)).then_some(token)
}

impl From<TokenError> for DriveError {
    fn from(error: TokenError) -> Self {
        match error {
            TokenError::Client => Self::Client,
            TokenError::InvalidToken => Self::InvalidToken,
            TokenError::Unavailable => Self::TokenUnavailable,
            TokenError::Timeout => Self::Timeout,
            TokenError::Transport => Self::Transport,
            TokenError::Status(status) => Self::Status(status),
        }
    }
}

type DrivePendingAccess<R> = PendingAccess<DriveRefreshSession<R>>;
type DriveTokenProvider<R> = TokenProvider<DriveRefreshSession<R>>;

#[async_trait::async_trait]
impl<R: DriveRefresh> AccessTokenProvider for DrivePendingAccess<R> {
    async fn access_token(&self) -> Result<String, DriveError> {
        self.token().await.map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl<R: DriveRefresh> AccessTokenProvider for DriveTokenProvider<R> {
    async fn access_token(&self) -> Result<String, DriveError> {
        self.token().await.map_err(Into::into)
    }

    fn ensure_request_admission(&self) -> Result<(), DriveError> {
        self.ensure_active().map_err(Into::into)
    }
}

impl DriveAccount {
    fn id(&self) -> Result<BackendId, DriveError> {
        drive_account_suffix(&self.backend_id)
            .map(|_| BackendId(self.backend_id.clone()))
            .ok_or(DriveError::Client)
    }

    pub(super) fn configured_shared_backend_id(&self) -> Option<BackendId> {
        let grant = DriveScope::from_uri(&self.scope_uri)?;
        granted_shared_backend_id(&self.id().ok()?, grant)
    }
}

struct DriveBackends {
    my_drive: Arc<dyn BackendAdapter>,
    shared: Option<(BackendId, Arc<dyn BackendAdapter>)>,
    revoker: TokenRevoker,
}

impl DriveBackends {
    fn new(
        my_drive: GoogleDriveAdapter,
        revoker: TokenRevoker,
        shared_id: Option<BackendId>,
        grant: DriveScope,
    ) -> Result<Self, DriveError> {
        let shared = shared_id
            .map(|id| {
                my_drive
                    .shared_drive_catalog(id.clone(), grant)
                    .map(|adapter| (id, Arc::new(adapter) as Arc<dyn BackendAdapter>))
                    .map_err(|_| DriveError::Client)
            })
            .transpose()?;
        Ok(Self {
            my_drive: Arc::new(my_drive),
            shared,
            revoker,
        })
    }
}

fn granted_shared_backend_id(backend_id: &BackendId, grant: DriveScope) -> Option<BackendId> {
    (grant == DriveScope::FullDrive)
        .then(|| shared_drive_backend_id(&backend_id.0))
        .flatten()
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
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let refresher = DriveOAuth::new(&client_id)
            .map_err(|error| DriveError::from(oauth_error(&error)).to_string())?;
        self.connect_google_drive_with(
            display_name,
            client_id,
            selected_scope,
            tokens,
            refresher,
            async |adapter, _| {
                adapter
                    .connect()
                    .await
                    .map(|_| ())
                    .map_err(|_| "could not validate the Google Drive account".into())
            },
        )
        .await
    }

    async fn connect_google_drive_with<R: DriveRefresh + Clone>(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        selected_scope: DriveScope,
        tokens: OAuthTokens,
        refresher: R,
        validate: impl AsyncFnOnce(&GoogleDriveAdapter, &DrivePendingAccess<R>) -> Result<(), String>,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        if tokens.scope != selected_scope {
            return Err("Google Drive grant does not match the selected scope".into());
        }
        let tokens = PendingTokens::new(tokens).map_err(|error| match error {
            TokenError::Unavailable => {
                "Google Drive authorization did not provide a usable refresh token".into()
            }
            error => DriveError::from(error).to_string(),
        })?;
        let session = DriveRefreshSession {
            refresher,
            grant: selected_scope,
        };
        let pending = PendingAccess::new(session.clone(), tokens);
        let backend_id = oauth_backend_id(GOOGLE_DRIVE_PREFIX)?;
        let account = DriveAccount {
            backend_id: backend_id.0.clone(),
            display_name,
            client_id,
            scope_uri: selected_scope.as_str().into(),
        };
        {
            let client = DriveClient::with_token_provider(pending.clone(), DriveLimits::default())
                .map_err(|error| error.to_string())?;
            let validation_adapter = GoogleDriveAdapter::new(client, backend_id.clone());
            validate(&validation_adapter, &pending).await?;
        }
        let tokens = pending
            .take_tokens()
            .await
            .ok_or_else(|| DriveError::TokenUnavailable.to_string())?;
        let secret = session.secret(tokens.refresh);
        let (adapter, revoker) = self
            .google_drive_adapter(backend_id.clone(), session, tokens.access)
            .map_err(|error| error.to_string())?;
        let backends = DriveBackends::new(
            adapter,
            revoker,
            granted_shared_backend_id(&backend_id, selected_scope),
            selected_scope,
        )
        .map_err(|error| error.to_string())?;

        self.mutate_cloud_accounts(move |runtime| {
            runtime.persist_oauth_account(
                CloudAccountConfig::GoogleDrive(account.clone()),
                runtime.drive_secrets.as_ref(),
                secret,
                "Google Drive",
            )?;
            Ok(runtime.register_google_drive_backends(
                account,
                backend_id,
                selected_scope,
                backends,
            ))
        })
        .await
    }

    pub(super) async fn restore_google_drive_account(
        &self,
        account: DriveAccount,
    ) -> Result<Vec<CloudSidebarLocation>, DriveError> {
        let backend_id = account.id()?;
        match self
            .build_restored_google_drive(&account, &backend_id)
            .await
        {
            Ok((backends, grant)) => {
                Ok(self.register_google_drive_backends(account, backend_id, grant, backends))
            }
            Err(error) => {
                self.unregister_cloud_account_roots(&virtual_root_path(&backend_id));
                Err(error)
            }
        }
    }

    async fn build_restored_google_drive(
        &self,
        account: &DriveAccount,
        backend_id: &BackendId,
    ) -> Result<(DriveBackends, DriveScope), DriveError> {
        let grant = DriveScope::from_uri(&account.scope_uri).ok_or(DriveError::TokenUnavailable)?;
        let store = Arc::clone(&self.drive_secrets);
        let id = backend_id.0.clone();
        let saved_grant_matches = tokio::task::spawn_blocking(move || {
            store
                .load(&id)
                .ok()
                .and_then(|secret| unpack_drive_secret(secret, grant))
                .is_some()
        })
        .await
        .unwrap_or(false);
        // Keep My Drive visible when the credential is missing or stale so the account can
        // still be disconnected. Only an established full grant gets a Shared Drives view.
        let shared_id = if saved_grant_matches {
            let shared_id = granted_shared_backend_id(backend_id, grant);
            if let Some(backends) =
                self.reusable_drive_backends(account, backend_id, grant, shared_id.as_ref())
            {
                return Ok((backends, grant));
            }
            shared_id
        } else {
            None
        };
        let refresher = DriveOAuth::new(&account.client_id).map_err(|error| oauth_error(&error))?;
        let (adapter, revoker) = self.google_drive_adapter(
            backend_id.clone(),
            DriveRefreshSession { refresher, grant },
            None,
        )?;
        Ok((
            DriveBackends::new(adapter, revoker, shared_id, grant)?,
            grant,
        ))
    }

    fn reusable_drive_backends(
        &self,
        account: &DriveAccount,
        backend_id: &BackendId,
        grant: DriveScope,
        shared_id: Option<&BackendId>,
    ) -> Option<DriveBackends> {
        let backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let existing = backends.iter().find(|entry| {
            entry.backend_id == *backend_id
                && entry
                    .oauth_client
                    .as_ref()
                    .is_some_and(|client| matches!(client, OAuthClient::GoogleDrive(id, scope) if *id == account.client_id && *scope == grant))
        })?;
        let revoker = existing.oauth_token_revoker.clone()?;
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let my_drive = registry.get(backend_id)?;
        let shared = if let Some(id) = shared_id {
            // Reuse the pair together; never mix adapters from different token lifetimes.
            backends.iter().find(|entry| {
                entry.backend_id == *id
                    && entry
                        .oauth_token_revoker
                        .as_ref()
                        .is_some_and(|other| other.same_provider(&revoker))
            })?;
            Some((id.clone(), registry.get(id)?))
        } else {
            None
        };
        Some(DriveBackends {
            my_drive,
            shared,
            revoker,
        })
    }

    fn google_drive_adapter(
        &self,
        backend_id: BackendId,
        session: DriveRefreshSession<impl DriveRefresh>,
        access: Option<CachedAccess>,
    ) -> Result<(GoogleDriveAdapter, TokenRevoker), DriveError> {
        let provider = DriveTokenProvider::new(
            session,
            Arc::clone(&self.drive_secrets),
            self.cloud_accounts_path.clone(),
            backend_id.0.clone(),
            access,
        );
        let revoker = provider.revoker();
        DriveClient::with_token_provider(provider, DriveLimits::default())
            .map(|client| (GoogleDriveAdapter::new(client, backend_id), revoker))
    }

    fn register_google_drive_backends(
        &self,
        account: DriveAccount,
        backend_id: BackendId,
        grant: DriveScope,
        backends: DriveBackends,
    ) -> Vec<CloudSidebarLocation> {
        let DriveBackends {
            my_drive,
            shared,
            revoker,
        } = backends;
        let location = self.register_remote_backend_entry(
            RegisteredBackend {
                root_path: virtual_root_path(&backend_id),
                backend_id,
                display_name: account.display_name.clone(),
                kind: VolumeKind::OtherNetwork,
                root_stable_id: StableId("root".into()),
                oauth_client: Some(OAuthClient::GoogleDrive(account.client_id, grant)),
                oauth_token_revoker: Some(revoker.clone()),
            },
            my_drive,
        );
        if let Some((id, adapter)) = shared {
            let shared = self.register_remote_backend_entry(
                RegisteredBackend {
                    root_path: virtual_root_path(&id),
                    backend_id: id,
                    display_name: account.display_name,
                    kind: VolumeKind::OtherNetwork,
                    root_stable_id: StableId(SHARED_DRIVE_CATALOG_ROOT_ID.into()),
                    oauth_client: None, // Only My Drive is the saved account.
                    oauth_token_revoker: Some(revoker),
                },
                adapter,
            );
            vec![location, shared]
        } else {
            if let Some(path) = shared_drive_root_for_account(Path::new(&location.path)) {
                self.unregister_cloud_root(&path);
            }
            vec![location]
        }
    }

    pub(super) fn delete_google_drive_secret(&self, backend_id: &str) -> Result<(), String> {
        self.drive_secrets
            .delete(backend_id)
            .map_err(|_| "could not delete the Google Drive secret".into())
    }
}

#[cfg(test)]
mod tests;
