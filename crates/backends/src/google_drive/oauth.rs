//! Google Drive OAuth for public desktop clients. The caller opens the system browser with
//! [`PendingAuthorization::authorization_url`] (do not log it), then awaits
//! [`PendingAuthorization::complete`]. The caller also owns token storage and refresh scheduling.
//! Only the public client ID is sent; registrations that require a client secret are unsupported.

use crate::desktop_oauth::{DesktopOAuth, PendingCallback, RedirectHost, Tokens};
use reqwest::{Client, ClientBuilder, Url};
use std::{fmt, time::SystemTime};

pub use crate::desktop_oauth::{OAuthError, OAuthLimits};

const AUTHORIZATION_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Use [`DriveScope::File`] unless access to files not selected for Iris is needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DriveScope {
    #[default]
    File,
    FullDrive,
}

impl DriveScope {
    /// Returns the canonical URI for this scope.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "https://www.googleapis.com/auth/drive.file",
            Self::FullDrive => "https://www.googleapis.com/auth/drive",
        }
    }

    /// Accepts exactly one supported scope URI, without normalization.
    pub fn from_uri(uri: &str) -> Option<Self> {
        [Self::File, Self::FullDrive]
            .into_iter()
            .find(|scope| scope.accepts(uri))
    }

    fn accepts(self, scope: &str) -> bool {
        self.as_str() == scope
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_for("Google", f)
    }
}

impl std::error::Error for OAuthError {}

/// Contains secrets. Intentionally implements neither `Debug` nor serialization.
pub struct OAuthTokens {
    pub access_token: String,
    /// Google can omit this on authorization. Refresh keeps the supplied token unless rotated.
    pub refresh_token: Option<String>,
    pub expires_at: SystemTime,
    /// Effective scope; persist it alongside the refresh token.
    pub scope: DriveScope,
}

impl OAuthTokens {
    fn with_scope(tokens: Tokens, scope: DriveScope) -> Self {
        Self {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at: tokens.expires_at,
            scope,
        }
    }
}

#[derive(Clone)]
pub struct DriveOAuth {
    inner: DesktopOAuth,
}

impl DriveOAuth {
    /// Checks the client ID syntax; only Google can confirm its registration type.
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
        if !client_id
            .strip_suffix(".apps.googleusercontent.com")
            .is_some_and(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(OAuthError::InvalidClientId);
        }
        Ok(Self {
            inner: DesktopOAuth::build(client_id, limits, token_url, builder)?,
        })
    }

    /// Binds an IPv4 loopback port before composing the authorization URL.
    pub async fn begin(&self, scope: DriveScope) -> Result<PendingAuthorization, OAuthError> {
        let callback = self
            .inner
            .begin(
                AUTHORIZATION_URL,
                RedirectHost::LoopbackIp,
                scope.as_str(),
                &[
                    ("access_type", "offline"),
                    // Google may omit refresh tokens on later authorizations without explicit consent.
                    ("prompt", "consent"),
                ],
            )
            .await?;
        Ok(PendingAuthorization {
            oauth: self.clone(),
            callback,
            scope,
        })
    }

    /// Exchanges a refresh token without sending a client secret or opening a browser.
    /// `original_scope` must be the scope stored with the refresh token.
    pub async fn refresh(
        &self,
        refresh_token: &str,
        original_scope: DriveScope,
    ) -> Result<OAuthTokens, OAuthError> {
        let tokens = self
            .inner
            .refresh(refresh_token, None, |returned| {
                original_scope.accepts(returned)
            })
            .await?;
        Ok(OAuthTokens::with_scope(tokens, original_scope))
    }
}

/// A single-use authorization attempt. Dropping it closes the loopback port.
pub struct PendingAuthorization {
    oauth: DriveOAuth,
    callback: PendingCallback,
    scope: DriveScope,
}

impl PendingAuthorization {
    /// URL for the system browser. It contains the state value and must not be logged.
    pub fn authorization_url(&self) -> &Url {
        &self.callback.url
    }

    /// Waits for a valid loopback callback under a total deadline, then exchanges the code.
    pub async fn complete(self) -> Result<OAuthTokens, OAuthError> {
        let scope = self.scope;
        let tokens = self
            .oauth
            .inner
            .complete(self.callback, None, |returned| scope.accepts(returned))
            .await?;
        Ok(OAuthTokens::with_scope(tokens, scope))
    }
}

#[cfg(test)]
mod tests;
