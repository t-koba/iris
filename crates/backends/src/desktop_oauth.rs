//! Shared authorization-code transport for public desktop OAuth clients.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{redirect::Policy, Client, ClientBuilder, StatusCode, Url};
use ring::{
    digest::{digest, SHA256},
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use std::{
    fmt, io,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, SystemTime},
};
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{timeout, Instant},
};

#[derive(Clone, Copy)]
pub struct OAuthLimits {
    /// Time to accept and handle the callback, starting at `complete` (default 5 minutes).
    pub callback_timeout: Duration,
    /// Maximum HTTP request head size for the callback (default 16 KiB).
    pub max_callback_bytes: usize,
    /// Token endpoint connection budget (default 10 seconds).
    pub connect_timeout: Duration,
    /// Token endpoint read idle budget (default 15 seconds).
    pub read_timeout: Duration,
    /// Overall token request budget, including reading the body (default 30 seconds).
    pub request_timeout: Duration,
    /// Maximum buffered token response body size (default 64 KiB).
    pub max_token_bytes: usize,
}

impl Default for OAuthLimits {
    fn default() -> Self {
        Self {
            callback_timeout: Duration::from_secs(300),
            max_callback_bytes: 16 * 1024,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(30),
            max_token_bytes: 64 * 1024,
        }
    }
}

/// Errors contain no callback data, underlying I/O errors or token response bodies.
#[derive(Debug, PartialEq, Eq)]
pub enum OAuthError {
    InvalidClientId,
    Configuration,
    Randomness,
    Loopback,
    CallbackTimeout,
    InvalidCallback,
    AuthorizationRejected,
    InvalidRefreshToken,
    TokenTimeout,
    TokenTransport,
    TokenStatus(StatusCode),
    TokenBodyTooLarge,
    InvalidTokenResponse,
    ScopeMismatch,
}

impl OAuthError {
    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::TokenTimeout
        } else {
            Self::TokenTransport
        }
    }

    pub(crate) fn fmt_for(&self, provider: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidClientId => return write!(f, "invalid {provider} OAuth client ID"),
            Self::Configuration => {
                return write!(f, "could not configure the {provider} OAuth client")
            }
            Self::Randomness => {
                return write!(f, "could not generate {provider} OAuth credentials")
            }
            Self::Loopback => "loopback I/O failed",
            Self::CallbackTimeout => "loopback callback timed out",
            Self::InvalidCallback => {
                return write!(f, "invalid {provider} OAuth loopback callback")
            }
            Self::AuthorizationRejected => "authorization was rejected",
            Self::InvalidRefreshToken => {
                return write!(f, "invalid {provider} OAuth refresh token")
            }
            Self::TokenTimeout => "token request timed out",
            Self::TokenTransport => "token transport failed",
            Self::TokenStatus(status) => {
                return write!(
                    f,
                    "{provider} OAuth token endpoint returned HTTP {}",
                    status.as_u16()
                );
            }
            Self::TokenBodyTooLarge => "token response exceeded the size limit",
            Self::InvalidTokenResponse => {
                return write!(f, "invalid {provider} OAuth token response")
            }
            Self::ScopeMismatch => "token scope did not match the expected scope",
        };
        write!(f, "{provider} OAuth {message}")
    }
}

/// Contains secrets. Intentionally implements neither `Debug` nor serialization.
pub struct Tokens {
    pub access_token: String,
    /// Refresh retains the supplied token unless the provider returns a replacement.
    pub refresh_token: Option<String>,
    pub expires_at: SystemTime,
}

pub(crate) enum RedirectHost {
    LoopbackIp,
    Localhost,
}

#[derive(Clone)]
pub(crate) struct DesktopOAuth {
    http: Client,
    pub(crate) token_url: Url,
    client_id: String,
    pub(crate) limits: OAuthLimits,
}

impl DesktopOAuth {
    pub(crate) fn build(
        client_id: &str,
        limits: OAuthLimits,
        token_url: &str,
        builder: ClientBuilder,
    ) -> Result<Self, OAuthError> {
        let now = Instant::now();
        if limits.max_callback_bytes == 0
            || limits.max_token_bytes == 0
            || [
                limits.callback_timeout,
                limits.connect_timeout,
                limits.read_timeout,
                limits.request_timeout,
            ]
            .into_iter()
            .any(|d| d.is_zero() || now.checked_add(d).is_none())
        {
            return Err(OAuthError::Configuration);
        }
        crate::ensure_tls_crypto_provider();
        let http = builder
            .redirect(Policy::none())
            .connect_timeout(limits.connect_timeout)
            .read_timeout(limits.read_timeout)
            .timeout(limits.request_timeout);
        Ok(Self {
            http: http.build().map_err(|_| OAuthError::Configuration)?,
            token_url: Url::parse(token_url).map_err(|_| OAuthError::Configuration)?,
            client_id: client_id.to_owned(),
            limits,
        })
    }

    /// Binds an IPv4 loopback port before composing the authorization URL.
    pub(crate) async fn begin(
        &self,
        authorization_url: &str,
        redirect_host: RedirectHost,
        scope: &str,
        extra: &[(&str, &str)],
    ) -> Result<PendingCallback, OAuthError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| OAuthError::Loopback)?;
        let address = listener.local_addr().map_err(|_| OAuthError::Loopback)?;
        let host = match redirect_host {
            RedirectHost::LoopbackIp => "127.0.0.1",
            RedirectHost::Localhost => "localhost",
        };
        let redirect_uri = format!("http://{host}:{}/", address.port());
        let rng = SystemRandom::new();
        let state = random_value(&rng)?;
        let verifier = random_value(&rng)?;
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref());
        let mut url = Url::parse(authorization_url).map_err(|_| OAuthError::Configuration)?;
        url.query_pairs_mut()
            .extend_pairs([
                ("client_id", self.client_id.as_str()),
                ("response_type", "code"),
                ("redirect_uri", &redirect_uri),
                ("scope", scope),
                ("state", &state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
            ])
            .extend_pairs(extra.iter().copied());
        Ok(PendingCallback {
            listener: CallbackListener::new(listener),
            url,
            redirect_uri,
            state,
            verifier,
        })
    }

    pub(crate) async fn refresh(
        &self,
        refresh_token: &str,
        scope: Option<&str>,
        accepts_scope: impl FnOnce(&str) -> bool,
    ) -> Result<Tokens, OAuthError> {
        if !visible_ascii(refresh_token) {
            return Err(OAuthError::InvalidRefreshToken);
        }
        let mut tokens = self
            .exchange(
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                ],
                scope,
                accepts_scope,
            )
            .await?;
        tokens
            .refresh_token
            .get_or_insert_with(|| refresh_token.to_owned());
        Ok(tokens)
    }

    async fn exchange(
        &self,
        fields: &[(&str, &str)],
        scope: Option<&str>,
        accepts_scope: impl FnOnce(&str) -> bool,
    ) -> Result<Tokens, OAuthError> {
        let form: Vec<_> = std::iter::once(("client_id", self.client_id.as_str()))
            .chain(fields.iter().copied())
            .chain(scope.map(|value| ("scope", value)))
            .collect();
        let mut response = self
            .http
            .post(self.token_url.clone())
            .form(&form)
            .send()
            .await
            .map_err(OAuthError::transport)?;
        if !response.status().is_success() {
            return Err(OAuthError::TokenStatus(response.status()));
        }
        let max = self.limits.max_token_bytes;
        if response.content_length().is_some_and(|n| n > max as u64) {
            return Err(OAuthError::TokenBodyTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(OAuthError::transport)? {
            if chunk.len() > max - body.len() {
                return Err(OAuthError::TokenBodyTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        decode_tokens(&body, accepts_scope)
    }

    /// Waits for a valid loopback callback under a total deadline, then exchanges the code.
    pub(crate) async fn complete(
        &self,
        pending: PendingCallback,
        scope: Option<&str>,
        accepts_scope: impl FnOnce(&str) -> bool,
    ) -> Result<Tokens, OAuthError> {
        let PendingCallback {
            listener,
            redirect_uri,
            state,
            verifier,
            ..
        } = pending;
        let code = timeout(
            self.limits.callback_timeout,
            receive_callback(listener, &state, self.limits.max_callback_bytes),
        )
        .await
        .map_err(|_| OAuthError::CallbackTimeout)??;
        self.exchange(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &redirect_uri),
                ("code_verifier", &verifier),
            ],
            scope,
            accepts_scope,
        )
        .await
    }
}

/// A single-use authorization attempt. Dropping it closes the loopback port.
pub(crate) struct PendingCallback {
    pub(crate) listener: CallbackListener,
    pub(crate) url: Url,
    pub(crate) redirect_uri: String,
    pub(crate) state: String,
    pub(crate) verifier: String,
}

// Keep the bound socket under one owner so cancellation tests can observe it closing.
pub(crate) struct CallbackListener {
    listener: Option<TcpListener>,
    #[cfg(test)]
    pub(crate) start_probe: Option<oneshot::Sender<()>>,
    #[cfg(test)]
    pub(crate) drop_probe: Option<oneshot::Sender<()>>,
}

impl CallbackListener {
    fn new(listener: TcpListener) -> Self {
        Self {
            listener: Some(listener),
            #[cfg(test)]
            start_probe: None,
            #[cfg(test)]
            drop_probe: None,
        }
    }

    fn inner(&self) -> io::Result<&TcpListener> {
        self.listener
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "callback listener closed"))
    }

    #[cfg(test)]
    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner()?.local_addr()
    }

    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        #[cfg(test)]
        if let Some(start_probe) = self.start_probe.take() {
            let _ = start_probe.send(());
        }
        self.inner()?.accept().await
    }
}

impl Drop for CallbackListener {
    fn drop(&mut self) {
        drop(self.listener.take());
        #[cfg(test)]
        if let Some(drop_probe) = self.drop_probe.take() {
            let _ = drop_probe.send(());
        }
    }
}

fn random_value(rng: &SystemRandom) -> Result<String, OAuthError> {
    // 256 bits encode to 43 base64url characters, the RFC 7636 minimum verifier length.
    let mut bytes = [0; 32];
    rng.fill(&mut bytes).map_err(|_| OAuthError::Randomness)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

async fn receive_callback(
    mut listener: CallbackListener,
    state: &str,
    max_bytes: usize,
) -> Result<String, OAuthError> {
    loop {
        let (mut socket, _) = listener.accept().await.map_err(|_| OAuthError::Loopback)?;
        let code = read_callback_code(&mut socket, state, max_bytes).await;
        let (status, body) = if code.is_ok() {
            ("200 OK", "Authorization received. You may close this tab.")
        } else {
            (
                "400 Bad Request",
                "Authorization failed. Return to Iris to retry.",
            )
        };
        // This static response never reflects the request and includes no subresources or redirects.
        let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let _ = socket.write_all(reply.as_bytes()).await;
        match code {
            Err(OAuthError::InvalidCallback) => continue,
            result => return result,
        }
    }
}

// Read only one bounded HTTP head. This single-use server does not interpret headers or bodies.
async fn read_callback_code(
    socket: &mut TcpStream,
    state: &str,
    max_bytes: usize,
) -> Result<String, OAuthError> {
    let mut head = Vec::new();
    let mut buffer = [0; 2048];
    while head.len() < max_bytes {
        let remaining = buffer.len().min(max_bytes - head.len());
        let n = socket
            .read(&mut buffer[..remaining])
            .await
            .map_err(|_| OAuthError::InvalidCallback)?;
        if n == 0 {
            break;
        }
        let from = head.len().saturating_sub(3);
        head.extend_from_slice(&buffer[..n]);
        if head[from..].windows(4).any(|w| w == b"\r\n\r\n") {
            let end = head
                .windows(2)
                .position(|w| w == b"\r\n")
                .ok_or(OAuthError::InvalidCallback)?;
            let line =
                std::str::from_utf8(&head[..end]).map_err(|_| OAuthError::InvalidCallback)?;
            return callback_code(line, state);
        }
    }
    Err(OAuthError::InvalidCallback)
}

fn callback_code(line: &str, expected_state: &str) -> Result<String, OAuthError> {
    let (target, version) = line
        .strip_prefix("GET ")
        .and_then(|rest| rest.split_once(' '))
        .ok_or(OAuthError::InvalidCallback)?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(OAuthError::InvalidCallback);
    }
    // Check the raw path before URL decoding, which could otherwise normalize non-root paths.
    let query = target
        .strip_prefix("/?")
        .ok_or(OAuthError::InvalidCallback)?;
    let mut bytes = query.bytes();
    while let Some(b) = bytes.next() {
        if !b.is_ascii_graphic()
            || b == b'#'
            || (b == b'%' && !(0..2).all(|_| bytes.next().is_some_and(|c| c.is_ascii_hexdigit())))
        {
            return Err(OAuthError::InvalidCallback);
        }
    }
    let mut url = Url::parse("http://127.0.0.1/").map_err(|_| OAuthError::InvalidCallback)?;
    url.set_query(Some(query));
    let (mut state, mut code, mut error) = (None, None, None);
    for (name, value) in url.query_pairs() {
        let slot = match name.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if !visible_ascii(&value) || slot.replace(value).is_some() {
            return Err(OAuthError::InvalidCallback);
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(OAuthError::InvalidCallback);
    }
    match (code, error) {
        (Some(code), None) => Ok(code.into_owned()),
        (None, Some(_)) => Err(OAuthError::AuthorizationRejected),
        _ => Err(OAuthError::InvalidCallback),
    }
}

fn visible_ascii(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn decode_tokens(
    body: &[u8],
    accepts_scope: impl FnOnce(&str) -> bool,
) -> Result<Tokens, OAuthError> {
    #[derive(Deserialize)]
    struct WireTokens {
        access_token: String,
        #[serde(default, deserialize_with = "present_string")]
        refresh_token: Option<String>,
        expires_in: u64,
        token_type: String,
        #[serde(default, deserialize_with = "present_string")]
        scope: Option<String>,
    }

    fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        String::deserialize(d).map(Some)
    }

    let wire: WireTokens =
        serde_json::from_slice(body).map_err(|_| OAuthError::InvalidTokenResponse)?;
    if wire
        .scope
        .as_deref()
        .is_some_and(|scope| !accepts_scope(scope))
    {
        return Err(OAuthError::ScopeMismatch);
    }
    // RFC 6750 b64token: a nonempty token with optional trailing '=' padding.
    let bearer = wire.access_token.trim_end_matches('=');
    if bearer.is_empty()
        || !bearer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
        || wire
            .refresh_token
            .as_deref()
            .is_some_and(|token| !visible_ascii(token))
        || wire.expires_in == 0
        || !wire.token_type.eq_ignore_ascii_case("Bearer")
    {
        return Err(OAuthError::InvalidTokenResponse);
    }
    let expires_at = SystemTime::now()
        .checked_add(Duration::from_secs(wire.expires_in))
        .ok_or(OAuthError::InvalidTokenResponse)?;
    Ok(Tokens {
        access_token: wire.access_token,
        refresh_token: wire.refresh_token,
        expires_at,
    })
}

#[cfg(test)]
pub(crate) mod test_support;
