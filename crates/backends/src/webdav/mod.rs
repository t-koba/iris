//! In-memory, HTTPS-only WebDAV connection scoped to one collection.

#[cfg(test)]
mod loopback;
mod multistatus;
mod path;
mod stream;
#[cfg(test)]
mod tests;

pub use path::WebDavBaseUrl;

use async_trait::async_trait;
use base64::{prelude::BASE64_STANDARD, Engine};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::{
    capability::CapabilitySet,
    error::{AuthErrorDetail, BackendError, NetworkErrorDetail},
    list::{EntryNameOnly, EntryWithMeta, ListCursor, ListPage, ListedEntry},
    metadata::{is_strong_http_etag, MetadataLevel, MetadataResult},
    object::{BackendId, ObjectKey, ObjectRef, StableId},
    operation::{OperationKind, OperationTicket, TicketId, WriteOutcome},
    options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions},
    progress::ByteRange,
    read_handle::ReadHandle,
    session::BackendSession,
};
use multistatus::Propfind;
use path::{DavPath, Segment};
use reqwest::{header, Client, ClientBuilder, Method, RequestBuilder, Response, StatusCode};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::AsyncRead,
    sync::{Mutex, OnceCell, OwnedMutexGuard},
};

/// HTTP Basic (including app passwords) or Bearer credentials, never serialized or logged.
/// Authentication is attached only to requests within the adapter's validated HTTPS base.
pub struct WebDavCredentials(header::HeaderValue);

impl WebDavCredentials {
    pub fn basic(username: &str, password: &str) -> Result<Self, BackendError> {
        if username.is_empty()
            || username.contains(':')
            || username
                .chars()
                .chain(password.chars())
                .any(char::is_control)
        {
            return Err(invalid_input("invalid WebDAV Basic credentials"));
        }
        Self::authorization(&format!(
            "Basic {}",
            BASE64_STANDARD.encode(format!("{username}:{password}"))
        ))
    }

    pub fn bearer(token: &str) -> Result<Self, BackendError> {
        let data = token.trim_end_matches('=');
        if data.is_empty()
            || !data
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
        {
            return Err(invalid_input("invalid WebDAV Bearer token"));
        }
        Self::authorization(&format!("Bearer {token}"))
    }

    fn authorization(value: &str) -> Result<Self, BackendError> {
        let mut header = header::HeaderValue::from_str(value)
            .map_err(|_| invalid_input("invalid WebDAV credentials"))?;
        header.set_sensitive(true);
        Ok(Self(header))
    }
}

enum CredentialSource {
    Fixed(WebDavCredentials),
    Lazy {
        load: Arc<dyn Fn() -> Result<WebDavCredentials, BackendError> + Send + Sync>,
        cached: OnceCell<WebDavCredentials>,
    },
}

impl CredentialSource {
    async fn get(&self) -> Result<&WebDavCredentials, BackendError> {
        match self {
            Self::Fixed(credentials) => Ok(credentials),
            Self::Lazy { load, cached } => {
                cached
                    .get_or_try_init(|| async {
                        let load = Arc::clone(load);
                        tokio::task::spawn_blocking(move || load())
                            .await
                            .map_err(|_| {
                                BackendError::Internal(Box::new(io::Error::other(
                                    "WebDAV credential loader did not complete",
                                )))
                            })?
                    })
                    .await
            }
        }
    }
}

/// Per-connection resource limits. An oversized listing fails instead of returning partial data.
#[derive(Clone, Copy)]
pub struct WebDavLimits {
    /// Maximum bytes in a PROPFIND response (default 8 MiB).
    pub max_multistatus_bytes: usize,
    /// Maximum XML elements in a PROPFIND response (default 128 Ki elements).
    pub max_multistatus_elements: usize,
    /// Total PROPFIND request budget, including the body (default 60 s).
    pub propfind_timeout: Duration,
    /// Connect/read idle timeout and total OPTIONS budget (default 30 s), not a transfer deadline.
    pub idle_timeout: Duration,
}

impl Default for WebDavLimits {
    fn default() -> Self {
        Self {
            max_multistatus_bytes: 8 * 1024 * 1024,
            max_multistatus_elements: 128 * 1024,
            propfind_timeout: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(30),
        }
    }
}

const RANGE: u8 = 1;
const COPY: u8 = 2;
const MOVE: u8 = 4;
const ETAG: u8 = 8;

/// WebDAV class 1 operations. Fail-on-conflict relies on the server enforcing the
/// HTTP/WebDAV precondition carried by the mutation itself; there is no stat-then-write fallback.
/// Direct adapter calls reject Skip and auto-rename: the adapter cannot report a skipped no-op
/// or safely replay a streamed PUT at a second name. The transfer UI resolves those choices first.
/// PUT streams directly to the destination without rollback.
pub struct WebDavAdapter {
    backend_id: BackendId,
    base: WebDavBaseUrl,
    credentials: CredentialSource,
    client: Client,
    limits: WebDavLimits,
    observed: Arc<AtomicU8>,
    options_probed: Arc<Mutex<bool>>,
    next_ticket: AtomicU64,
}

impl WebDavAdapter {
    /// `backend_id` must uniquely identify this connection among the application's backends.
    /// Uses reqwest's configured environment proxies (such as `HTTPS_PROXY`) by default.
    pub fn new(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        credentials: WebDavCredentials,
    ) -> Result<Self, BackendError> {
        Self::with_limits(backend_id, base, credentials, WebDavLimits::default())
    }

    pub fn with_limits(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        credentials: WebDavCredentials,
        limits: WebDavLimits,
    ) -> Result<Self, BackendError> {
        Self::build(
            backend_id,
            base,
            CredentialSource::Fixed(credentials),
            limits,
            Client::builder(),
        )
    }

    /// Load credentials on a blocking worker before the first HTTP request.
    /// Success is kept in memory for this adapter; loader errors are returned as-is and
    /// retried on the next request. The loader must not include sensitive data in its errors.
    pub fn with_credential_loader(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        load: impl Fn() -> Result<WebDavCredentials, BackendError> + Send + Sync + 'static,
    ) -> Result<Self, BackendError> {
        Self::build_with_credential_loader(backend_id, base, load, Client::builder())
    }

    #[cfg(feature = "webdav-test-support")]
    #[doc(hidden)]
    pub fn with_credential_loader_for_test(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        load: impl Fn() -> Result<WebDavCredentials, BackendError> + Send + Sync + 'static,
        builder: ClientBuilder,
    ) -> Result<Self, BackendError> {
        Self::build_with_credential_loader(backend_id, base, load, builder)
    }

    fn build_with_credential_loader(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        load: impl Fn() -> Result<WebDavCredentials, BackendError> + Send + Sync + 'static,
        builder: ClientBuilder,
    ) -> Result<Self, BackendError> {
        Self::build(
            backend_id,
            base,
            CredentialSource::Lazy {
                load: Arc::new(load),
                cached: OnceCell::new(),
            },
            WebDavLimits::default(),
            builder,
        )
    }

    fn build(
        backend_id: BackendId,
        base: WebDavBaseUrl,
        credentials: CredentialSource,
        limits: WebDavLimits,
        builder: ClientBuilder,
    ) -> Result<Self, BackendError> {
        if limits.max_multistatus_bytes == 0
            || limits.max_multistatus_elements == 0
            || limits.propfind_timeout.is_zero()
            || limits.idle_timeout.is_zero()
        {
            return Err(invalid_input("WebDAV limits must be positive"));
        }
        crate::ensure_tls_crypto_provider();
        let client = builder
            .tls_backend_rustls()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(limits.idle_timeout)
            .read_timeout(limits.idle_timeout)
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            backend_id,
            base,
            credentials,
            client,
            limits,
            observed: Arc::new(AtomicU8::new(0)),
            options_probed: Arc::new(Mutex::new(false)),
            next_ticket: AtomicU64::new(1),
        })
    }

    /// Refer to a decoded, slash-separated relative path. The empty path is the base
    /// collection. A suffix slash explicitly addresses a collection; '%' is literal.
    pub fn object(&self, path: &str) -> Result<ObjectRef, BackendError> {
        let path = DavPath::from_names(path)
            .ok_or_else(|| invalid_input("invalid WebDAV relative path"))?;
        Ok(self.make_object(&path))
    }

    /// Construct a destination relative to an existing object's exact DAV path.
    pub fn child(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        Ok(self.make_child(&self.child_path(parent, name)?, parent))
    }

    fn child_path(&self, parent: &ObjectRef, name: &str) -> Result<DavPath, BackendError> {
        let mut path = self.object_path(parent)?;
        path.segments.push(
            Segment::from_name(name).ok_or_else(|| invalid_input("invalid WebDAV child name"))?,
        );
        path.collection = false;
        Ok(path)
    }

    fn make_child(&self, path: &DavPath, parent: &ObjectRef) -> ObjectRef {
        let mut child = self.make_object(path);
        child.parent_stable_id = Some(parent.key.stable_id.clone());
        child
    }

    fn make_object(&self, path: &DavPath) -> ObjectRef {
        let wire = path.wire();
        let parent_stable_id = if path.segments.is_empty() {
            None
        } else {
            let (parent, _) = wire
                .trim_end_matches('/')
                .rsplit_once('/')
                .unwrap_or(("", ""));
            Some(StableId(if parent.is_empty() {
                String::new()
            } else {
                format!("{parent}/")
            }))
        };
        ObjectRef {
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(wire),
            },
            parent_stable_id,
            display_path: path.display(),
            context: None,
            local_path_is_lossy: false,
        }
    }

    fn object_path(&self, object: &ObjectRef) -> Result<DavPath, BackendError> {
        object.ensure_operable()?;
        if object.key.backend_id != self.backend_id {
            return Err(invalid_input("object belongs to another WebDAV connection"));
        }
        DavPath::from_wire(&object.key.stable_id.0)
            .ok_or_else(|| invalid_input("invalid WebDAV object key"))
    }

    fn mutable_path(&self, object: &ObjectRef) -> Result<DavPath, BackendError> {
        let path = self.object_path(object)?;
        if path.segments.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "mutate the WebDAV connection root",
            });
        }
        Ok(path)
    }

    async fn request(
        &self,
        method: &'static str,
        path: &DavPath,
    ) -> Result<RequestBuilder, BackendError> {
        Ok(self.authenticated_request(method, path, self.credentials.get().await?))
    }

    fn authenticated_request(
        &self,
        method: &'static str,
        path: &DavPath,
        credentials: &WebDavCredentials,
    ) -> RequestBuilder {
        self.client
            .request(
                Method::from_bytes(method.as_bytes()).expect("static HTTP method"),
                self.base.url(path),
            )
            .header(header::AUTHORIZATION, credentials.0.clone())
            .header(header::ACCEPT_ENCODING, "identity")
    }

    async fn propfind(&self, object: &ObjectRef, listing: bool) -> Result<Propfind, BackendError> {
        let mut path = self.object_path(object)?;
        path.collection |= listing || path.segments.is_empty();
        let response = send(
            self.request("PROPFIND", &path)
                .await?
                .header("Depth", if listing { "1" } else { "0" })
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .timeout(self.limits.propfind_timeout)
                .body(multistatus::PROPERTIES),
            object,
            "PROPFIND",
            &[StatusCode::MULTI_STATUS],
        )
        .await?;
        stream::ensure_identity(&response)?;
        let body = stream::bounded_body(response, self.limits.max_multistatus_bytes).await?;
        let (own, children) = multistatus::parse(self, object, &path, listing, &body)?;
        if own.etag.is_some() || children.iter().any(|(_, child)| child.etag.is_some()) {
            self.observed.fetch_or(ETAG, Relaxed);
        }
        Ok((own, children))
    }

    fn options_probe(
        &self,
        mut probed: OwnedMutexGuard<bool>,
        credentials: &WebDavCredentials,
    ) -> impl Future<Output = Result<(), BackendError>> + 'static {
        let path = DavPath::default();
        let root = self.make_object(&path);
        let request = self
            .authenticated_request("OPTIONS", &path, credentials)
            .timeout(self.limits.idle_timeout);
        let observed = Arc::clone(&self.observed);
        async move {
            let response = request.send().await.map_err(transport_error)?;
            match response.status() {
                StatusCode::OK | StatusCode::NO_CONTENT => {
                    let mut flags = 0;
                    if tokens(&response, header::ALLOW).any(|v| v == "MOVE") {
                        flags |= MOVE;
                    }
                    if tokens(&response, header::ALLOW).any(|v| v == "COPY") {
                        flags |= COPY;
                    }
                    if stream::advertises_ranges(&response) {
                        flags |= RANGE;
                    }
                    observed.fetch_or(flags, Relaxed);
                }
                StatusCode::FORBIDDEN
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::NOT_IMPLEMENTED => {}
                status => return Err(status_error(status, &root, "OPTIONS")),
            }
            *probed = true;
            Ok(())
        }
    }

    async fn propfind_for_access(
        &self,
        object: &ObjectRef,
        listing: bool,
    ) -> Result<Propfind, BackendError> {
        let result = self.propfind(object, listing).await?;
        if let CredentialSource::Lazy { cached, .. } = &self.credentials {
            // Successful PROPFIND already loaded credentials. Never queue behind a probe:
            // if it fails, only a later access should retry it.
            if let (Some(credentials), Ok(probed)) = (
                cached.get(),
                Arc::clone(&self.options_probed).try_lock_owned(),
            ) {
                if !*probed {
                    tokio::spawn(self.options_probe(probed, credentials));
                }
            }
        }
        Ok(result)
    }

    fn ticket(&self, kind: OperationKind) -> OperationTicket {
        OperationTicket {
            id: TicketId(self.next_ticket.fetch_add(1, Relaxed)),
            kind,
        }
    }

    async fn put_request(
        &self,
        dst: &ObjectRef,
        conflict: ConflictResolution,
    ) -> Result<(RequestBuilder, &'static [StatusCode]), BackendError> {
        let overwrite = overwrite(conflict)?;
        let path = self.mutable_path(dst)?;
        if path.collection {
            return Err(invalid_input("cannot PUT to a WebDAV collection URL"));
        }
        let request = self.request("PUT", &path).await?;
        Ok(if overwrite {
            (
                request,
                &[StatusCode::CREATED, StatusCode::OK, StatusCode::NO_CONTENT],
            )
        } else {
            // A successful create-only PUT must not report that it updated an existing object.
            (
                request.header(header::IF_NONE_MATCH, "*"),
                &[StatusCode::CREATED],
            )
        })
    }

    async fn relocate(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        conflict: ConflictResolution,
        kind: OperationKind,
    ) -> Result<OperationTicket, BackendError> {
        let overwrite = overwrite(conflict)?;
        let source = self.mutable_path(src)?;
        let target = self.mutable_path(dst)?;
        // Overwriting an ancestor could delete the source. Compare decoded names because
        // some servers treat raw and escaped reserved pchars as aliases.
        if source
            .segments
            .iter()
            .zip(&target.segments)
            .all(|(a, b)| a.name == b.name)
        {
            return Err(invalid_input("WebDAV source and destination paths overlap"));
        }
        let (method, capability) = if matches!(kind, OperationKind::Move) {
            ("MOVE", MOVE)
        } else {
            ("COPY", COPY)
        };
        let response = self
            .request(method, &source)
            .await?
            .header("Destination", self.base.url(&target).as_str())
            .header("Overwrite", if overwrite { "T" } else { "F" })
            .send()
            .await
            .map_err(transport_error)?;
        match response.status() {
            StatusCode::CREATED => {
                self.observed.fetch_or(capability, Relaxed);
            }
            StatusCode::NO_CONTENT if overwrite => {
                self.observed.fetch_or(capability, Relaxed);
            }
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
                self.observed.fetch_and(!capability, Relaxed);
                return Err(status_error(response.status(), src, method));
            }
            status => {
                let object = if status == StatusCode::PRECONDITION_FAILED {
                    dst
                } else {
                    src
                };
                return Err(status_error(status, object, method));
            }
        }
        Ok(self.ticket(kind))
    }
}

#[async_trait]
impl BackendAdapter for WebDavAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let root = self.object("")?;
        if !self.propfind(&root, false).await?.0.is_dir {
            return Err(invalid_data("WebDAV base URL is not a collection"));
        }
        let probed = Arc::clone(&self.options_probed).lock_owned().await;
        if !*probed {
            self.options_probe(probed, self.credentials.get().await?)
                .await?;
        }
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: "WebDAV".to_owned(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        if cursor.is_some() {
            return Err(BackendError::Unsupported {
                operation: "WebDAV listing cursors",
            });
        }
        let (_, children) = self.propfind_for_access(dir, true).await?;
        let entries = children
            .into_iter()
            .map(|(path, meta)| {
                let object_ref = self.make_child(&path, dir);
                let name = path.segments.last().expect("validated child").name.clone();
                ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref,
                        name,
                        is_dir: meta.is_dir,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size: meta.size,
                    mtime: meta.mtime,
                    ctime: meta.ctime,
                })
            })
            .collect();
        Ok(ListPage {
            entries,
            next_cursor: None,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        Ok(self.propfind_for_access(object, false).await?.0)
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let path = self.object_path(object)?;
        let request = self.request("GET", &path).await?;
        stream::read(self, request, object, range, None).await
    }

    async fn read_with_etag(
        &self,
        object: &ObjectRef,
        etag: &str,
    ) -> Result<ReadHandle, BackendError> {
        if !is_strong_http_etag(etag) {
            return Err(invalid_input(
                "conditional WebDAV reads require a strong entity tag",
            ));
        }
        let path = self.object_path(object)?;
        let request = self
            .request("GET", &path)
            .await?
            .header(header::IF_MATCH, etag);
        stream::read(self, request, object, None, Some(etag)).await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let (request, expected) = self.put_request(dst, on_conflict).await?;
        send(request.body(data), dst, "PUT", expected).await?;
        Ok(self.ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let (mut request, expected) = self.put_request(dst, on_conflict).await?;
        if let Some(length) = content_length {
            request = request.header(header::CONTENT_LENGTH, length);
        }
        let (body, done) = stream::upload_body(reader, content_length).await?;
        send(request.body(body), dst, "PUT", expected).await?;
        if !done.load(Relaxed) {
            return Err(invalid_data(
                "WebDAV server completed PUT before the upload ended",
            ));
        }
        Ok(self.ticket(OperationKind::Copy).into())
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let mut path = self.child_path(parent, name)?;
        path.collection = true;
        let child = self.make_child(&path, parent);
        send(
            self.request("MKCOL", &path).await?,
            &child,
            "MKCOL",
            &[StatusCode::CREATED],
        )
        .await?;
        Ok(child)
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        if !matches!(mode, DeleteMode::Permanent) {
            return Err(BackendError::Unsupported {
                operation: "WebDAV trash",
            });
        }
        let path = self.mutable_path(object)?;
        send(
            self.request("DELETE", &path).await?,
            object,
            "DELETE",
            &[StatusCode::OK, StatusCode::NO_CONTENT],
        )
        .await?;
        Ok(self.ticket(OperationKind::Delete))
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.relocate(src, dst, options.on_conflict, OperationKind::Copy)
            .await
    }

    fn object_ref_for_child(
        &self,
        parent: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.child(parent, name).map(Some)
    }

    fn object_ref_for_relative_path(
        &self,
        relative_path: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.object(relative_path).map(Some)
    }

    fn rename_destination(
        &self,
        source: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        let mut path = self.mutable_path(source)?;
        path.segments.pop();
        path.segments.push(
            Segment::from_name(name).ok_or_else(|| invalid_input("invalid WebDAV child name"))?,
        );
        Ok(Some(self.make_object(&path)))
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.relocate(src, dst, options.on_conflict, OperationKind::Move)
            .await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        _level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        self.stat(object).await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        Ok(StableId(self.object_path(object)?.wire()))
    }

    fn capabilities(&self) -> CapabilitySet {
        // Optional features aren't inferred from the scheme alone. Use server advertisements
        // or successful operations; availability still varies by resource and permissions.
        let flags = self.observed.load(Relaxed);
        CapabilitySet {
            can_range_read: flags & RANGE != 0,
            can_rename: flags & MOVE != 0,
            can_server_side_copy: flags & COPY != 0,
            can_permanently_delete: true,
            can_etag: flags & ETAG != 0,
            ..CapabilitySet::default()
        }
    }
}

fn overwrite(conflict: ConflictResolution) -> Result<bool, BackendError> {
    match conflict {
        ConflictResolution::Fail => Ok(false),
        ConflictResolution::Overwrite => Ok(true),
        // OperationTicket has no skipped outcome; reporting success could delete the source
        // in a client-relayed move. Direct adapter calls also cannot choose another name; UI
        // transfers resolve these choices first and invoke the adapter at the exact destination.
        ConflictResolution::Skip | ConflictResolution::Rename => Err(BackendError::Unsupported {
            operation: "WebDAV skip or auto-rename on conflict",
        }),
    }
}

fn tokens(response: &Response, name: header::HeaderName) -> impl Iterator<Item = &str> {
    response
        .headers()
        .get_all(name)
        .into_iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(',').map(str::trim))
}

async fn send(
    request: RequestBuilder,
    object: &ObjectRef,
    operation: &'static str,
    expected: &[StatusCode],
) -> Result<Response, BackendError> {
    let response = request.send().await.map_err(transport_error)?;
    if !expected.contains(&response.status()) {
        return Err(status_error(response.status(), object, operation));
    }
    Ok(response)
}

fn status_error(status: StatusCode, object: &ObjectRef, operation: &'static str) -> BackendError {
    match status {
        StatusCode::UNAUTHORIZED => BackendError::Auth(AuthErrorDetail {
            message: "WebDAV credentials rejected".into(),
            is_token_expired: false,
        }),
        StatusCode::FORBIDDEN => BackendError::PermissionDenied {
            object: Box::new(object.clone()),
            operation,
        },
        StatusCode::NOT_FOUND | StatusCode::GONE => BackendError::NotFound {
            object: Box::new(object.clone()),
        },
        StatusCode::PRECONDITION_FAILED if matches!(operation, "PUT" | "COPY" | "MOVE") => {
            BackendError::Conflict {
                object: Box::new(object.clone()),
            }
        }
        StatusCode::METHOD_NOT_ALLOWED if operation == "MKCOL" => BackendError::Conflict {
            object: Box::new(object.clone()),
        }, // RFC 4918: mapped URL
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            BackendError::Unsupported { operation }
        }
        StatusCode::CONFLICT if matches!(operation, "PUT" | "MKCOL" | "COPY" | "MOVE") => {
            invalid_data("WebDAV destination parent or server constraint conflict (HTTP 409)")
        }
        StatusCode::LOCKED => invalid_data("WebDAV resource is locked (HTTP 423)"),
        StatusCode::INSUFFICIENT_STORAGE => BackendError::StorageFull,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
            BackendError::Network(NetworkErrorDetail {
                message: format!("WebDAV service unavailable (HTTP {})", status.as_u16()),
                is_timeout: status == StatusCode::GATEWAY_TIMEOUT,
            })
        }
        StatusCode::RANGE_NOT_SATISFIABLE => invalid_input("WebDAV byte range is not satisfiable"),
        StatusCode::MULTI_STATUS => {
            invalid_data("WebDAV mutation returned Multi-Status; it may have partially completed")
        }
        _ if status.is_redirection() => invalid_data("WebDAV redirects are not followed"),
        _ => invalid_data(format!(
            "unexpected WebDAV {operation} status {}",
            status.as_u16()
        )),
    }
}

fn transport_error(error: reqwest::Error) -> BackendError {
    // Do not copy transport details, response bodies, or URLs into diagnostics.
    BackendError::Network(NetworkErrorDetail {
        message: "WebDAV HTTP transport failed".into(),
        is_timeout: error.is_timeout(),
    })
}

fn decimal(value: &str) -> Option<u64> {
    if value.bytes().all(|b| b.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

fn invalid_input(message: &'static str) -> BackendError {
    BackendError::Internal(Box::new(io::Error::new(
        io::ErrorKind::InvalidInput,
        message,
    )))
}

fn invalid_data(message: impl Into<String>) -> BackendError {
    BackendError::Internal(Box::new(io::Error::new(
        io::ErrorKind::InvalidData,
        message.into(),
    )))
}
