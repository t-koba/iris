use super::super::*;
use futures_util::FutureExt;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use oauth::DriveScope;
use std::{
    collections::HashMap,
    future::Future,
    net::Ipv4Addr,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

pub(super) const TOKEN: &str = "synthetic-drive-token";
pub(super) const FILES_PATH: &str = "/drive/v3/files";
pub(super) const PAGE_FIELDS: &str =
    "nextPageToken,incompleteSearch,files(id,name,mimeType,size,createdTime,modifiedTime,driveId,resourceKey,shortcutDetails(targetMimeType,targetResourceKey))";
pub(super) const ALL_DRIVES: (&str, &str) = ("supportsAllDrives", "true");
pub(super) const METADATA_QUERY: [(&str, &str); 2] = [("fields", FILE_FIELDS), ALL_DRIVES];
pub(super) const MEDIA_QUERY: [(&str, &str); 2] = [("alt", "media"), ALL_DRIVES];
pub(super) const WRITE_QUERY: [(&str, &str); 2] = [("fields", WRITE_FIELDS), ALL_DRIVES];

pub(super) async fn loopback(limits: DriveLimits) -> (DriveClient, TcpListener) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client = DriveClient::with_loopback(TOKEN, limits, listener.local_addr().unwrap()).unwrap();
    (client, listener)
}

struct TestTokenProvider {
    responses: &'static [Result<&'static str, DriveError>],
    next: AtomicUsize,
}

#[async_trait]
impl AccessTokenProvider for TestTokenProvider {
    async fn access_token(&self) -> Result<String, DriveError> {
        self.responses[self.next.fetch_add(1, Ordering::Relaxed)].map(str::to_owned)
    }
}

pub(super) async fn provider_loopback(
    responses: &'static [Result<&'static str, DriveError>],
) -> (DriveClient, TcpListener) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client = DriveClient::with_loopback_provider(
        TestTokenProvider {
            responses,
            next: AtomicUsize::new(0),
        },
        DriveLimits::default(),
        listener.local_addr().unwrap(),
    )
    .unwrap();
    (client, listener)
}

pub(super) async fn accept(
    listener: &TcpListener,
    path: &str,
    query: &[(&str, &str)],
) -> TcpStream {
    accept_request(listener, path, query, TOKEN, None).await
}

pub(super) async fn accept_request(
    listener: &TcpListener,
    path: &str,
    query: &[(&str, &str)],
    expected_token: &str,
    expected_range: Option<&str>,
) -> TcpStream {
    let (socket, url, headers) = request(listener, "GET", expected_token).await;
    assert_target(&url, path, query);
    assert_eq!(headers.get("range").map(String::as_str), expected_range);
    assert!(!headers.contains_key("x-goog-drive-resource-keys"));
    socket.into_inner()
}

pub(super) fn assert_target(url: &Url, path: &str, query: &[(&str, &str)]) {
    assert!(url.path() == path, "wrong request path");
    let mut actual = url.query_pairs();
    for &(key, value) in query {
        assert!(
            actual.next().is_some_and(|(k, v)| k == key && v == value),
            "wrong query parameter"
        );
    }
    assert!(actual.next().is_none(), "extra query parameter");
}

pub(super) async fn request(
    listener: &TcpListener,
    method: &str,
    expected_token: &str,
) -> (BufReader<TcpStream>, Url, HashMap<String, String>) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let (actual_method, target) = line
        .strip_suffix(" HTTP/1.1\r\n")
        .and_then(|line| line.split_once(' '))
        .expect("expected an HTTP request");
    assert!(actual_method == method, "wrong HTTP method");
    assert!(
        !target.contains(expected_token),
        "authorization leaked into request target"
    );
    let url = Url::parse(&format!("http://localhost{target}")).unwrap();

    let mut authorized = false;
    let mut headers = HashMap::new();
    loop {
        line.clear();
        assert!(socket.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').expect("expected a header");
        if name.eq_ignore_ascii_case("authorization") {
            assert!(!authorized, "duplicate Authorization header");
            assert!(
                value.trim().strip_prefix("Bearer ") == Some(expected_token),
                "wrong Authorization"
            );
            authorized = true;
        } else {
            assert!(
                !value.contains(expected_token),
                "authorization leaked into another header"
            );
            assert!(headers
                .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                .is_none());
        }
    }
    assert!(authorized, "missing Authorization header");
    (socket, url, headers)
}

pub(super) async fn bounded<A, B>(
    client: impl Future<Output = A>,
    server: impl Future<Output = B>,
) -> (A, B) {
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, server)
    })
    .await
    .expect("loopback exchange timed out")
}

pub(super) async fn reply(mut socket: TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

pub(super) async fn collect(mut stream: DriveStream) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = stream.try_next().await.unwrap() {
        body.extend_from_slice(&chunk);
    }
    body
}

pub(super) fn object(id: &str, display_path: &str) -> ObjectRef {
    ObjectRef {
        key: ObjectKey {
            backend_id: BackendId("fixture-drive".into()),
            stable_id: StableId(id.into()),
        },
        parent_stable_id: None,
        display_path: display_path.into(),
        context: None,
        local_path_is_lossy: false,
    }
}

pub(super) async fn adapter_loopback() -> (GoogleDriveAdapter, TcpListener) {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let adapter = GoogleDriveAdapter::new(client, BackendId("fixture-drive".into()));
    (adapter, listener)
}

pub(super) fn catalog_object(id: &str, path: &str) -> ObjectRef {
    let mut object = object(id, path);
    object.key.backend_id = BackendId("fixture-catalog".into());
    object
}

pub(super) async fn catalog_loopback() -> (GoogleDriveAdapter, TcpListener) {
    let (my, listener) = adapter_loopback().await;
    let id = catalog_object(SHARED_DRIVE_CATALOG_ROOT_ID, "")
        .key
        .backend_id;
    (
        my.shared_drive_catalog(id, DriveScope::FullDrive).unwrap(),
        listener,
    )
}

pub(super) async fn ordinary_folder(listener: &TcpListener, id: &str) {
    let mut url = Url::parse("http://localhost/drive/v3/files").unwrap();
    url.path_segments_mut().unwrap().push(id);
    shortcut_metadata(listener, url.path(), folder_metadata(id)).await;
}

pub(super) fn folder_metadata(id: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": "Physical folder", "mimeType": FOLDER, "trashed": false})
}

pub(super) const MEDIA_PATH: &str = "/drive/v3/files/file-id";
pub(super) const BINARY_MIME: &str = "application/octet-stream";
pub(super) const DRAWING_MIME: &str = "application/vnd.google-apps.drawing";

pub(super) async fn serve_read_metadata(listener: &TcpListener, id: &str, mime: &str) {
    let socket = accept(listener, MEDIA_PATH, &METADATA_QUERY).await;
    let body = serde_json::json!({"id": id, "name": "test.bin", "mimeType": mime, "size": "5"});
    reply(socket, 200, body.to_string().as_bytes()).await;
}

pub(super) async fn accept_media(listener: &TcpListener, range: Option<&str>) -> TcpStream {
    serve_read_metadata(listener, "file-id", BINARY_MIME).await;
    accept_request(listener, MEDIA_PATH, &MEDIA_QUERY, TOKEN, range).await
}

pub(super) async fn media_headers(socket: &mut TcpStream, status: u16, headers: &str) {
    let head = format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n");
    socket.write_all(head.as_bytes()).await.unwrap();
}

pub(super) const SHORTCUT_PATH: &str = "/drive/v3/files/alias-id";
pub(super) const SHORTCUT_TARGET_PATH: &str = "/drive/v3/files/target-id";

pub(super) fn shortcut() -> serde_json::Value {
    serde_json::json!({
        "id": "alias-id", "name": "Alias.bin", "mimeType": SHORTCUT_MIME_TYPE, "size": "999",
        "shortcutDetails": {"targetId": "target-id"}
    })
}

pub(super) async fn shortcut_metadata(
    listener: &TcpListener,
    path: &str,
    payload: serde_json::Value,
) {
    reply_json(accept(listener, path, &METADATA_QUERY).await, 200, payload).await;
}

pub(super) async fn parent_metadata(listener: &TcpListener, id: &str, payload: serde_json::Value) {
    let socket = accept(
        listener,
        &format!("{FILES_PATH}/{id}"),
        &[("fields", MOVE_METADATA_FIELDS), ALL_DRIVES],
    )
    .await;
    reply_json(socket, 200, payload).await;
}

pub(super) const FOLDER: &str = "application/vnd.google-apps.folder";

pub(super) const STANDARD_Q: &str =
    "'parent-id' in parents and trashed = false and name = 'sample.bin'";

pub(super) const SESSION_QUERY: &str = "upload_id=fixture%2f%2B+%2525&x=1&x=2";

pub(super) fn pending(parent: &str, path: &str) -> ObjectRef {
    destination(&format!("pending:fixture-drive:{path}"), parent, path)
}

pub(super) fn destination(id: &str, parent: &str, path: &str) -> ObjectRef {
    let mut dst = object(id, path);
    dst.parent_stable_id = Some(StableId(parent.into()));
    dst
}

pub(super) fn no_connection(listener: &TcpListener) {
    assert!(
        listener.accept().now_or_never().is_none(),
        "unexpected TCP connection"
    );
}

pub(super) async fn children(
    listener: &TcpListener,
    query: &str,
    token: Option<&str>,
    page: serde_json::Value,
) {
    children_in_corpus(listener, query, token, None, page).await;
}

pub(super) async fn children_in_corpus(
    listener: &TcpListener,
    query: &str,
    token: Option<&str>,
    drive_id: Option<&str>,
    page: serde_json::Value,
) {
    let mut params = vec![
        ("fields", PAGE_FIELDS),
        ("pageSize", "1000"),
        ALL_DRIVES,
        ("q", query),
    ];
    if let Some(token) = token {
        params.push(("pageToken", token));
    }
    if let Some(id) = drive_id {
        params.extend([
            ("corpora", "drive"),
            ("driveId", id),
            ("includeItemsFromAllDrives", "true"),
        ]);
    }
    let socket = accept(listener, FILES_PATH, &params).await;
    reply_json(socket, 200, page).await;
}

pub(super) fn file(id: &str, name: &str, mime: &str, parent: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": name, "mimeType": mime, "parents": [parent]})
}

pub(super) fn file_in_drive(
    id: &str,
    name: &str,
    mime: &str,
    parent: &str,
    drive_id: &str,
) -> serde_json::Value {
    let mut file = file(id, name, mime, parent);
    file["driveId"] = serde_json::json!(drive_id);
    file
}

pub(super) async fn reply_json(socket: TcpStream, status: u16, value: serde_json::Value) {
    reply(socket, status, value.to_string().as_bytes()).await;
}

pub(super) async fn request_json(
    mut socket: BufReader<TcpStream>,
    headers: &HashMap<String, String>,
    expected: serde_json::Value,
) -> TcpStream {
    assert_eq!(headers["content-type"], "application/json");
    let len: usize = headers["content-length"].parse().unwrap();
    assert!(len < 1024);
    let mut body = vec![0; len];
    socket.read_exact(&mut body).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        expected
    );
    socket.into_inner()
}

pub(super) async fn start_session(mut socket: TcpStream, listener: &TcpListener, path: &str) {
    let address = listener.local_addr().unwrap();
    media_headers(
        &mut socket,
        200,
        &format!("Content-Length: 0\r\nLocation: http://{address}{path}?{SESSION_QUERY}\r\n"),
    )
    .await;
}

pub(super) async fn chunk(
    listener: &TcpListener,
    path: &str,
    mime: &str,
    range: Option<&str>,
    expected: &[u8],
) -> TcpStream {
    let (mut socket, url, headers) = request(listener, "PUT", TOKEN).await;
    assert!(
        url.path() == path && url.query() == Some(SESSION_QUERY),
        "wrong upload session target"
    );
    assert_eq!(headers["content-type"], mime);
    assert_eq!(headers["content-length"], expected.len().to_string());
    assert_eq!(headers.get("content-range").map(String::as_str), range);
    assert!(!headers.contains_key("transfer-encoding"));
    assert!(!headers.contains_key(RESOURCE_KEYS_HEADER));
    let mut body = vec![0; expected.len()];
    socket.read_exact(&mut body).await.unwrap();
    assert!(body == expected, "wrong chunk bytes");
    socket.into_inner()
}

pub(super) const KEY_SENTINEL: &str = "synthetic-resource-key";

pub(super) fn assert_resource_keys(
    url: &Url,
    headers: &HashMap<String, String>,
    expected: Option<&str>,
) {
    assert!(!url.as_str().contains(KEY_SENTINEL), "resource key in URL");
    assert!(
        headers.get(RESOURCE_KEYS_HEADER).map(String::as_str) == expected,
        "wrong resource-key header"
    );
}

pub(super) async fn keyed_get(
    listener: &TcpListener,
    path: &str,
    query: &[(&str, &str)],
    keys: Option<&str>,
) -> (TcpStream, HashMap<String, String>) {
    let (socket, url, headers) = request(listener, "GET", TOKEN).await;
    assert_target(&url, path, query);
    assert_resource_keys(&url, &headers, keys);
    (socket.into_inner(), headers)
}
