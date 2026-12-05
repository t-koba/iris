//! OneDrive OAuth for public desktop clients, with personal and work or school accounts via
//! Microsoft's `common` authority. Use your Microsoft Entra application (client) ID and register
//! `http://localhost` under **Mobile and desktop applications**. Microsoft ignores the loopback
//! redirect port when matching that registration. Iris binds only to IPv4 loopback.
//!
//! Open [`PendingAuthorization::authorization_url`] in the system browser, then await
//! [`PendingAuthorization::complete`]. The caller owns token storage and refresh scheduling.
//! No client secret is accepted or sent.

use crate::desktop_oauth::{DesktopOAuth, PendingCallback, RedirectHost};
use reqwest::{Client, ClientBuilder, Url};
use std::fmt;

pub use crate::desktop_oauth::{OAuthError as OAuthErrorKind, OAuthLimits, Tokens as OAuthTokens};

const AUTHORIZATION_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const SCOPES: &str = "Files.ReadWrite offline_access";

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
        Self::build(
            client_id,
            limits,
            TOKEN_URL,
            Client::builder().https_only(true),
        )
    }

    fn build(
        client_id: &str,
        limits: OAuthLimits,
        token_url: &str,
        builder: ClientBuilder,
    ) -> Result<Self, OAuthError> {
        let bytes = client_id.as_bytes();
        if bytes.len() != 36
            || !bytes.iter().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
        {
            return Err(OAuthErrorKind::InvalidClientId.into());
        }
        Ok(Self {
            inner: DesktopOAuth::build(client_id, limits, token_url, builder)?,
        })
    }

    /// Binds a random IPv4 loopback port and requests delegated file access and offline access.
    pub async fn begin(&self) -> Result<PendingAuthorization, OAuthError> {
        let callback = self
            .inner
            .begin(
                AUTHORIZATION_URL,
                RedirectHost::Localhost,
                SCOPES,
                &[("response_mode", "query")],
            )
            .await?;
        Ok(PendingAuthorization {
            oauth: self.clone(),
            callback,
        })
    }

    /// Exchanges a refresh token without sending a client secret or opening a browser.
    /// Use the returned refresh token for the next refresh; it may have rotated.
    pub async fn refresh(&self, refresh_token: &str) -> Result<OAuthTokens, OAuthError> {
        Ok(self
            .inner
            .refresh(refresh_token, Some(SCOPES), accepts_scope)
            .await?)
    }
}

/// A single-use authorization attempt. Dropping it closes the loopback port.
pub struct PendingAuthorization {
    oauth: OneDriveOAuth,
    callback: PendingCallback,
}

impl PendingAuthorization {
    /// URL for the system browser. It contains the state value and must not be logged.
    pub fn authorization_url(&self) -> &Url {
        &self.callback.url
    }

    /// Waits for a valid loopback callback under a total deadline, then exchanges the code.
    pub async fn complete(self) -> Result<OAuthTokens, OAuthError> {
        Ok(self
            .oauth
            .inner
            .complete(self.callback, Some(SCOPES), accepts_scope)
            .await?)
    }
}

// The access token must carry Files.ReadWrite and no other resource permissions.
// The token response can qualify the permission with the Graph resource URI. It need
// not list offline_access, which controls issuing a refresh token, not Graph access.
fn accepts_scope(scope: &str) -> bool {
    let (mut files, mut offline) = (false, false);
    for word in scope.split(' ') {
        let seen = match word {
            "Files.ReadWrite" | "https://graph.microsoft.com/Files.ReadWrite" => &mut files,
            "offline_access" => &mut offline,
            _ => return false,
        };
        if std::mem::replace(seen, true) {
            return false;
        }
    }
    files
}

#[cfg(test)]
mod tests;
