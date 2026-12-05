//! OneDrive account configuration and Graph adapter registration. The refresh token is stored
//! separately in the OS credential store; the access token lives only in the OAuth provider.

use super::{oauth::*, *};
use iris_backends::one_drive::oauth::{OAuthTokens, OneDriveOAuth};
use iris_backends::one_drive::{
    AccessTokenProvider, GraphClient, GraphError, GraphLimits, OneDriveAdapter,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime) struct OneDriveAccount {
    pub(in crate::runtime) backend_id: String,
    display_name: String,
    client_id: String,
    // The opaque Graph item ID, not a display path or a synthetic name. Keeping it here
    // allows startup to restore the account without a network request.
    root_stable_id: StableId,
}

impl OAuthSecretStore<OneDriveSecret> for CredentialManager {
    fn load(&self, id: &str) -> Result<OneDriveSecret, CredentialError> {
        self.load_one_drive_secret(id)
    }
    fn save(&self, id: &str, secret: OneDriveSecret) -> Result<(), CredentialError> {
        self.save_one_drive_secret(id, &secret)
    }
    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        self.delete_one_drive_secret(id)
    }
}

impl RefreshSession for OneDriveOAuth {
    type Secret = OneDriveSecret;

    fn unpack(&self, secret: Self::Secret) -> Option<String> {
        Some(secret.into_refresh_token())
    }

    fn secret(&self, refresh_token: String) -> Self::Secret {
        OneDriveSecret::new(refresh_token)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<RefreshedTokens, TokenError> {
        let tokens = OneDriveOAuth::refresh(self, refresh_token)
            .await
            .map_err(|error| oauth_error(error.kind()))?;
        Ok(RefreshedTokens {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at: tokens.expires_at,
        })
    }
}

impl From<TokenError> for GraphError {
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

#[async_trait::async_trait]
impl<R: RefreshSession<Secret = OneDriveSecret>> AccessTokenProvider for TokenProvider<R> {
    async fn access_token(&self) -> Result<String, GraphError> {
        self.token().await.map_err(Into::into)
    }

    fn ensure_request_admission(&self) -> Result<(), GraphError> {
        self.ensure_active().map_err(Into::into)
    }
}

impl AppRuntime {
    pub(crate) async fn connect_one_drive_account(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        tokens: OAuthTokens,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let oauth = OneDriveOAuth::new(&client_id).map_err(|error| error.to_string())?;
        self.connect_one_drive_with(display_name, client_id, tokens, oauth, async |adapter| {
            adapter
                .root()
                .await
                .map(|root| root.key.stable_id)
                .map_err(|_| "could not validate the OneDrive account".into())
        })
        .await
    }

    async fn connect_one_drive_with(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        tokens: OAuthTokens,
        oauth: impl RefreshSession<Secret = OneDriveSecret>,
        discover_root: impl AsyncFnOnce(&OneDriveAdapter) -> Result<StableId, String>,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let refresh_token = tokens
            .refresh_token
            .filter(|token| usable_token(token))
            .ok_or("OneDrive authorization did not provide a usable refresh token")?;
        let access = CachedAccess::new(tokens.access_token, tokens.expires_at)
            .map_err(|error| GraphError::from(error).to_string())?;
        let backend_id = oauth_backend_id(ONE_DRIVE_PREFIX)?;
        let (adapter, revoker) = self
            .one_drive_adapter(&backend_id, oauth, Some(access))
            .map_err(|error| error.to_string())?;
        let root_stable_id = discover_root(&adapter).await?;
        let account = OneDriveAccount {
            backend_id: backend_id.0.clone(),
            display_name,
            client_id,
            root_stable_id,
        };
        let secret = OneDriveSecret::new(refresh_token);
        self.mutate_cloud_accounts(move |runtime| {
            runtime.persist_oauth_account(
                CloudAccountConfig::OneDrive(account.clone()),
                runtime.one_drive_secrets.as_ref(),
                secret,
                "OneDrive",
            )?;
            Ok(vec![runtime.register_one_drive_backend(
                account,
                backend_id,
                Arc::new(adapter),
                revoker,
            )])
        })
        .await
    }

    pub(super) async fn restore_one_drive_account(
        &self,
        account: OneDriveAccount,
    ) -> Result<Vec<CloudSidebarLocation>, GraphError> {
        oauth_account_suffix(&account.backend_id, ONE_DRIVE_PREFIX).ok_or(GraphError::Client)?;
        let id = BackendId(account.backend_id.clone());
        match self.build_restored_one_drive(&account, &id).await {
            Ok((adapter, revoker)) => Ok(vec![
                self.register_one_drive_backend(account, id, adapter, revoker)
            ]),
            Err(error) => {
                self.unregister_cloud_root(&virtual_root_path(&id));
                Err(error)
            }
        }
    }

    async fn build_restored_one_drive(
        &self,
        account: &OneDriveAccount,
        id: &BackendId,
    ) -> Result<(Arc<dyn BackendAdapter>, TokenRevoker), GraphError> {
        let oauth =
            OneDriveOAuth::new(&account.client_id).map_err(|error| oauth_error(error.kind()))?;
        let store = Arc::clone(&self.one_drive_secrets);
        let credential_id = id.0.clone();
        let has_secret = tokio::task::spawn_blocking(move || {
            store
                .load(&credential_id)
                .is_ok_and(|secret| usable_token(&secret.into_refresh_token()))
        })
        .await
        .unwrap_or(false);
        // Keep accounts visible and disconnectable even if their saved credential is missing.
        if has_secret {
            let backends = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let key = OAuthClient::OneDrive(account.client_id.clone());
            if let Some(revoker) = backends
                .iter()
                .find(|entry| {
                    entry.backend_id == *id
                        && entry.root_stable_id == account.root_stable_id
                        && entry.oauth_client.as_ref() == Some(&key)
                })
                .and_then(|entry| entry.oauth_token_revoker.clone())
            {
                if let Some(adapter) = self
                    .registry
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(id)
                {
                    return Ok((adapter, revoker));
                }
            }
        }
        let (adapter, revoker) = self.one_drive_adapter(id, oauth, None)?;
        Ok((Arc::new(adapter), revoker))
    }

    fn one_drive_adapter(
        &self,
        id: &BackendId,
        oauth: impl RefreshSession<Secret = OneDriveSecret>,
        access: Option<CachedAccess>,
    ) -> Result<(OneDriveAdapter, TokenRevoker), GraphError> {
        let provider = TokenProvider::new(
            oauth,
            Arc::clone(&self.one_drive_secrets),
            self.cloud_accounts_path.clone(),
            id.0.clone(),
            access,
        );
        let revoker = provider.revoker();
        let client = GraphClient::with_token_provider(provider, GraphLimits::default())?;
        Ok((OneDriveAdapter::new(client, id.clone()), revoker))
    }

    fn register_one_drive_backend(
        &self,
        account: OneDriveAccount,
        backend_id: BackendId,
        adapter: Arc<dyn BackendAdapter>,
        revoker: TokenRevoker,
    ) -> CloudSidebarLocation {
        self.register_remote_backend_entry(
            RegisteredBackend {
                root_path: virtual_root_path(&backend_id),
                backend_id,
                display_name: account.display_name,
                root_stable_id: account.root_stable_id,
                kind: VolumeKind::OtherNetwork,
                oauth_client: Some(OAuthClient::OneDrive(account.client_id)),
                oauth_token_revoker: Some(revoker),
            },
            adapter,
        )
    }
}

#[cfg(test)]
mod tests;
