//! OneDrive accounts and the Graph adapter lifecycle shared with SharePoint.

use super::{oauth::*, *};
use iris_backends::one_drive::oauth::{OAuthTokens, OneDriveOAuth};
use iris_backends::one_drive::{
    AccessTokenProvider, DocumentLibrary, GraphClient, GraphError, GraphLimits, OneDriveAdapter,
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
        OneDriveOAuth::refresh(self, refresh_token)
            .await
            .map(Into::into)
            .map_err(|error| oauth_error(error.kind()))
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
impl<R: RefreshSession> AccessTokenProvider for TokenProvider<R> {
    async fn access_token(&self) -> Result<String, GraphError> {
        self.token().await.map_err(Into::into)
    }

    fn ensure_request_admission(&self) -> Result<(), GraphError> {
        self.ensure_active().map_err(Into::into)
    }
}

pub(super) fn initial_graph_tokens(
    tokens: OAuthTokens,
    label: &str,
) -> Result<(CachedAccess, String), String> {
    let refresh = tokens
        .refresh_token
        .filter(|token| usable_token(token))
        .ok_or_else(|| format!("{label} authorization did not provide a usable refresh token"))?;
    let access = CachedAccess::new(tokens.access_token, tokens.expires_at)
        .map_err(|error| GraphError::from(error).to_string())?;
    Ok((access, refresh))
}

pub(super) fn graph_adapter(
    id: &BackendId,
    provider: TokenProvider<impl RefreshSession>,
    library: Option<&DocumentLibrary>,
) -> Result<(OneDriveAdapter, TokenRevoker), GraphError> {
    let revoker = provider.revoker();
    let client = GraphClient::with_token_provider(provider, GraphLimits::default())?;
    let adapter = match library {
        Some(library) => OneDriveAdapter::for_library(&client, id.clone(), library)?,
        None => OneDriveAdapter::new(client, id.clone()),
    };
    Ok((adapter, revoker))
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
        let (access, refresh_token) = initial_graph_tokens(tokens, "OneDrive")?;
        let backend_id = oauth_backend_id(ONE_DRIVE_PREFIX)?;
        let provider =
            self.graph_token_provider(&backend_id, oauth, &self.one_drive_secrets, Some(access));
        let (adapter, revoker) =
            graph_adapter(&backend_id, provider, None).map_err(|error| error.to_string())?;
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
        let provider = self.graph_token_provider(id, oauth, &self.one_drive_secrets, None);
        self.restore_graph_adapter(
            id,
            &account.root_stable_id,
            &OAuthClient::OneDrive(account.client_id.clone()),
            provider,
            None,
        )
        .await
    }

    pub(super) async fn restore_graph_adapter(
        &self,
        id: &BackendId,
        root_stable_id: &StableId,
        key: &OAuthClient,
        provider: TokenProvider<impl RefreshSession>,
        library: Option<&DocumentLibrary>,
    ) -> Result<(Arc<dyn BackendAdapter>, TokenRevoker), GraphError> {
        // Keep accounts visible and disconnectable even if their saved credential is missing.
        if provider.has_usable_refresh_token().await {
            let backends = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(revoker) = backends
                .iter()
                .find(|entry| {
                    entry.backend_id == *id
                        && &entry.root_stable_id == root_stable_id
                        && entry.oauth_client.as_ref() == Some(key)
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
        let (adapter, revoker) = graph_adapter(id, provider, library)?;
        Ok((Arc::new(adapter), revoker))
    }

    pub(super) fn graph_token_provider<R: RefreshSession>(
        &self,
        id: &BackendId,
        oauth: R,
        store: &Arc<dyn OAuthSecretStore<R::Secret>>,
        access: Option<CachedAccess>,
    ) -> TokenProvider<R> {
        TokenProvider::new(
            oauth,
            Arc::clone(store),
            self.cloud_accounts_path.clone(),
            id.0.clone(),
            access,
        )
    }

    fn register_one_drive_backend(
        &self,
        account: OneDriveAccount,
        backend_id: BackendId,
        adapter: Arc<dyn BackendAdapter>,
        revoker: TokenRevoker,
    ) -> CloudSidebarLocation {
        self.register_graph_backend(
            backend_id,
            account.display_name,
            account.root_stable_id,
            OAuthClient::OneDrive(account.client_id),
            adapter,
            revoker,
        )
    }

    pub(super) fn register_graph_backend(
        &self,
        backend_id: BackendId,
        display_name: String,
        root_stable_id: StableId,
        client: OAuthClient,
        adapter: Arc<dyn BackendAdapter>,
        revoker: TokenRevoker,
    ) -> CloudSidebarLocation {
        self.register_remote_backend_entry(
            RegisteredBackend {
                root_path: virtual_root_path(&backend_id),
                backend_id,
                display_name,
                root_stable_id,
                kind: VolumeKind::OtherNetwork,
                oauth_client: Some(client),
                oauth_token_revoker: Some(revoker),
            },
            adapter,
        )
    }
}

#[cfg(test)]
mod tests;
