//! Persist and restore a SharePoint account for a single selected document library.

use super::{
    oauth::*,
    one_drive::{graph_adapter, initial_graph_tokens},
    *,
};
use iris_backends::one_drive::oauth::{OAuthTokens, SharePointOAuth};
use iris_backends::one_drive::{DocumentLibrary, GraphError, OneDriveAdapter};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime) struct SharePointAccount {
    pub(in crate::runtime) backend_id: String,
    display_name: String,
    client_id: String,
    site_id: String,
    library_name: String,
    // Graph's document library ID is its drive ID, not the site's default drive.
    drive_id: String,
    root_stable_id: StableId,
}

impl SharePointAccount {
    fn oauth_client(&self) -> OAuthClient {
        OAuthClient::SharePoint {
            client_id: self.client_id.clone(),
            site_id: self.site_id.clone(),
            drive_id: self.drive_id.clone(),
            library_name: self.library_name.clone(),
        }
    }

    fn library(&self) -> DocumentLibrary {
        DocumentLibrary {
            id: self.drive_id.clone(),
            name: self.library_name.clone(),
        }
    }
}

impl OAuthSecretStore<SharePointSecret> for CredentialManager {
    fn load(&self, id: &str) -> Result<SharePointSecret, CredentialError> {
        self.load_sharepoint_secret(id)
    }
    fn save(&self, id: &str, secret: SharePointSecret) -> Result<(), CredentialError> {
        self.save_sharepoint_secret(id, &secret)
    }
    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        self.delete_sharepoint_secret(id)
    }
}

impl RefreshSession for SharePointOAuth {
    type Secret = SharePointSecret;

    fn unpack(&self, secret: Self::Secret) -> Option<String> {
        Some(secret.into_refresh_token())
    }

    fn secret(&self, refresh_token: String) -> Self::Secret {
        SharePointSecret::new(refresh_token)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<RefreshedTokens, TokenError> {
        SharePointOAuth::refresh(self, refresh_token)
            .await
            .map(Into::into)
            .map_err(|error| oauth_error(error.kind()))
    }
}

impl AppRuntime {
    #[allow(
        dead_code,
        reason = "The SharePoint authorization and picker UI is not wired yet"
    )]
    pub(crate) async fn connect_sharepoint_account(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        site_id: String,
        library: DocumentLibrary,
        tokens: OAuthTokens,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let oauth = SharePointOAuth::new(&client_id).map_err(|error| error.to_string())?;
        self.connect_sharepoint_with(
            display_name,
            client_id,
            (site_id, library),
            tokens,
            oauth,
            async |adapter| {
                adapter
                    .root()
                    .await
                    .map(|root| root.key.stable_id)
                    .map_err(|_| "could not validate the SharePoint document library".into())
            },
        )
        .await
    }

    async fn connect_sharepoint_with(
        self: &Arc<Self>,
        display_name: String,
        client_id: String,
        (site_id, library): (String, DocumentLibrary),
        tokens: OAuthTokens,
        oauth: impl RefreshSession<Secret = SharePointSecret>,
        discover_root: impl AsyncFnOnce(&OneDriveAdapter) -> Result<StableId, String>,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let (access, refresh_token) = initial_graph_tokens(tokens, "SharePoint")?;
        let backend_id = oauth_backend_id(SHAREPOINT_PREFIX)?;
        let provider =
            self.graph_token_provider(&backend_id, oauth, &self.sharepoint_secrets, Some(access));
        let (adapter, revoker) = graph_adapter(&backend_id, provider, Some(&library))
            .map_err(|error| error.to_string())?;
        let root_stable_id = discover_root(&adapter).await?;
        let account = SharePointAccount {
            backend_id: backend_id.0.clone(),
            display_name,
            client_id,
            site_id,
            drive_id: library.id,
            library_name: library.name,
            root_stable_id,
        };
        self.mutate_cloud_accounts(move |runtime| {
            runtime.persist_oauth_account(
                CloudAccountConfig::SharePoint(account.clone()),
                runtime.sharepoint_secrets.as_ref(),
                SharePointSecret::new(refresh_token),
                "SharePoint",
            )?;
            Ok(vec![runtime.register_sharepoint_backend(
                account,
                backend_id,
                Arc::new(adapter),
                revoker,
            )])
        })
        .await
    }

    pub(super) async fn restore_sharepoint_account(
        &self,
        account: SharePointAccount,
    ) -> Result<Vec<CloudSidebarLocation>, GraphError> {
        oauth_account_suffix(&account.backend_id, SHAREPOINT_PREFIX).ok_or(GraphError::Client)?;
        let id = BackendId(account.backend_id.clone());
        let result = async {
            let oauth = SharePointOAuth::new(&account.client_id)
                .map_err(|error| oauth_error(error.kind()))?;
            let provider = self.graph_token_provider(&id, oauth, &self.sharepoint_secrets, None);
            self.restore_graph_adapter(
                &id,
                &account.root_stable_id,
                &account.oauth_client(),
                provider,
                Some(&account.library()),
            )
            .await
        }
        .await;
        match result {
            Ok((adapter, revoker)) => {
                Ok(vec![self.register_sharepoint_backend(
                    account, id, adapter, revoker,
                )])
            }
            Err(error) => {
                self.unregister_cloud_root(&virtual_root_path(&id));
                Err(error)
            }
        }
    }

    fn register_sharepoint_backend(
        &self,
        account: SharePointAccount,
        backend_id: BackendId,
        adapter: Arc<dyn BackendAdapter>,
        revoker: TokenRevoker,
    ) -> CloudSidebarLocation {
        let client = account.oauth_client();
        self.register_graph_backend(
            backend_id,
            account.display_name,
            account.root_stable_id,
            client,
            adapter,
            revoker,
        )
    }
}

#[cfg(test)]
mod tests;
