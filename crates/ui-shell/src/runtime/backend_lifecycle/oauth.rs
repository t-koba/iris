//! Shared OAuth refresh, rotation, and request-admission lifetime for cloud accounts.

use super::*;
use iris_backends::one_drive::{
    oauth::{OAuthErrorKind, OAuthTokens},
    AccessTokenProvider, GraphError,
};
use reqwest::StatusCode;

const ACCESS_TOKEN_REFRESH_SKEW: StdDuration = StdDuration::from_secs(30);

pub(in crate::runtime) trait OAuthSecretStore<S>: Send + Sync {
    fn load(&self, id: &str) -> Result<S, CredentialError>;
    fn save(&self, id: &str, secret: S) -> Result<(), CredentialError>;
    fn delete(&self, id: &str) -> Result<(), CredentialError>;
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TokenError {
    Client,
    InvalidToken,
    Unavailable,
    Timeout,
    Transport,
    Status(StatusCode),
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

pub(super) fn oauth_error(error: &OAuthErrorKind) -> TokenError {
    match error {
        OAuthErrorKind::InvalidClientId | OAuthErrorKind::Configuration => TokenError::Client,
        OAuthErrorKind::TokenTimeout => TokenError::Timeout,
        OAuthErrorKind::TokenTransport => TokenError::Transport,
        OAuthErrorKind::TokenStatus(status)
            if status.is_server_error()
                || matches!(
                    *status,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                ) =>
        {
            TokenError::Status(*status)
        }
        _ => TokenError::Unavailable,
    }
}

pub(super) fn usable_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(super) struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: SystemTime,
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

pub(super) trait RefreshSession: Send + Sync + 'static {
    type Secret: Send;

    /// Extract a token only if any stored grant matches the configured grant.
    fn unpack(&self, secret: Self::Secret) -> Option<String>;
    fn secret(&self, refresh_token: String) -> Self::Secret;
    fn refresh(
        &self,
        refresh_token: &str,
    ) -> impl Future<Output = Result<RefreshedTokens, TokenError>> + Send;
}

pub(super) struct CachedAccess {
    pub token: String,
    pub(super) refresh_at: SystemTime,
}

impl CachedAccess {
    pub(super) fn new(token: String, expires_at: SystemTime) -> Result<Self, TokenError> {
        Self::new_at(token, expires_at, SystemTime::now())
    }

    pub(super) fn new_at(
        token: String,
        expires_at: SystemTime,
        now: SystemTime,
    ) -> Result<Self, TokenError> {
        if expires_at <= now || !usable_token(&token) {
            return Err(TokenError::InvalidToken);
        }
        let lifetime = expires_at
            .duration_since(now)
            .map_err(|_| TokenError::InvalidToken)?;
        // Leave time for the next API request without rejecting short-lived tokens.
        let skew = ACCESS_TOKEN_REFRESH_SKEW.min(lifetime / 2);
        Ok(Self {
            token,
            refresh_at: expires_at - skew,
        })
    }

    pub(super) fn is_fresh(&self, now: SystemTime) -> bool {
        now < self.refresh_at
    }
}

pub(super) struct PendingTokens {
    pub(super) access: Option<CachedAccess>,
    pub(super) refresh: String,
}

impl PendingTokens {
    pub(super) fn new(tokens: impl Into<RefreshedTokens>) -> Result<Self, TokenError> {
        let tokens = tokens.into();
        let refresh = tokens
            .refresh_token
            .filter(|token| usable_token(token))
            .ok_or(TokenError::Unavailable)?;
        let now = SystemTime::now();
        let access = (tokens.expires_at > now)
            .then(|| CachedAccess::new_at(tokens.access_token, tokens.expires_at, now))
            .transpose()?;
        Ok(Self { access, refresh })
    }

    pub(super) async fn ensure_fresh(
        &mut self,
        oauth: &impl RefreshSession,
    ) -> Result<&CachedAccess, TokenError> {
        if !self
            .access
            .as_ref()
            .is_some_and(|access| access.is_fresh(SystemTime::now()))
        {
            let tokens = oauth.refresh(&self.refresh).await?;
            let access = CachedAccess::new(tokens.access_token, tokens.expires_at)?;
            if let Some(refresh) = tokens.refresh_token {
                if !usable_token(&refresh) {
                    return Err(TokenError::Unavailable);
                }
                self.refresh = refresh;
            }
            self.access = Some(access);
        }
        self.access.as_ref().ok_or(TokenError::Unavailable)
    }
}

/// Supplies access during discovery or validation without touching a credential store.
#[derive(Clone)]
pub(super) struct PendingAccess<R> {
    oauth: R,
    pub(super) tokens: Arc<tokio::sync::Mutex<Option<PendingTokens>>>,
}

impl<R> PendingAccess<R> {
    pub(super) fn new(oauth: R, tokens: PendingTokens) -> Self {
        Self {
            oauth,
            tokens: Arc::new(tokio::sync::Mutex::new(Some(tokens))),
        }
    }

    pub(super) fn oauth(&self) -> R
    where
        R: Clone,
    {
        self.oauth.clone()
    }

    pub(super) async fn take_tokens(&self) -> Option<PendingTokens> {
        self.tokens.lock().await.take()
    }
}

impl<R: RefreshSession> PendingAccess<R> {
    pub(super) async fn token(&self) -> Result<String, TokenError> {
        let mut tokens = self.tokens.lock().await;
        let tokens = tokens.as_mut().ok_or(TokenError::Unavailable)?;
        Ok(tokens.ensure_fresh(&self.oauth).await?.token.clone())
    }
}

#[async_trait::async_trait]
impl<R: RefreshSession> AccessTokenProvider for PendingAccess<R> {
    async fn access_token(&self) -> Result<String, GraphError> {
        self.token().await.map_err(Into::into)
    }
}

pub(super) struct TokenProvider<R: RefreshSession>(pub(super) Arc<TokenState<R>>);

pub(super) struct TokenState<R: RefreshSession> {
    pub(super) session: R,
    store: Arc<dyn OAuthSecretStore<R::Secret>>,
    accounts_path: Option<PathBuf>,
    backend_id: String,
    pub(super) validity: Arc<Mutex<TokenValidity>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

pub(super) struct TokenValidity {
    revoked: bool,
    pub(super) access: Option<CachedAccess>,
}

#[derive(Clone)]
pub(in crate::runtime) struct TokenRevoker(Arc<Mutex<TokenValidity>>);

impl TokenRevoker {
    pub(super) fn revoke(&self) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        state.revoked = true;
        state.access = None;
    }

    pub(super) fn same_provider(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<R: RefreshSession> Clone for TokenProvider<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R: RefreshSession> TokenProvider<R> {
    pub(super) fn new(
        session: R,
        store: Arc<dyn OAuthSecretStore<R::Secret>>,
        accounts_path: Option<PathBuf>,
        backend_id: String,
        access: Option<CachedAccess>,
    ) -> Self {
        Self(Arc::new(TokenState {
            session,
            store,
            accounts_path,
            backend_id,
            validity: Arc::new(Mutex::new(TokenValidity {
                revoked: false,
                access,
            })),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        }))
    }

    pub(super) fn revoker(&self) -> TokenRevoker {
        TokenRevoker(Arc::clone(&self.0.validity))
    }

    pub(super) fn ensure_active(&self) -> Result<(), TokenError> {
        self.validity().ensure_active()
    }

    fn validity(&self) -> std::sync::MutexGuard<'_, TokenValidity> {
        self.0
            .validity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn load_refresh_token(&self) -> Result<String, TokenError> {
        let secret = self
            .0
            .store
            .load(&self.0.backend_id)
            .map_err(|_| TokenError::Unavailable)?;
        self.0
            .session
            .unpack(secret)
            .filter(|token| usable_token(token))
            .ok_or(TokenError::Unavailable)
    }

    pub(super) async fn has_usable_refresh_token(&self) -> bool {
        let provider = self.clone();
        tokio::task::spawn_blocking(move || provider.load_refresh_token().is_ok())
            .await
            .unwrap_or(false)
    }

    async fn refresh(&self) -> Result<CachedAccess, TokenError> {
        self.ensure_active()?;
        let provider = self.clone();
        let refresh_token = tokio::task::spawn_blocking(move || provider.load_refresh_token())
            .await
            .map_err(|_| TokenError::Unavailable)??;
        self.ensure_active()?;
        let tokens = self.0.session.refresh(&refresh_token).await?;
        self.ensure_active()?;
        if let Some(rotated) = tokens.refresh_token.filter(|token| *token != refresh_token) {
            if !usable_token(&rotated) {
                return Err(TokenError::Unavailable);
            }
            let provider = self.clone();
            tokio::task::spawn_blocking(move || {
                // Use the connect/disconnect writer lock. Do not resurrect a deleted credential
                // or overwrite a refresh token that another account writer has replaced.
                let lock = open_cloud_accounts_lock(
                    provider
                        .0
                        .accounts_path
                        .as_deref()
                        .ok_or(TokenError::Unavailable)?,
                )
                .map_err(|_| TokenError::Unavailable)?;
                lock.lock().map_err(|_| TokenError::Unavailable)?;
                provider.ensure_active()?;
                if provider.load_refresh_token()? != refresh_token {
                    return Err(TokenError::Unavailable);
                }
                provider.ensure_active()?;
                provider
                    .0
                    .store
                    .save(&provider.0.backend_id, provider.0.session.secret(rotated))
                    .map_err(|_| TokenError::Unavailable)
            })
            .await
            .map_err(|_| TokenError::Unavailable)??;
        }
        CachedAccess::new(tokens.access_token, tokens.expires_at)
    }

    pub(super) async fn token(&self) -> Result<String, TokenError> {
        if let Some(token) = self.validity().cached_token()? {
            return Ok(token);
        }
        let guard = Arc::clone(&self.0.refresh_lock).lock_owned().await;
        if let Some(token) = self.validity().cached_token()? {
            return Ok(token);
        }
        let provider = self.clone();
        // Complete rotation even if the initiating Graph or Drive request is cancelled.
        tokio::spawn(async move {
            let _guard = guard;
            let access = provider.refresh().await?;
            let mut state = provider.validity();
            state.ensure_active()?;
            let token = access.token.clone();
            state.access = Some(access);
            Ok(token)
        })
        .await
        .map_err(|_| TokenError::Unavailable)?
    }
}

impl TokenValidity {
    fn ensure_active(&self) -> Result<(), TokenError> {
        if self.revoked {
            Err(TokenError::Unavailable)
        } else {
            Ok(())
        }
    }

    fn cached_token(&mut self) -> Result<Option<String>, TokenError> {
        self.ensure_active()?;
        if let Some(access) = self
            .access
            .as_ref()
            .filter(|access| access.is_fresh(SystemTime::now()))
        {
            return Ok(Some(access.token.clone()));
        }
        self.access = None;
        Ok(None)
    }
}

pub(super) fn oauth_backend_id(prefix: &str) -> Result<BackendId, String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| "could not generate a cloud account ID")?;
    Ok(BackendId(format!(
        "{prefix}{:032x}",
        u128::from_be_bytes(id)
    )))
}

impl AppRuntime {
    /// Called with the account writer lock held; publish only after saving the secret.
    pub(super) fn persist_oauth_account<S>(
        &self,
        config: CloudAccountConfig,
        store: &dyn OAuthSecretStore<S>,
        secret: S,
        provider: &str,
    ) -> Result<(), String> {
        let mut configs = self
            .load_cloud_accounts()
            .map_err(|_| "could not read cloud account configuration")?;
        let id = cloud_account_backend_id(&config).to_owned();
        if configs
            .iter()
            .any(|config| cloud_account_backend_id(config) == id)
        {
            return Err(format!("{provider} account ID is already in use"));
        }
        configs.push(config);
        let pending = self
            .stage_cloud_accounts(&configs)
            .map_err(|_| "could not stage cloud account configuration")?;
        let result = store
            .save(&id, secret)
            .map_err(|_| format!("could not save the {provider} secret"))
            .and_then(|()| {
                self.publish_cloud_accounts(pending)
                    .map_err(|_| "could not publish cloud account configuration".into())
            });
        if result.is_err() && store.delete(&id).is_err() {
            return result
                .map_err(|error| format!("{error}; could not delete the {provider} secret"));
        }
        result
    }
}
