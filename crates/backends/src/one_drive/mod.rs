//! Microsoft Graph v1.0 file operations on the default OneDrive or a selected SharePoint
//! document library, plus SharePoint site and library discovery.
//! The caller supplies access tokens; this module does not store credentials or manage login.

mod adapter;
mod download;
mod mutation;
pub mod oauth;
mod upload;

pub use adapter::OneDriveAdapter;

use async_trait::async_trait;
use reqwest::{header, Client, RequestBuilder, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize};
use std::{fmt, sync::Arc, time::Duration};

use upload::{FRAGMENT_ALIGNMENT, FRAGMENT_LIMIT};

const GRAPH_URL: &str = "https://graph.microsoft.com/v1.0/";
const LIST_FIELDS: &str = "id,name,folder,file";
const STAT_FIELDS: &str = "id,name,folder,file,size,lastModifiedDateTime,createdDateTime,eTag";
// Graph defaults children listings to 200; a larger requested page reduces round trips on large folders.
// The service's opaque nextLink remains authoritative if it returns fewer items.
const CHILDREN_PAGE_SIZE: &str = "1000";

/// Graph transport and JSON buffering limits. Timeouts do not bound token provider calls.
#[derive(Clone, Copy)]
pub struct GraphLimits {
    pub connect_timeout: Duration,
    pub read_idle_timeout: Duration,
    pub max_json_bytes: usize,
    /// Maximum encoded medium thumbnail, defaults to 512 KiB.
    pub max_thumbnail_bytes: usize,
    /// Maximum buffered upload fragment, defaults to 10 MiB. Must be a positive
    /// multiple of 320 KiB and strictly below 60 MiB (Graph upload-session rules).
    pub upload_chunk_bytes: usize,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_idle_timeout: Duration::from_secs(30),
            max_thumbnail_bytes: 512 * 1024,
            max_json_bytes: 4 * 1024 * 1024,
            upload_chunk_bytes: 10 * 1024 * 1024,
        }
    }
}

/// Supplies a raw access token for each Graph request. Calls may overlap. The provider owns
/// token refresh and caching; its failures can report only sanitized errors.
#[async_trait]
pub trait AccessTokenProvider: Send + Sync {
    async fn access_token(&self) -> Result<String, GraphError>;

    /// Called immediately before dispatch so revocation can close the token-fetch race.
    fn ensure_request_admission(&self) -> Result<(), GraphError> {
        Ok(())
    }
}

/// Does not retain URLs, response bodies, headers, or underlying HTTP/JSON errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphError {
    Client,
    InvalidToken,
    TokenUnavailable,
    Timeout,
    Transport,
    Status(StatusCode),
    InvalidNextLink,
    InvalidItem,
    EmptySiteSearch,
    InvalidSite,
    InvalidLibrary,
    JsonTooLarge,
    InvalidJson,
    InvalidDownloadLocation,
    DownloadStatus(StatusCode),
    InvalidRange,
    InvalidDownload,
    InvalidUploadLocation,
    InvalidUploadResponse,
    UploadLength,
    UploadSource,
    UploadMemory,
}

impl GraphError {
    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Transport
        }
    }
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Client => "could not configure the Microsoft Graph client",
            Self::InvalidToken => "invalid Microsoft Graph access token",
            Self::TokenUnavailable => "could not obtain a Microsoft Graph access token",
            Self::Timeout => "Microsoft Graph request timed out",
            Self::Transport => "Microsoft Graph transport failed",
            Self::Status(status) => {
                return write!(f, "Microsoft Graph returned HTTP {}", status.as_u16())
            }
            Self::InvalidNextLink => "invalid Microsoft Graph listing continuation",
            Self::InvalidItem => "invalid Microsoft Graph drive item",
            Self::EmptySiteSearch => "Microsoft Graph site search requires a search term",
            Self::InvalidSite => "invalid Microsoft Graph SharePoint site",
            Self::InvalidLibrary => "invalid Microsoft Graph document library",
            Self::JsonTooLarge => "Microsoft Graph JSON response exceeded the size limit",
            Self::InvalidJson => "invalid Microsoft Graph JSON response",
            Self::InvalidDownloadLocation => "invalid Microsoft Graph download location",
            Self::DownloadStatus(status) => {
                return write!(
                    f,
                    "Microsoft Graph file download returned HTTP {}",
                    status.as_u16()
                )
            }
            Self::InvalidRange => "invalid Microsoft Graph byte range",
            Self::InvalidDownload => "invalid Microsoft Graph download response",
            Self::InvalidUploadLocation => "invalid Microsoft Graph upload session location",
            Self::InvalidUploadResponse => "invalid Microsoft Graph upload session response",
            Self::UploadLength => {
                "Microsoft Graph upload source does not match its declared length"
            }
            Self::UploadSource => "could not read Microsoft Graph upload source",
            Self::UploadMemory => "Microsoft Graph upload fragment exceeds the memory budget",
        })
    }
}

impl std::error::Error for GraphError {}

#[derive(Clone)]
pub struct GraphClient {
    http: Client,
    base: Url,
    drive_id: Option<String>,
    token_provider: Arc<dyn AccessTokenProvider>,
    limits: GraphLimits,
}

impl GraphClient {
    /// Uses Graph's public HTTPS v1.0 endpoint, without following redirects automatically.
    pub fn with_token_provider(
        token_provider: impl AccessTokenProvider + 'static,
        limits: GraphLimits,
    ) -> Result<Self, GraphError> {
        Self::build(
            token_provider,
            limits,
            Url::parse(GRAPH_URL).map_err(|_| GraphError::Client)?,
        )
    }

    fn build(
        token_provider: impl AccessTokenProvider + 'static,
        limits: GraphLimits,
        base: Url,
    ) -> Result<Self, GraphError> {
        if limits.max_json_bytes == 0
            || limits.max_thumbnail_bytes == 0
            || limits.upload_chunk_bytes == 0
            || limits.upload_chunk_bytes >= FRAGMENT_LIMIT
            || !limits.upload_chunk_bytes.is_multiple_of(FRAGMENT_ALIGNMENT)
            || [limits.connect_timeout, limits.read_idle_timeout]
                .into_iter()
                .any(|d| d.is_zero() || tokio::time::Instant::now().checked_add(d).is_none())
        {
            return Err(GraphError::Client);
        }
        crate::ensure_tls_crypto_provider();
        let http = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(limits.connect_timeout)
            .read_timeout(limits.read_idle_timeout);
        #[cfg(test)]
        let http = if base.scheme() == "http" && is_loopback(&base) {
            http.https_only(false).no_proxy()
        } else {
            http
        };
        Ok(Self {
            http: http.build().map_err(|_| GraphError::Client)?,
            base,
            drive_id: None,
            token_provider: Arc::new(token_provider),
            limits,
        })
    }

    /// Returns a clone whose file operations target the given Graph drive ID instead of the
    /// signed-in user's default drive. SharePoint site and library discovery is unchanged.
    pub fn for_drive_id(&self, drive_id: &str) -> Result<Self, GraphError> {
        validate_drive_id(drive_id)?;
        Ok(Self {
            drive_id: Some(drive_id.into()),
            ..self.clone()
        })
    }

    fn drive_route(&self) -> [&str; 2] {
        match self.drive_id.as_deref() {
            Some(id) => ["drives", id],
            None => ["me", "drive"],
        }
    }

    async fn root(&self) -> Result<DriveItem, GraphError> {
        let [scope, drive] = self.drive_route();
        let mut url = self.endpoint(&[scope, drive, "root"]);
        url.query_pairs_mut().append_pair("$select", LIST_FIELDS);
        let item: DriveItem = self.json(url).await?;
        item.validate()?;
        if item.folder.is_none() {
            return Err(GraphError::InvalidItem);
        }
        Ok(item)
    }

    async fn metadata(&self, id: &str) -> Result<DriveItem, GraphError> {
        let mut url = self.item_url(id, None)?;
        url.query_pairs_mut().append_pair("$select", STAT_FIELDS);
        let item: DriveItem = self.json(url).await?;
        item.validate()?;
        if item.id != id {
            return Err(GraphError::InvalidItem);
        }
        Ok(item)
    }

    /// Fetch one page of SharePoint sites. `search` is used only on the first page;
    /// pass the returned `next_link` unchanged to continue that search.
    /// The least-privileged delegated scope is `Sites.Read.All`; personal Microsoft accounts
    /// are unsupported.
    pub async fn search_sites(
        &self,
        search: &str,
        cursor: Option<&str>,
    ) -> Result<GraphPage<SharePointSite>, GraphError> {
        if cursor.is_none() && search.trim().is_empty() {
            return Err(GraphError::EmptySiteSearch);
        }
        self.collection(
            &["sites"],
            cursor,
            &[("search", search)],
            |site: &SharePointSite| {
                validate_site_id(&site.id)?;
                if !valid_display_name(&site.name) || !valid_site_web_url(&site.web_url) {
                    return Err(GraphError::InvalidSite);
                }
                Ok(())
            },
        )
        .await
    }

    /// Fetch one page of document libraries in the specified site. Continue with the same
    /// site ID and the returned `next_link`. The least-privileged delegated scope is `Files.Read`.
    pub async fn list_site_drives(
        &self,
        site_id: &str,
        cursor: Option<&str>,
    ) -> Result<GraphPage<DocumentLibrary>, GraphError> {
        validate_site_id(site_id)?;
        self.collection(
            &["sites", site_id, "drives"],
            cursor,
            &[],
            |library: &DocumentLibrary| {
                validate_drive_id(&library.id)?;
                if !valid_display_name(&library.name) {
                    return Err(GraphError::InvalidLibrary);
                }
                Ok(())
            },
        )
        .await
    }

    async fn children(
        &self,
        id: &str,
        cursor: Option<&str>,
    ) -> Result<GraphPage<DriveItem>, GraphError> {
        if cursor.is_none() {
            validate_id(id)?;
        }
        let [scope, drive] = self.drive_route();
        self.collection(
            &[scope, drive, "items", id, "children"],
            cursor,
            &[("$select", STAT_FIELDS), ("$top", CHILDREN_PAGE_SIZE)],
            DriveItem::validate,
        )
        .await
    }

    async fn collection<T: DeserializeOwned>(
        &self,
        route: &[&str],
        cursor: Option<&str>,
        query: &[(&str, &str)],
        validate: impl Fn(&T) -> Result<(), GraphError>,
    ) -> Result<GraphPage<T>, GraphError> {
        let url = if let Some(link) = cursor {
            self.next_link(link, route)?
        } else {
            let mut url = self.endpoint(route);
            if !query.is_empty() {
                let mut pairs = url.query_pairs_mut();
                for &(key, value) in query {
                    pairs.append_pair(key, value);
                }
            }
            url
        };
        let page: GraphPage<T> = self.json(url).await?;
        for item in &page.items {
            validate(item)?;
        }
        if let Some(link) = &page.next_link {
            self.next_link(link, route)?;
        }
        Ok(page)
    }

    fn endpoint(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("Graph endpoint is hierarchical")
            .pop_if_empty()
            .extend(segments.iter().copied());
        // A literal colon is Graph's path-addressing delimiter, not part of a route ID.
        if url.path().contains(':') {
            let path = url.path().replace(':', "%3A");
            url.set_path(&path);
        }
        url
    }

    fn item_url(&self, id: &str, suffix: Option<&str>) -> Result<Url, GraphError> {
        validate_id(id)?;
        let [scope, drive] = self.drive_route();
        let mut url = self.endpoint(&[scope, drive, "items", id]);
        if let Some(suffix) = suffix {
            url.path_segments_mut()
                .map_err(|_| GraphError::Client)?
                .push(suffix);
        }
        Ok(url)
    }

    fn next_link(&self, link: &str, route: &[&str]) -> Result<Url, GraphError> {
        let url = absolute_url(link).ok_or(GraphError::InvalidNextLink)?;
        // Compare the decoded path segments to the expected v1.0 route, but send the
        // original URL so opaque continuation parameters are not rewritten.
        if url.as_str() != link
            || url.origin() != self.base.origin()
            || !url
                .path()
                .strip_prefix(self.base.path())
                .is_some_and(|path| {
                    let mut parts = path.split('/');
                    route.iter().all(|expected| {
                        parts.next().and_then(decode_path_segment).as_deref()
                            == Some(expected.as_bytes())
                    }) && parts.next().is_none()
                })
        {
            return Err(GraphError::InvalidNextLink);
        }
        Ok(url)
    }

    // Only call with a locally built Graph endpoint or a validated continuation.
    async fn graph_get(&self, url: Url) -> Result<Response, GraphError> {
        self.graph_send(self.http.get(url)).await
    }

    // Only call with a locally built Graph endpoint or a validated continuation.
    async fn graph_send(&self, request: RequestBuilder) -> Result<Response, GraphError> {
        let token = self.token_provider.access_token().await?;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(GraphError::InvalidToken);
        }
        let mut auth = header::HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| GraphError::InvalidToken)?;
        auth.set_sensitive(true);
        self.send(request.header(header::AUTHORIZATION, auth)).await
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, GraphError> {
        let request = request.build().map_err(GraphError::transport)?;
        self.token_provider.ensure_request_admission()?;
        self.http
            .execute(request)
            .await
            .map_err(GraphError::transport)
    }

    async fn json<T: DeserializeOwned>(&self, url: Url) -> Result<T, GraphError> {
        let response = expect_status(self.graph_get(url).await?, StatusCode::OK)?;
        self.decode_json(response).await
    }

    async fn decode_json<T: DeserializeOwned>(&self, response: Response) -> Result<T, GraphError> {
        let body = Self::bounded_body(
            response,
            self.limits.max_json_bytes,
            GraphError::JsonTooLarge,
        )
        .await?;
        serde_json::from_slice(&body).map_err(|_| GraphError::InvalidJson)
    }

    async fn bounded_body(
        mut response: Response,
        limit: usize,
        overflow: GraphError,
    ) -> Result<Vec<u8>, GraphError> {
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(overflow);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(GraphError::transport)? {
            if chunk.len() > limit - body.len() {
                return Err(overflow);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn expect_status(response: Response, expected: StatusCode) -> Result<Response, GraphError> {
    if response.status() != expected {
        return Err(GraphError::Status(response.status()));
    }
    Ok(response)
}

fn preauthenticated_url(_base: &Url, raw: &str) -> Option<Url> {
    let url = absolute_url(raw)?;
    #[cfg(test)]
    if _base.scheme() == "http" && url.scheme() == "http" && is_loopback(&url) {
        return Some(url);
    }
    (url.scheme() == "https").then_some(url)
}

fn absolute_url(raw: &str) -> Option<Url> {
    // Require a literal authority; the URL parser otherwise repairs inputs such as https:/host.
    let authority = raw.split_once("://")?.1.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains(['\\', '#'])
        || !raw.bytes().all(|b| b.is_ascii_graphic())
        || raw.split('%').skip(1).any(|part| hex_byte(part).is_none())
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    url.host().is_some().then_some(url)
}

#[cfg(test)]
fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    })
}

fn hex_byte(part: &str) -> Option<u8> {
    let hex = part.get(..2)?;
    hex.bytes()
        .all(|b| b.is_ascii_hexdigit())
        .then(|| u8::from_str_radix(hex, 16).ok())
        .flatten()
}

fn decode_path_segment(segment: &str) -> Option<Vec<u8>> {
    if segment.is_empty() {
        return None;
    }
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let hi = bytes.next().and_then(|b| (b as char).to_digit(16))?;
            let lo = bytes.next().and_then(|b| (b as char).to_digit(16))?;
            ((hi << 4) | lo) as u8
        } else {
            byte
        };
        // Encoded path separators must not be allowed to change routing after parsing.
        if matches!(byte, b'/' | b'\\') || byte.is_ascii_control() {
            return None;
        }
        decoded.push(byte);
    }
    if std::str::from_utf8(&decoded).is_err() || matches!(decoded.as_slice(), b"." | b"..") {
        return None;
    }
    Some(decoded)
}

fn validate_id(id: &str) -> Result<(), GraphError> {
    // Graph defines driveItem IDs as opaque strings. Keep them as one URL path segment instead
    // of imposing an undocumented alphabet; item_url percent-encodes the segment. Delimiters
    // that could alter the path and control characters remain invalid.
    if id.is_empty()
        || matches!(id, "." | "..")
        || id
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(GraphError::InvalidItem);
    }
    Ok(())
}

fn validate_drive_id(id: &str) -> Result<(), GraphError> {
    // Like item IDs, drive IDs are opaque path segments, but cannot use Graph's
    // colon selector syntax. The endpoint builder escapes URL metacharacters.
    validate_id(id).map_err(|_| GraphError::InvalidLibrary)?;
    if id.contains(':') {
        return Err(GraphError::InvalidLibrary);
    }
    Ok(())
}

fn validate_site_id(id: &str) -> Result<(), GraphError> {
    // Graph identifies a site by hostname, site collection GUID, and site GUID.
    // Do not accept the root alias or hostname/path-addressing forms as selected site IDs.
    fn guid(value: &str) -> bool {
        value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && value.split('-').map(str::len).eq([8, 4, 4, 4, 12])
    }

    let mut parts = id.split(',');
    let hostname = parts.next().is_some_and(|hostname| {
        hostname.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    });
    if hostname
        && parts.next().is_some_and(guid)
        && parts.next().is_some_and(guid)
        && parts.next().is_none()
    {
        Ok(())
    } else {
        Err(GraphError::InvalidSite)
    }
}

fn valid_display_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

fn valid_site_web_url(raw: &str) -> bool {
    absolute_url(raw).is_some_and(|url| url.scheme() == "https" && url.host_str().is_some())
}

/// One size-limited Graph response page. No additional pages are fetched automatically.
#[derive(Deserialize)]
pub struct GraphPage<T> {
    #[serde(rename = "value")]
    pub items: Vec<T>,
    /// Opaque continuation for this operation. Pass it back unchanged; do not log it.
    #[serde(rename = "@odata.nextLink")]
    pub next_link: Option<String>,
}

/// A SharePoint site returned by Graph search.
#[derive(Deserialize)]
pub struct SharePointSite {
    pub id: String,
    /// The site's Graph `name`, used as its display name in the picker.
    pub name: String,
    /// HTTPS site URL for distinguishing search results with the same name.
    #[serde(rename = "webUrl")]
    pub web_url: String,
}

/// A document library (Graph drive) in a SharePoint site.
#[derive(Deserialize)]
pub struct DocumentLibrary {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveItem {
    id: String,
    name: String,
    folder: Option<FolderFacet>,
    file: Option<FileFacet>,
    size: Option<u64>,
    last_modified_date_time: Option<String>,
    created_date_time: Option<String>,
    parent_reference: Option<ItemReference>,
    #[serde(rename = "eTag")]
    etag: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemReference {
    id: Option<String>,
    drive_id: Option<String>,
}

#[derive(Deserialize)]
struct FolderFacet {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileFacet {
    mime_type: Option<String>,
}

impl DriveItem {
    fn validate(&self) -> Result<(), GraphError> {
        validate_id(&self.id)?;
        if matches!(self.name.as_str(), "" | "." | "..")
            || self.name.contains(['/', '\\'])
            || self.name.chars().any(char::is_control)
            || self.folder.is_some() && self.file.is_some()
            || self.size.is_some_and(|size| size > i64::MAX as u64)
            || self
                .file
                .as_ref()
                .and_then(|file| file.mime_type.as_deref())
                .is_some_and(|mime| {
                    mime.chars().any(char::is_control) || mime.parse::<mime_guess::Mime>().is_err()
                })
        {
            return Err(GraphError::InvalidItem);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
