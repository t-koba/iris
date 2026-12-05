//! Microsoft OAuth for public desktop clients: [`OneDriveOAuth`] supports personal and work or
//! school accounts via `common`, while [`SharePointOAuth`] uses `organizations` for work or school
//! accounts. Use your Microsoft Entra application (client) ID and register `http://localhost` under
//! **Mobile and desktop applications**. Microsoft ignores the loopback redirect port when matching
//! that registration. Iris binds only to IPv4 loopback.
//!
//! Open [`PendingAuthorization::authorization_url`] in the system browser, then await
//! [`PendingAuthorization::complete`]. The caller owns token storage and refresh scheduling.
//! No client secret is accepted or sent.

use crate::desktop_oauth::{DesktopOAuth, PendingCallback, RedirectHost};
use reqwest::{Client, ClientBuilder, Url};
use std::collections::HashSet;
use std::fmt;

pub use crate::desktop_oauth::{OAuthError as OAuthErrorKind, OAuthLimits, Tokens as OAuthTokens};

/// A sanitized failure with no callback data, transport source, or provider response body.
#[derive(Debug, PartialEq, Eq)]
pub struct OAuthError(OAuthErrorKind);

impl OAuthError {
    /// Classifies the failure without exposing provider data.
    pub fn kind(&self) -> &OAuthErrorKind {
        &self.0
    }
}

impl From<OAuthErrorKind> for OAuthError {
    fn from(kind: OAuthErrorKind) -> Self {
        Self(kind)
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt_for("Microsoft", f)
    }
}

impl std::error::Error for OAuthError {}

/// Public desktop OAuth client for OneDrive file access.
#[derive(Clone)]
pub struct OneDriveOAuth {
    inner: DesktopOAuth,
}

impl OneDriveOAuth {
    /// Checks the application ID syntax; only Microsoft can confirm its registration type.
    pub fn new(client_id: &str) -> Result<Self, OAuthError> {
        Self::with_limits(client_id, OAuthLimits::default())
    }

    pub fn with_limits(client_id: &str, limits: OAuthLimits) -> Result<Self, OAuthError> {
        ONEDRIVE
            .client(client_id, limits)
            .map(|inner| Self { inner })
    }

    /// Binds a random IPv4 loopback port and requests delegated file access and offline access.
    pub async fn begin(&self) -> Result<PendingAuthorization, OAuthError> {
        ONEDRIVE.begin(&self.inner).await
    }

    /// Exchanges a refresh token without sending a client secret or opening a browser.
    /// Use the returned refresh token for the next refresh; it may have rotated.
    pub async fn refresh(&self, refresh_token: &str) -> Result<OAuthTokens, OAuthError> {
        ONEDRIVE.refresh(&self.inner, refresh_token).await
    }
}

/// Public desktop OAuth client for delegated SharePoint site and file access.
///
/// Both code exchange and refresh require an explicit `scope` response containing each
/// requested Graph permission once. Microsoft may include other previously granted Graph
/// permissions. The response may omit `offline_access`.
#[derive(Clone)]
pub struct SharePointOAuth {
    inner: DesktopOAuth,
}

impl SharePointOAuth {
    /// Checks the application ID syntax; only Microsoft can confirm its registration type.
    pub fn new(client_id: &str) -> Result<Self, OAuthError> {
        Self::with_limits(client_id, OAuthLimits::default())
    }

    pub fn with_limits(client_id: &str, limits: OAuthLimits) -> Result<Self, OAuthError> {
        SHAREPOINT
            .client(client_id, limits)
            .map(|inner| Self { inner })
    }

    /// Binds a random IPv4 loopback port and requests `Sites.Read.All`, `Files.ReadWrite`,
    /// and `offline_access`.
    pub async fn begin(&self) -> Result<PendingAuthorization, OAuthError> {
        SHAREPOINT.begin(&self.inner).await
    }

    /// Exchanges a refresh token without sending a client secret or opening a browser.
    /// Use the returned refresh token for the next refresh; it may have rotated.
    pub async fn refresh(&self, refresh_token: &str) -> Result<OAuthTokens, OAuthError> {
        SHAREPOINT.refresh(&self.inner, refresh_token).await
    }
}

/// A single-use authorization attempt for the client that started it.
/// Dropping it closes the loopback port.
pub struct PendingAuthorization {
    oauth: DesktopOAuth,
    callback: PendingCallback,
    profile: &'static Profile,
}

impl PendingAuthorization {
    /// URL for the system browser. It contains the state value and must not be logged.
    pub fn authorization_url(&self) -> &Url {
        &self.callback.url
    }

    /// Waits for a valid loopback callback under a total deadline, then exchanges the code.
    pub async fn complete(self) -> Result<OAuthTokens, OAuthError> {
        let mut scope = ScopeCheck::new(self.profile);
        let tokens = self
            .oauth
            .complete(self.callback, Some(self.profile.scopes), |returned| {
                scope.accepts(returned)
            })
            .await?;
        scope.finish(tokens)
    }
}

struct Profile {
    authorization_url: &'static str,
    token_url: &'static str,
    scopes: &'static str,
    scope_policy: ScopePolicy,
}

enum ScopePolicy {
    GraphSupersetIfPresent,
    ExplicitGraphSuperset,
}

const ONEDRIVE: Profile = Profile {
    authorization_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
    token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
    scopes: "Files.ReadWrite offline_access",
    scope_policy: ScopePolicy::GraphSupersetIfPresent,
};

const SHAREPOINT: Profile = Profile {
    authorization_url: "https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize",
    token_url: "https://login.microsoftonline.com/organizations/oauth2/v2.0/token",
    scopes: "Sites.Read.All Files.ReadWrite offline_access",
    scope_policy: ScopePolicy::ExplicitGraphSuperset,
};

impl Profile {
    fn client(&self, client_id: &str, limits: OAuthLimits) -> Result<DesktopOAuth, OAuthError> {
        build_client(
            client_id,
            limits,
            self.token_url,
            Client::builder().https_only(true),
        )
    }

    async fn begin(
        &'static self,
        oauth: &DesktopOAuth,
    ) -> Result<PendingAuthorization, OAuthError> {
        let callback = oauth
            .begin(
                self.authorization_url,
                RedirectHost::Localhost,
                self.scopes,
                &[("response_mode", "query")],
            )
            .await?;
        Ok(PendingAuthorization {
            oauth: oauth.clone(),
            callback,
            profile: self,
        })
    }

    async fn refresh(
        &self,
        oauth: &DesktopOAuth,
        refresh_token: &str,
    ) -> Result<OAuthTokens, OAuthError> {
        let mut scope = ScopeCheck::new(self);
        let tokens = oauth
            .refresh(refresh_token, Some(self.scopes), |returned| {
                scope.accepts(returned)
            })
            .await?;
        scope.finish(tokens)
    }
}

fn build_client(
    client_id: &str,
    limits: OAuthLimits,
    token_url: &str,
    builder: ClientBuilder,
) -> Result<DesktopOAuth, OAuthError> {
    let bytes = client_id.as_bytes();
    if bytes.len() != 36
        || !bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return Err(OAuthErrorKind::InvalidClientId.into());
    }
    Ok(DesktopOAuth::build(client_id, limits, token_url, builder)?)
}

const GRAPH_SCOPE_PREFIX: &str = "https://graph.microsoft.com/";

// The shared decoder calls the validator only when `scope` is present. Both profiles accept
// syntactically valid Graph permission supersets; SharePoint requires an explicit scope response.
struct ScopeCheck<'a> {
    profile: &'a Profile,
    saw_scope: bool,
}

impl<'a> ScopeCheck<'a> {
    fn new(profile: &'a Profile) -> Self {
        Self {
            profile,
            saw_scope: false,
        }
    }

    fn accepts(&mut self, scope: &str) -> bool {
        self.saw_scope = true;
        let words = scope.split(' ').collect::<Vec<_>>();
        if words.iter().any(|word| word.is_empty())
            || words.iter().copied().collect::<HashSet<_>>().len() != words.len()
        {
            return false;
        }

        for requested in self.profile.scopes.split(' ') {
            // Graph permissions may be resource-qualified. offline_access is not a Graph
            // permission and may be absent even when the provider returns a refresh token.
            let offline = requested == "offline_access";
            match words
                .iter()
                .filter(|word| {
                    **word == requested
                        || (!offline && word.strip_prefix(GRAPH_SCOPE_PREFIX) == Some(requested))
                })
                .count()
            {
                1 => (),
                0 if offline => (),
                _ => return false,
            }
        }
        words.iter().all(|word| is_graph_scope(word))
    }

    fn finish(self, tokens: OAuthTokens) -> Result<OAuthTokens, OAuthError> {
        if matches!(
            self.profile.scope_policy,
            ScopePolicy::ExplicitGraphSuperset
        ) && !self.saw_scope
        {
            return Err(OAuthErrorKind::ScopeMismatch.into());
        }
        Ok(tokens)
    }
}

fn is_graph_scope(word: &str) -> bool {
    let name = word.strip_prefix(GRAPH_SCOPE_PREFIX).unwrap_or(word);
    if name == "offline_access" {
        return word == name;
    }
    // Unqualified permissions default to Graph. Accept permission names, not resource URIs
    // or paths (including after a Graph prefix).
    name.split('.').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

#[cfg(test)]
mod tests;
