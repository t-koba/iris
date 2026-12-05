//! Google Drive API v3 transport and adapter, with a separate desktop OAuth helper.
//! The client takes a fixed access token or asks a caller-supplied provider for one on each
//! request. It does not manage token refresh. File listing uses Drive's
//! default corpus unless a Shared Drive is selected.

mod adapter;
pub mod oauth;
pub use adapter::{DriveMoveSource, GoogleDriveAdapter, SHARED_DRIVE_CATALOG_ROOT_ID};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{stream, Stream, TryStreamExt};
use iris_core_domain::{memory_budget::MemoryBudget, types::progress::ByteRange};
use reqwest::{
    header::{self, HeaderValue, AUTHORIZATION},
    redirect::Policy,
    Client, ClientBuilder, Method, RequestBuilder, Response, StatusCode, Url,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{error::Error, fmt, io, pin::Pin, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

const FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const LIST_FIELDS: &str =
    "id,name,mimeType,size,modifiedTime,driveId,resourceKey,shortcutDetails(targetMimeType,targetResourceKey)";
const FILE_FIELDS: &str =
    "id,name,mimeType,parents,size,modifiedTime,driveId,trashed,capabilities(canDownload),resourceKey,shortcutDetails(targetId,targetResourceKey)";
const SUPPORTS_ALL_DRIVES: (&str, &str) = ("supportsAllDrives", "true");
const MOVE_FIELDS: &str =
    "id,name,mimeType,parents,driveId,trashed,resourceKey,shortcutDetails(targetMimeType,targetResourceKey)";
const MOVE_METADATA_FIELDS: &str =
    "id,name,mimeType,parents,driveId,trashed,resourceKey,shortcutDetails(targetMimeType,targetId,targetResourceKey)";
const MOVE_SOURCE_FIELDS: &str =
    "id,name,mimeType,parents,size,driveId,trashed,explicitlyTrashed,headRevisionId,version,resourceKey";
const WRITE_FIELDS: &str = "id,name,mimeType,size,parents,trashed,resourceKey";
const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME_TYPE: &str = "application/vnd.google-apps.shortcut";
const NATIVE_MIME_PREFIX: &str = "application/vnd.google-apps.";
// Drive's files.export API limits the full response body to 10 MB.
const EXPORT_MAX_BYTES: u64 = 10_000_000;
const UPLOAD_PATH: &str = "/upload/drive/v3/files";
// Drive requires each non-final chunk to be a multiple of 256 KiB.
const UPLOAD_CHUNK_UNIT: usize = 256 * 1024;
// Drive API v3 accepts at most 1000 files per page; request the maximum to reduce round trips.
const MAX_FILES_PAGE_SIZE: u16 = 1000;
// Drive API v3 accepts at most 100 Shared Drives per page.
const MAX_DRIVES_PAGE_SIZE: u16 = 100;

/// Limits for requests to Drive.
#[derive(Clone, Copy)]
pub struct DriveLimits {
    /// Connection budget (default 10 seconds).
    pub connect_timeout: Duration,
    /// Wait for response headers or the next body chunk (default 30 seconds).
    pub read_idle_timeout: Duration,
    /// Maximum buffered JSON body size (default 4 MiB).
    pub max_json_bytes: usize,
    /// Maximum upload chunk size (default 4 MiB); a positive multiple of 256 KiB.
    pub upload_chunk_bytes: usize,
}

impl Default for DriveLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_idle_timeout: Duration::from_secs(30),
            max_json_bytes: 4 * 1024 * 1024,
            upload_chunk_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Deserialize)]
pub struct Drive {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DrivePage {
    #[serde(default)]
    pub drives: Vec<Drive>,
    pub next_page_token: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// The API represents this byte count as a decimal string and can omit it.
    pub size: Option<String>,
    pub modified_time: Option<String>,
    pub drive_id: Option<String>,
    resource_key: Option<String>,
    capabilities: Option<DriveFileCapabilities>,
    shortcut_details: Option<DriveShortcutDetails>,
    parents: Option<Vec<String>>,
    #[serde(default)]
    trashed: bool,
}

// Mutation evidence must contain explicit state. Unlike display metadata, it has no defaults.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveSourceMetadata {
    id: String,
    name: String,
    mime_type: String,
    parents: Option<Vec<String>>,
    size: Option<String>,
    drive_id: Option<String>,
    head_revision_id: Option<String>,
    resource_key: Option<String>,
    version: String,
    trashed: bool,
    explicitly_trashed: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveShortcutDetails {
    target_id: Option<String>,
    target_resource_key: Option<String>,
    target_mime_type: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileCapabilities {
    can_download: Option<bool>,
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
    InvalidResourceKey,
    Timeout,
    Transport,
    Status(StatusCode),
    JsonTooLarge,
    InvalidJson,
    InvalidRange,
    InvalidMediaResponse,
    ExportTooLarge,
    InvalidUploadSession,
    InvalidUploadResponse,
    UploadLength,
    UploadSource,
    UploadMemory,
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
            Self::InvalidResourceKey => "invalid Google Drive resource-key entry",
            Self::Timeout => "Google Drive request timed out",
            Self::Transport => "Google Drive transport failed",
            Self::Status(status) => {
                return write!(f, "Google Drive returned HTTP {}", status.as_u16())
            }
            Self::JsonTooLarge => "Google Drive JSON response exceeded the size limit",
            Self::InvalidJson => "invalid Google Drive JSON response",
            Self::InvalidRange => "invalid Google Drive byte range",
            Self::InvalidMediaResponse => "invalid Google Drive media response",
            Self::ExportTooLarge => "Google Drive export exceeded the 10 MB size limit",
            Self::InvalidUploadSession => "invalid Google Drive upload session URL",
            Self::InvalidUploadResponse => "invalid Google Drive upload response",
            Self::UploadLength => "Google Drive upload source does not match its declared length",
            Self::UploadSource => "could not read Google Drive upload source",
            Self::UploadMemory => "Google Drive upload chunk exceeds available memory budget",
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

    /// [`DriveClient`] calls this after awaiting `access_token()` and validating the token,
    /// immediately before dispatch. Success admits the request: later revocation cannot recall it,
    /// and it may still proceed. The default permits all requests.
    fn ensure_request_admission(&self) -> Result<(), DriveError> {
        Ok(())
    }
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
    limits: DriveLimits,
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
        || limits.upload_chunk_bytes == 0
        || !limits.upload_chunk_bytes.is_multiple_of(UPLOAD_CHUNK_UNIT)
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
    if matches!(file_id, "" | "." | "..")
        || file_id.starts_with("pending:")
        || file_id.chars().any(char::is_control)
    {
        Err(DriveError::InvalidFileId)
    } else {
        Ok(())
    }
}

// A key only addresses the ID it was supplied for. No Debug implementation.
#[derive(Clone, Copy)]
struct FileAccess<'a> {
    id: &'a str,
    key: Option<&'a str>,
}

impl<'a> FileAccess<'a> {
    fn unkeyed(id: &'a str) -> Self {
        Self { id, key: None }
    }
}

impl DriveFile {
    fn access(&self) -> FileAccess<'_> {
        FileAccess {
            id: &self.id,
            key: self.resource_key.as_deref(),
        }
    }
}

const RESOURCE_KEYS_HEADER: &str = "x-goog-drive-resource-keys";

fn with_resource_keys<'a>(
    request: RequestBuilder,
    files: impl IntoIterator<Item = FileAccess<'a>>,
) -> Result<RequestBuilder, DriveError> {
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b','))
    };
    let mut entries: Vec<(&str, &str)> = Vec::new();
    for FileAccess { id, key } in files {
        let Some(key) = key else { continue };
        validate_file_id(id)?;
        if !valid(id) || !valid(key) {
            return Err(DriveError::InvalidResourceKey);
        }
        if let Some((_, previous)) = entries.iter().find(|(existing, _)| *existing == id) {
            if *previous != key {
                return Err(DriveError::InvalidResourceKey);
            }
            continue;
        }
        entries.push((id, key));
    }
    if entries.is_empty() {
        return Ok(request);
    }
    let value = entries
        .into_iter()
        .map(|(id, key)| format!("{id}/{key}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut value = HeaderValue::from_str(&value).map_err(|_| DriveError::InvalidResourceKey)?;
    value.set_sensitive(true);
    Ok(request.header(RESOURCE_KEYS_HEADER, value))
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

    #[cfg(any(test, feature = "drive-test-support"))]
    #[doc(hidden)]
    pub fn with_loopback(
        access_token: &str,
        limits: DriveLimits,
        addr: std::net::SocketAddr,
    ) -> Result<Self, DriveError> {
        if !addr.ip().is_loopback() {
            return Err(DriveError::Client);
        }
        Self::with_loopback_provider(FixedAccessToken::new(access_token)?, limits, addr)
    }

    #[cfg(any(test, feature = "drive-test-support"))]
    #[doc(hidden)]
    pub fn with_loopback_provider(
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
            limits,
        })
    }

    /// Returns one page of Shared Drives. Pass the preceding page's token until no token is returned.
    pub async fn list_drives(&self, page_token: Option<&str>) -> Result<DrivePage, DriveError> {
        let url = self
            .files_url
            .join("drives")
            .map_err(|_| DriveError::Client)?;
        let mut request = self
            .http
            .get(url)
            .query(&[("fields", "nextPageToken,drives(id,name)")])
            .query(&[("pageSize", MAX_DRIVES_PAGE_SIZE)]);
        if let Some(token) = page_token {
            request = request.query(&[("pageToken", token)]);
        }
        self.json(request).await
    }

    /// Returns one page from the selected Shared Drive or the default corpus. Pass the preceding
    /// page's token with the same query and drive ID until no token is returned, even if a page
    /// is empty. `query` is a Drive `q` expression: the caller escapes Drive literals; this
    /// method applies URL encoding.
    pub async fn list_files(
        &self,
        query: Option<&str>,
        page_token: Option<&str>,
        drive_id: Option<&str>,
    ) -> Result<DriveFilePage, DriveError> {
        self.list_files_with_fields(query, page_token, drive_id, LIST_FIELDS, None)
            .await
    }

    async fn list_children(
        &self,
        query: &str,
        page_token: Option<&str>,
        drive_id: Option<&str>,
        parent: FileAccess<'_>,
    ) -> Result<DriveFilePage, DriveError> {
        self.list_files_with_fields(Some(query), page_token, drive_id, LIST_FIELDS, Some(parent))
            .await
    }

    async fn list_files_with_fields(
        &self,
        query: Option<&str>,
        page_token: Option<&str>,
        drive_id: Option<&str>,
        file_fields: &str,
        parent: Option<FileAccess<'_>>,
    ) -> Result<DriveFilePage, DriveError> {
        let fields = format!("nextPageToken,incompleteSearch,files({file_fields})");
        let mut request = self
            .http
            .get(self.files_url.clone())
            .query(&[("fields", fields)])
            .query(&[("pageSize", MAX_FILES_PAGE_SIZE)])
            .query(&[SUPPORTS_ALL_DRIVES]);
        if let Some(query) = query {
            request = request.query(&[("q", query)]);
        }
        if let Some(token) = page_token {
            request = request.query(&[("pageToken", token)]);
        }
        if let Some(id) = drive_id {
            request = request.query(&[
                ("corpora", "drive"),
                ("driveId", id),
                ("includeItemsFromAllDrives", "true"),
            ]);
        }
        self.json(with_resource_keys(request, parent)?).await
    }

    pub async fn metadata(&self, file_id: &str) -> Result<DriveFile, DriveError> {
        self.file_metadata(FileAccess::unkeyed(file_id), FILE_FIELDS)
            .await
    }

    async fn file_metadata<T: DeserializeOwned>(
        &self,
        file: FileAccess<'_>,
        fields: &str,
    ) -> Result<T, DriveError> {
        let request = self
            .http
            .get(self.file_url(file.id, false)?)
            .query(&[("fields", fields), SUPPORTS_ALL_DRIVES]);
        self.json(with_resource_keys(request, [file])?).await
    }

    async fn update_location(
        &self,
        file: FileAccess<'_>,
        name: Option<&str>,
        old: FileAccess<'_>,
        new: FileAccess<'_>,
    ) -> Result<DriveFile, DriveError> {
        let body = name.map_or_else(
            || serde_json::json!({}),
            |name| serde_json::json!({"name": name}),
        );
        let changed = old.id != new.id;
        let keys = [
            Some(file),
            (changed || new.key.is_none()).then_some(old),
            (changed || new.key.is_some()).then_some(new),
        ];
        self.update_file(
            file.id,
            MOVE_FIELDS,
            body,
            changed.then_some(new.id),
            changed.then_some(old.id),
            keys.into_iter().flatten(),
        )
        .await
    }

    async fn update_file<'a, T: DeserializeOwned>(
        &self,
        id: &str,
        fields: &str,
        body: serde_json::Value,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
        keys: impl IntoIterator<Item = FileAccess<'a>>,
    ) -> Result<T, DriveError> {
        let mut request = self
            .http
            .patch(self.file_url(id, false)?)
            .query(&[("fields", fields), SUPPORTS_ALL_DRIVES]);
        if let Some(parent) = add_parent {
            request = request.query(&[("addParents", parent)]);
        }
        if let Some(parent) = remove_parent {
            request = request.query(&[("removeParents", parent)]);
        }
        self.json(with_resource_keys(request.json(&body), keys)?)
            .await
    }

    /// Moves one exact file ID to Drive's reversible trash; this never permanently deletes.
    pub async fn trash_file(&self, file_id: &str) -> Result<(), DriveError> {
        self.trash(FileAccess::unkeyed(file_id), None).await
    }

    async fn trash(
        &self,
        file: FileAccess<'_>,
        parent: Option<FileAccess<'_>>,
    ) -> Result<(), DriveError> {
        let updated: DriveFile = self
            .update_file(
                file.id,
                WRITE_FIELDS,
                serde_json::json!({"trashed": true}),
                None,
                None,
                std::iter::once(file).chain(parent),
            )
            .await?;
        if updated.id != file.id || !updated.trashed {
            return Err(DriveError::Client);
        }
        Ok(())
    }

    async fn set_move_source_trash(
        &self,
        file: FileAccess<'_>,
        trashed: bool,
        parent: FileAccess<'_>,
        reattach: bool,
    ) -> Result<MoveSourceMetadata, DriveError> {
        self.update_file(
            file.id,
            MOVE_SOURCE_FIELDS,
            serde_json::json!({"trashed": trashed}),
            reattach.then_some(parent.id),
            None,
            [file, parent],
        )
        .await
    }

    async fn create_folder(
        &self,
        parent: FileAccess<'_>,
        name: &str,
    ) -> Result<DriveFile, DriveError> {
        let request = self.http
            .post(self.files_url.clone())
            .query(&[("fields", WRITE_FIELDS), SUPPORTS_ALL_DRIVES])
            .json(&serde_json::json!({"name": name, "parents": [parent.id], "mimeType": FOLDER_MIME_TYPE}));
        self.json(with_resource_keys(request, [parent])?).await
    }

    // Keep one chunk in memory and never send the final chunk until EOF is verified.
    // An unexpected acknowledgement (including a partial write) fails the session rather
    // than skipping bytes or retrying a request that might already have committed.
    async fn upload(
        &self,
        parent: FileAccess<'_>,
        name: &str,
        existing: Option<FileAccess<'_>>,
        mut source: Pin<Box<dyn AsyncRead + Send>>,
        length: u64,
    ) -> Result<DriveFile, DriveError> {
        let mime = name
            .rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty())
            .and_then(|(_, extension)| mime_guess::from_ext(extension).first())
            .filter(|mime| !native_mime(mime.as_ref()))
            .unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM);
        let mut url = self.files_url.clone();
        url.set_path(UPLOAD_PATH);
        let (method, metadata) = if let Some(FileAccess { id, .. }) = existing {
            validate_file_id(id)?;
            url.path_segments_mut()
                .map_err(|_| DriveError::Client)?
                .push(id);
            (Method::PATCH, serde_json::json!({}))
        } else {
            (
                Method::POST,
                serde_json::json!({"name": name, "parents": [parent.id]}),
            )
        };
        let response = self
            .send(with_resource_keys(
                self.http
                    .request(method, url.clone())
                    .query(&[
                        ("uploadType", "resumable"),
                        ("fields", WRITE_FIELDS),
                        SUPPORTS_ALL_DRIVES,
                    ])
                    .header("X-Upload-Content-Type", mime.as_ref())
                    .header("X-Upload-Content-Length", length)
                    .json(&metadata),
                existing.into_iter().chain([parent]),
            )?)
            .await?;
        if !matches!(response.status(), StatusCode::OK | StatusCode::CREATED) {
            return Err(DriveError::Status(response.status()));
        }
        let session = upload_session(&url, &response)?;
        drop(response);

        let budget = MemoryBudget::global();
        let mut offset = 0;
        loop {
            let chunk_len = (length - offset).min(self.limits.upload_chunk_bytes as u64) as usize;
            let _permit = if chunk_len == 0 {
                None
            } else {
                Some(
                    budget
                        .acquire(chunk_len)
                        .await
                        .ok_or(DriveError::UploadMemory)?,
                )
            };
            let mut chunk = Vec::new();
            chunk
                .try_reserve_exact(chunk_len)
                .map_err(|_| DriveError::UploadMemory)?;
            chunk.resize(chunk_len, 0);
            source.read_exact(&mut chunk).await.map_err(|err| {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    DriveError::UploadLength
                } else {
                    DriveError::UploadSource
                }
            })?;
            let next = offset + chunk_len as u64;
            if next == length
                && source
                    .read(&mut [0])
                    .await
                    .map_err(|_| DriveError::UploadSource)?
                    != 0
            {
                return Err(DriveError::UploadLength);
            }

            let mut request = self
                .http
                .put(session.clone())
                .header(header::CONTENT_TYPE, mime.as_ref())
                .header(header::CONTENT_LENGTH, chunk_len)
                .body(chunk);
            let content_range = if chunk_len == 0 {
                // Drive uses this special range for a zero-byte media upload.
                format!("bytes */{length}")
            } else {
                format!("bytes {offset}-{}/{length}", next - 1)
            };
            request = request.header(header::CONTENT_RANGE, content_range);
            let response = self.send_authorized(request).await?;
            match response.status() {
                StatusCode::OK | StatusCode::CREATED if next == length => {
                    return self.response_json(response).await;
                }
                StatusCode::PERMANENT_REDIRECT
                    if next < length && acknowledged(&response) == Some(next) =>
                {
                    offset = next;
                }
                StatusCode::OK | StatusCode::CREATED | StatusCode::PERMANENT_REDIRECT => {
                    return Err(DriveError::InvalidUploadResponse);
                }
                status => return Err(DriveError::Status(status)),
            }
        }
    }

    /// Downloads stored binary content (`files.get?alt=media`) and reports the media body length if known.
    pub async fn download(&self, file_id: &str) -> Result<(DriveStream, Option<u64>), DriveError> {
        self.download_file(FileAccess::unkeyed(file_id)).await
    }

    async fn download_file(
        &self,
        file: FileAccess<'_>,
    ) -> Result<(DriveStream, Option<u64>), DriveError> {
        let response = self.send(self.media_request(file)?).await?;
        let content_length = full_response_length(&response)?;
        Ok((response_stream(response), content_length))
    }

    /// Downloads a single byte range of stored binary content and reports the range served.
    pub async fn download_range(
        &self,
        file_id: &str,
        range: ByteRange,
    ) -> Result<(DriveStream, ByteRange), DriveError> {
        self.download_file_range(FileAccess::unkeyed(file_id), range)
            .await
    }

    async fn download_file_range(
        &self,
        file: FileAccess<'_>,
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
                self.media_request(file)?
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

    fn media_request(&self, file: FileAccess<'_>) -> Result<RequestBuilder, DriveError> {
        with_resource_keys(
            self.http
                .get(self.file_url(file.id, false)?)
                .query(&[("alt", "media"), SUPPORTS_ALL_DRIVES]),
            [file],
        )
    }

    /// Streams a full Workspace export in the requested MIME type with its length, if known.
    /// The caller must check `capabilities.canDownload` before requesting an export.
    pub async fn export(
        &self,
        file_id: &str,
        mime_type: &str,
    ) -> Result<(DriveStream, Option<u64>), DriveError> {
        self.export_file(FileAccess::unkeyed(file_id), mime_type)
            .await
    }

    async fn export_file(
        &self,
        file: FileAccess<'_>,
        mime_type: &str,
    ) -> Result<(DriveStream, Option<u64>), DriveError> {
        let url = self.file_url(file.id, true)?;
        let request = self.http.get(url).query(&[("mimeType", mime_type)]);
        let response = self.send(with_resource_keys(request, [file])?).await?;
        let content_length = full_response_length(&response)?;
        if content_length.is_some_and(|length| length > EXPORT_MAX_BYTES) {
            return Err(DriveError::ExportTooLarge);
        }
        let body = stream::try_unfold(
            (response_stream(response), EXPORT_MAX_BYTES),
            |(mut body, remaining)| async move {
                let Some(chunk) = body.try_next().await? else {
                    return Ok(None);
                };
                let remaining = remaining
                    .checked_sub(chunk.len() as u64)
                    .ok_or(DriveError::ExportTooLarge)?;
                Ok(Some((chunk, (body, remaining))))
            },
        );
        Ok((Box::pin(body), content_length))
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

    async fn send_authorized(&self, request: RequestBuilder) -> Result<Response, DriveError> {
        let authorization = {
            let token = self.token_provider.access_token().await?;
            bearer_header(&token)?
        };
        let request = request.header(AUTHORIZATION, authorization);
        self.token_provider.ensure_request_admission()?;
        request.send().await.map_err(DriveError::transport)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, DriveError> {
        let response = self.send_authorized(request).await?;
        if !response.status().is_success() {
            return Err(DriveError::Status(response.status()));
        }
        Ok(response)
    }

    async fn json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, DriveError> {
        self.response_json(self.send(request).await?).await
    }

    async fn response_json<T: DeserializeOwned>(
        &self,
        mut response: Response,
    ) -> Result<T, DriveError> {
        if response
            .content_length()
            .is_some_and(|n| n > self.limits.max_json_bytes as u64)
        {
            return Err(DriveError::JsonTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(DriveError::transport)? {
            if chunk.len() > self.limits.max_json_bytes - body.len() {
                return Err(DriveError::JsonTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| DriveError::InvalidJson)
    }
}

fn single_header(response: &Response, name: header::HeaderName) -> Option<&str> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn upload_session(initiation: &Url, response: &Response) -> Result<Url, DriveError> {
    let invalid = DriveError::InvalidUploadSession;
    let location = single_header(response, header::LOCATION).ok_or(invalid)?;
    let url = Url::parse(location).map_err(|_| invalid)?;
    let (_, rest) = location.split_once("://").ok_or(invalid)?;
    let (authority, _) = rest.split_once('/').ok_or(invalid)?;
    let (raw_path, query) = rest[authority.len()..].split_once('?').ok_or(invalid)?;
    // Check the raw authority and path as well: URL parsing can normalize away empty
    // userinfo and dot segments. Do not decode or rebuild the session query.
    if url.origin() != initiation.origin()
        || authority.contains(['@', '\\'])
        || url.fragment().is_some()
        || raw_path != url.path()
        || (raw_path != UPLOAD_PATH && raw_path != initiation.path())
        || query.is_empty()
        || url.query() != Some(query)
    {
        return Err(invalid);
    }
    Ok(url)
}

fn acknowledged(response: &Response) -> Option<u64> {
    let end = single_header(response, header::RANGE)?.strip_prefix("bytes=0-")?;
    decimal(end)?.checked_add(1)
}

fn native_mime(mime: &str) -> bool {
    mime.get(..NATIVE_MIME_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(NATIVE_MIME_PREFIX))
}

fn full_response_length(response: &Response) -> Result<Option<u64>, DriveError> {
    if response.status() != StatusCode::OK || response.headers().contains_key(header::CONTENT_RANGE)
    {
        return Err(DriveError::InvalidMediaResponse);
    }
    Ok(response.content_length())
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
    let (unit, value) = single_header(response, header::CONTENT_RANGE)?.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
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
