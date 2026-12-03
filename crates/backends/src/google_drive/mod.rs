//! Google Drive API v3 transport and read-only adapter, with a separate desktop OAuth helper.
//! The client takes a fixed access token or asks a caller-supplied provider for one on each
//! request. It does not manage token refresh. It uses Drive's default listing corpus and does
//! not send shared-drive options or resource keys.

mod adapter;
pub mod oauth;
pub use adapter::GoogleDriveAdapter;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{stream, Stream, TryStreamExt};
use iris_core_domain::types::progress::ByteRange;
use reqwest::{
    header::{self, HeaderValue, AUTHORIZATION},
    redirect::Policy,
    Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{error::Error, fmt, pin::Pin, time::Duration};

const FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime";
// Drive API v3 accepts at most 1000 files per page; request the maximum to reduce round trips.
const DRIVE_API_MAX_PAGE_SIZE: u16 = 1000;

/// Limits for requests to Drive. The byte limit applies only to successful JSON responses.
#[derive(Clone, Copy)]
pub struct DriveLimits {
    /// Connection budget (default 10 seconds).
    pub connect_timeout: Duration,
    /// Wait for response headers or the next body chunk (default 30 seconds).
    pub read_idle_timeout: Duration,
    /// Maximum buffered JSON body size (default 4 MiB).
    pub max_json_bytes: usize,
}

impl Default for DriveLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_idle_timeout: Duration::from_secs(30),
            max_json_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// The API represents this byte count as a decimal string and can omit it.
    pub size: Option<String>,
    pub modified_time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFilePage {
    #[serde(default)]
    pub files: Vec<DriveFile>,
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub incomplete_search: bool,
}

/// No underlying error, request URL, response headers or response body is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveError {
    Client,
    InvalidToken,
    TokenUnavailable,
    InvalidFileId,
    Timeout,
    Transport,
    Status(StatusCode),
    JsonTooLarge,
    InvalidJson,
    InvalidRange,
    InvalidMediaResponse,
}

impl DriveError {
    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Transport
        }
    }
}

impl fmt::Display for DriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Client => "could not configure the Google Drive client",
            Self::InvalidToken => "invalid Google Drive access token",
            Self::TokenUnavailable => "could not obtain a Google Drive access token",
            Self::InvalidFileId => "invalid Google Drive file ID",
            Self::Timeout => "Google Drive request timed out",
            Self::Transport => "Google Drive transport failed",
            Self::Status(status) => {
                return write!(f, "Google Drive returned HTTP {}", status.as_u16())
            }
            Self::JsonTooLarge => "Google Drive JSON response exceeded the size limit",
            Self::InvalidJson => "invalid Google Drive JSON response",
            Self::InvalidRange => "invalid Google Drive byte range",
            Self::InvalidMediaResponse => "invalid Google Drive media response",
        })
    }
}

impl Error for DriveError {}

/// Download and export bodies are streamed without a total transfer deadline.
pub type DriveStream = Pin<Box<dyn Stream<Item = Result<Bytes, DriveError>> + Send>>;

/// Supplies a raw access token (without the `Bearer` prefix) for each Drive request.
/// Calls may overlap. The provider owns any caching or refresh policy and maps its failures to
/// the sanitized [`DriveError`] variants; arbitrary source messages cannot cross this boundary.
#[async_trait]
pub trait AccessTokenProvider: Send + Sync {
    async fn access_token(&self) -> Result<String, DriveError>;
}

struct FixedAccessToken(String);

impl FixedAccessToken {
    fn new(token: &str) -> Result<Self, DriveError> {
        // Preserve eager rejection for the fixed-token constructors.
        bearer_header(token)?;
        Ok(Self(token.to_owned()))
    }
}

#[async_trait]
impl AccessTokenProvider for FixedAccessToken {
    async fn access_token(&self) -> Result<String, DriveError> {
        Ok(self.0.clone())
    }
}

pub struct DriveClient {
    http: Client,
    files_url: Url,
    token_provider: Box<dyn AccessTokenProvider>,
    max_json_bytes: usize,
}

fn bearer_header(token: &str) -> Result<HeaderValue, DriveError> {
    if token.is_empty() || token.bytes().any(|b| !b.is_ascii_graphic()) {
        return Err(DriveError::InvalidToken);
    }
    let mut value =
        HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| DriveError::InvalidToken)?;
    value.set_sensitive(true);
    Ok(value)
}

fn http_builder(limits: DriveLimits) -> Result<ClientBuilder, DriveError> {
    if limits.max_json_bytes == 0
        || [limits.connect_timeout, limits.read_idle_timeout]
            .into_iter()
            .any(|d| d.is_zero() || tokio::time::Instant::now().checked_add(d).is_none())
    {
        return Err(DriveError::Client);
    }
    crate::ensure_tls_crypto_provider();
    Ok(Client::builder()
        .redirect(Policy::none())
        .connect_timeout(limits.connect_timeout)
        .read_timeout(limits.read_idle_timeout))
}

fn validate_file_id(file_id: &str) -> Result<(), DriveError> {
    // Url's path-segment serializer discards dot segments rather than treating them as IDs.
    if matches!(file_id, "" | "." | "..") {
        Err(DriveError::InvalidFileId)
    } else {
        Ok(())
    }
}

impl DriveClient {
    pub fn new(access_token: &str) -> Result<Self, DriveError> {
        Self::with_limits(access_token, DriveLimits::default())
    }

    pub fn with_limits(access_token: &str, limits: DriveLimits) -> Result<Self, DriveError> {
        Self::with_token_provider(FixedAccessToken::new(access_token)?, limits)
    }

    /// Uses the provider before each request to the fixed Google Drive HTTPS endpoint.
    /// The HTTP limits do not apply to the provider call itself.
    pub fn with_token_provider(
        token_provider: impl AccessTokenProvider + 'static,
        limits: DriveLimits,
    ) -> Result<Self, DriveError> {
        Self::build(
            token_provider,
            limits,
            FILES_URL,
            http_builder(limits)?.https_only(true),
        )
    }

    #[cfg(test)]
    fn with_loopback(
        access_token: &str,
        limits: DriveLimits,
        addr: std::net::SocketAddr,
    ) -> Result<Self, DriveError> {
        Self::with_loopback_provider(FixedAccessToken::new(access_token)?, limits, addr)
    }

    #[cfg(test)]
    fn with_loopback_provider(
        token_provider: impl AccessTokenProvider + 'static,
        limits: DriveLimits,
        addr: std::net::SocketAddr,
    ) -> Result<Self, DriveError> {
        if !addr.ip().is_loopback() {
            return Err(DriveError::Client);
        }
        Self::build(
            token_provider,
            limits,
            &format!("http://{addr}/drive/v3/files"),
            http_builder(limits)?.no_proxy(),
        )
    }

    fn build(
        token_provider: impl AccessTokenProvider + 'static,
        limits: DriveLimits,
        files_url: &str,
        builder: ClientBuilder,
    ) -> Result<Self, DriveError> {
        Ok(Self {
            token_provider: Box::new(token_provider),
            http: builder.build().map_err(|_| DriveError::Client)?,
            files_url: Url::parse(files_url).map_err(|_| DriveError::Client)?,
            max_json_bytes: limits.max_json_bytes,
        })
    }

    /// Returns one page. Pass the preceding page's token with the same query until no token
    /// is returned, even if a page is empty. `query` is a Drive `q` expression, not a URL fragment:
    /// the caller escapes Drive literals; this method applies URL encoding.
    pub async fn list_files(
        &self,
        query: Option<&str>,
        page_token: Option<&str>,
    ) -> Result<DriveFilePage, DriveError> {
        let fields = format!("nextPageToken,incompleteSearch,files({FILE_FIELDS})");
        let mut request = self
            .http
            .get(self.files_url.clone())
            .query(&[("fields", fields)])
            .query(&[("pageSize", DRIVE_API_MAX_PAGE_SIZE)]);
        if let Some(query) = query {
            request = request.query(&[("q", query)]);
        }
        if let Some(token) = page_token {
            request = request.query(&[("pageToken", token)]);
        }
        self.json(request).await
    }

    pub async fn metadata(&self, file_id: &str) -> Result<DriveFile, DriveError> {
        let url = self.file_url(file_id, false)?;
        self.json(self.http.get(url).query(&[("fields", FILE_FIELDS)]))
            .await
    }

    /// Downloads stored binary content (`files.get?alt=media`) and reports the media body length if known.
    pub async fn download(&self, file_id: &str) -> Result<(DriveStream, Option<u64>), DriveError> {
        let response = self.send(self.media_request(file_id)?).await?;
        if response.status() != StatusCode::OK
            || response.headers().contains_key(header::CONTENT_RANGE)
        {
            return Err(DriveError::InvalidMediaResponse);
        }
        let content_length = response.content_length();
        Ok((response_stream(response), content_length))
    }

    /// Downloads a single byte range of stored binary content and reports the range served.
    pub async fn download_range(
        &self,
        file_id: &str,
        range: ByteRange,
    ) -> Result<(DriveStream, ByteRange), DriveError> {
        let start = range.offset;
        let requested_end = match range.length {
            Some(length) => Some(
                length
                    .checked_sub(1)
                    .and_then(|last| start.checked_add(last))
                    .ok_or(DriveError::InvalidRange)?,
            ),
            None => None,
        };
        let range_header = match requested_end {
            Some(end) => format!("bytes={start}-{end}"),
            None => format!("bytes={start}-"),
        };
        let response = self
            .send(
                self.media_request(file_id)?
                    .header(header::ACCEPT_ENCODING, "identity")
                    .header(header::RANGE, range_header),
            )
            .await?;
        let length = range_length(&response, start, requested_end)
            .ok_or(DriveError::InvalidMediaResponse)?;
        // Without Content-Length, the response framing does not enforce the declared span.
        let body = stream::try_unfold(
            (response_stream(response), length),
            |(mut body, remaining)| async move {
                match body.try_next().await? {
                    Some(chunk) => {
                        let remaining = remaining
                            .checked_sub(chunk.len() as u64)
                            .ok_or(DriveError::InvalidMediaResponse)?;
                        Ok(Some((chunk, (body, remaining))))
                    }
                    None if remaining == 0 => Ok(None),
                    None => Err(DriveError::InvalidMediaResponse),
                }
            },
        );
        Ok((
            Box::pin(body),
            ByteRange {
                offset: start,
                length: Some(length),
            },
        ))
    }

    fn media_request(&self, file_id: &str) -> Result<RequestBuilder, DriveError> {
        Ok(self
            .http
            .get(self.file_url(file_id, false)?)
            .query(&[("alt", "media")]))
    }

    /// Exports a Google Workspace file in the caller's requested MIME type.
    pub async fn export(&self, file_id: &str, mime_type: &str) -> Result<DriveStream, DriveError> {
        let url = self.file_url(file_id, true)?;
        let response = self
            .send(self.http.get(url).query(&[("mimeType", mime_type)]))
            .await?;
        Ok(response_stream(response))
    }

    fn file_url(&self, file_id: &str, export: bool) -> Result<Url, DriveError> {
        validate_file_id(file_id)?;
        let mut url = self.files_url.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| DriveError::Client)?;
            path.push(file_id);
            if export {
                path.push("export");
            }
        }
        Ok(url)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, DriveError> {
        let authorization = {
            let token = self.token_provider.access_token().await?;
            bearer_header(&token)?
        };
        let response = request
            .header(AUTHORIZATION, authorization)
            .send()
            .await
            .map_err(DriveError::transport)?;
        if !response.status().is_success() {
            return Err(DriveError::Status(response.status()));
        }
        Ok(response)
    }

    async fn json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, DriveError> {
        let mut response = self.send(request).await?;
        if response
            .content_length()
            .is_some_and(|n| n > self.max_json_bytes as u64)
        {
            return Err(DriveError::JsonTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(DriveError::transport)? {
            if chunk.len() > self.max_json_bytes - body.len() {
                return Err(DriveError::JsonTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| DriveError::InvalidJson)
    }
}

fn response_stream(response: Response) -> DriveStream {
    Box::pin(response.bytes_stream().map_err(DriveError::transport))
}

fn decimal(value: &str) -> Option<u64> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

fn range_length(
    response: &Response,
    requested_start: u64,
    requested_end: Option<u64>,
) -> Option<u64> {
    if response.status() != StatusCode::PARTIAL_CONTENT
        || !response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return None;
    }
    let values = response.headers().get_all(header::CONTENT_RANGE);
    let mut values = values.iter();
    let (unit, value) = values.next()?.to_str().ok()?.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") || values.next().is_some() {
        return None;
    }
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end) = (decimal(start)?, decimal(end)?);
    let eof = match total {
        "*" => None,
        _ => Some(decimal(total)?.checked_sub(1)?),
    };
    // Only a known EOF can shorten a bounded request or complete an open-ended one.
    let expected_end = match eof {
        Some(last) => requested_end.map_or(last, |end| end.min(last)),
        None => requested_end?,
    };
    if start != requested_start || end != expected_end {
        return None;
    }
    let length = end.checked_sub(start)?.checked_add(1)?;
    let values = response.headers().get_all(header::CONTENT_LENGTH);
    let mut values = values.iter();
    if let Some(value) = values.next() {
        if values.next().is_some() || decimal(value.to_str().ok()?)? != length {
            return None;
        }
    }
    Some(length)
}

#[cfg(test)]
mod tests;
