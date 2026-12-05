//! Discover SharePoint libraries in memory and persist only a selected library.

use super::{oauth::*, one_drive::graph_adapter, *};
use iris_backends::one_drive::oauth::{OAuthTokens, SharePointOAuth};
use iris_backends::one_drive::{
    AccessTokenProvider, DocumentLibrary, GraphClient, GraphError, GraphLimits, GraphPage,
    OneDriveAdapter,
};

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

struct SharePointTokens {
    access: Option<CachedAccess>,
    refresh: String,
}

impl SharePointTokens {
    fn new(tokens: OAuthTokens) -> Result<Self, GraphError> {
        let refresh = tokens
            .refresh_token
            .filter(|token| usable_token(token))
            .ok_or(GraphError::TokenUnavailable)?;
        let now = SystemTime::now();
        let access = (tokens.expires_at > now)
            .then(|| CachedAccess::new_at(tokens.access_token, tokens.expires_at, now))
            .transpose()?;
        Ok(Self { access, refresh })
    }

    async fn ensure_fresh(
        &mut self,
        oauth: &impl RefreshSession<Secret = SharePointSecret>,
    ) -> Result<&CachedAccess, GraphError> {
        if !self
            .access
            .as_ref()
            .is_some_and(|access| access.is_fresh(SystemTime::now()))
        {
            let tokens = oauth.refresh(&self.refresh).await?;
            let access = CachedAccess::new(tokens.access_token, tokens.expires_at)?;
            if let Some(refresh) = tokens.refresh_token {
                if !usable_token(&refresh) {
                    return Err(GraphError::TokenUnavailable);
                }
                self.refresh = refresh;
            }
            self.access = Some(access);
        }
        self.access.as_ref().ok_or(GraphError::TokenUnavailable)
    }
}

#[derive(Clone)]
struct PickerAccess<R> {
    oauth: R,
    tokens: Arc<tokio::sync::Mutex<Option<SharePointTokens>>>,
}

impl<R> PickerAccess<R> {
    async fn take_tokens(&self) -> Option<SharePointTokens> {
        self.tokens.lock().await.take()
    }
}

#[async_trait::async_trait]
impl<R: RefreshSession<Secret = SharePointSecret>> AccessTokenProvider for PickerAccess<R> {
    async fn access_token(&self) -> Result<String, GraphError> {
        let mut tokens = self.tokens.lock().await;
        let tokens = tokens.as_mut().ok_or(GraphError::TokenUnavailable)?;
        Ok(tokens.ensure_fresh(&self.oauth).await?.token.clone())
    }
}

/// A pre-connection session has no runtime or credential-store reference. Its tokens can
/// only be used for discovery or moved into the selected-library connection.
pub struct SharePointPickerSession {
    client_id: String,
    access: PickerAccess<SharePointOAuth>,
    graph: GraphClient,
}

impl std::fmt::Debug for SharePointPickerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharePointPickerSession([redacted])")
    }
}

impl SharePointPickerSession {
    pub(crate) fn new(
        client_id: String,
        oauth: SharePointOAuth,
        tokens: OAuthTokens,
    ) -> Result<Self, GraphError> {
        let access = PickerAccess {
            oauth,
            tokens: Arc::new(tokio::sync::Mutex::new(Some(SharePointTokens::new(
                tokens,
            )?))),
        };
        let graph = GraphClient::with_token_provider(access.clone(), GraphLimits::default())?;
        Ok(Self {
            client_id,
            access,
            graph,
        })
    }

    pub(crate) async fn discover(
        &self,
        discovery: &SharePointDiscovery,
        cursor: Option<&SharePointCursor>,
    ) -> Result<SharePointPage, GraphError> {
        let cursor = cursor.map(|cursor| cursor.0.as_str());
        match discovery {
            SharePointDiscovery::Sites(query) => {
                self.graph.search_sites(query, cursor).await.map(|page| {
                    SharePointPage::from_graph(page, |site| SharePointChoice {
                        id: site.id,
                        label: format!("{} — {}", site.name, site.web_url),
                    })
                })
            }
            SharePointDiscovery::Libraries(site_id) => self
                .graph
                .list_site_drives(site_id, cursor)
                .await
                .map(|page| {
                    SharePointPage::from_graph(page, |library| SharePointChoice {
                        id: library.id,
                        label: library.name,
                    })
                }),
        }
    }
}

#[derive(Clone, Debug)]
pub enum SharePointDiscovery {
    Sites(String),
    Libraries(String),
}

#[derive(Clone)]
pub struct SharePointCursor(String);

impl std::fmt::Debug for SharePointCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharePointCursor([redacted])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharePointChoice {
    pub id: String,
    pub label: String,
}

impl std::fmt::Display for SharePointChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SharePointPage {
    pub items: Vec<SharePointChoice>,
    pub next: Option<SharePointCursor>,
}

impl SharePointPage {
    fn from_graph<T>(page: GraphPage<T>, choice: impl Fn(T) -> SharePointChoice) -> Self {
        Self {
            items: page.items.into_iter().map(choice).collect(),
            next: page.next_link.map(SharePointCursor),
        }
    }
}

/// Root validation uses only the selected in-memory access token, never the credential store.
struct SharePointRootAccess(String);

#[async_trait::async_trait]
impl AccessTokenProvider for SharePointRootAccess {
    async fn access_token(&self) -> Result<String, GraphError> {
        Ok(self.0.clone())
    }
}

impl AppRuntime {
    pub(crate) async fn connect_sharepoint_account(
        self: &Arc<Self>,
        display_name: String,
        session: Arc<SharePointPickerSession>,
        site_id: String,
        library: SharePointChoice,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let tokens = session
            .access
            .take_tokens()
            .await
            .ok_or("SharePoint picker session already used")?;
        self.connect_sharepoint_with(
            display_name,
            session.client_id.clone(),
            (
                site_id,
                DocumentLibrary {
                    id: library.id,
                    name: library.label,
                },
            ),
            tokens,
            session.access.oauth.clone(),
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
        mut tokens: SharePointTokens,
        oauth: impl RefreshSession<Secret = SharePointSecret>,
        discover_root: impl AsyncFnOnce(&OneDriveAdapter) -> Result<StableId, String>,
    ) -> Result<Vec<CloudSidebarLocation>, String> {
        let access = tokens
            .ensure_fresh(&oauth)
            .await
            .map_err(|error| error.to_string())?;

        let backend_id = oauth_backend_id(SHAREPOINT_PREFIX)?;
        let root_stable_id = {
            let client = GraphClient::with_token_provider(
                SharePointRootAccess(access.token.clone()),
                GraphLimits::default(),
            )
            .map_err(|error| error.to_string())?;
            let validation_adapter =
                OneDriveAdapter::for_library(&client, backend_id.clone(), &library)
                    .map_err(|error| error.to_string())?;
            discover_root(&validation_adapter).await?
        };

        let provider =
            self.graph_token_provider(&backend_id, oauth, &self.sharepoint_secrets, tokens.access);
        let (adapter, revoker) = graph_adapter(&backend_id, provider, Some(&library))
            .map_err(|error| error.to_string())?;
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
                SharePointSecret::new(tokens.refresh),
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
