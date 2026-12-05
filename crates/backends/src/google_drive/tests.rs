use super::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        list::ListedEntry,
        metadata::MetadataLevel,
        object::{BackendId, ObjectKey, ObjectRef, StableId},
        options::{ConflictResolution, DeleteMode},
    },
};
use oauth::DriveScope;
use std::{
    collections::HashMap,
    future::Future,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::SystemTime,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};

// Fixture only. Assertions about Authorization never print its value.
const TOKEN: &str = "synthetic-drive-token";
const FILES_PATH: &str = "/drive/v3/files";
const PAGE_FIELDS: &str =
    "nextPageToken,incompleteSearch,files(id,name,mimeType,size,modifiedTime,driveId,resourceKey,shortcutDetails(targetMimeType,targetResourceKey))";
const ALL_DRIVES: (&str, &str) = ("supportsAllDrives", "true");
const METADATA_QUERY: [(&str, &str); 2] = [("fields", FILE_FIELDS), ALL_DRIVES];
const MEDIA_QUERY: [(&str, &str); 2] = [("alt", "media"), ALL_DRIVES];
const WRITE_QUERY: [(&str, &str); 2] = [("fields", WRITE_FIELDS), ALL_DRIVES];

async fn loopback(limits: DriveLimits) -> (DriveClient, TcpListener) {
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

async fn provider_loopback(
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

async fn accept(listener: &TcpListener, path: &str, query: &[(&str, &str)]) -> TcpStream {
    accept_request(listener, path, query, TOKEN, None).await
}

async fn accept_request(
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

fn assert_target(url: &Url, path: &str, query: &[(&str, &str)]) {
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

async fn request(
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

async fn bounded<A, B>(client: impl Future<Output = A>, server: impl Future<Output = B>) -> (A, B) {
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, server)
    })
    .await
    .expect("loopback exchange timed out")
}

async fn reply(mut socket: TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

async fn collect(mut stream: DriveStream) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = stream.try_next().await.unwrap() {
        body.extend_from_slice(&chunk);
    }
    body
}

#[test]
fn production_origin_and_sensitive_authorization() {
    let client = DriveClient::new(TOKEN).unwrap();
    assert_eq!(
        client.files_url.as_str(),
        "https://www.googleapis.com/drive/v3/files"
    );
    let header = bearer_header(TOKEN).unwrap();
    assert!(header.is_sensitive());
    assert!(!format!("{header:?}").contains(TOKEN));
    assert!(matches!(
        DriveClient::new("bad\r\nheader"),
        Err(DriveError::InvalidToken)
    ));
}

#[tokio::test]
async fn gets_rotated_tokens_for_successive_requests() {
    const ROTATED: &str = "rotated-drive-fixture";
    let (client, listener) = provider_loopback(&[Ok(TOKEN), Ok(ROTATED)]).await;
    bounded(
        async {
            for _ in 0..2 {
                client.list_files(None, None, None).await.unwrap();
            }
        },
        async {
            let query = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES];
            for token in [TOKEN, ROTATED] {
                let socket = accept_request(&listener, FILES_PATH, &query, token, None).await;
                reply(socket, 200, br#"{"files":[]}"#).await;
            }
        },
    )
    .await;
}

async fn list_auth_error(client: &DriveClient, listener: &TcpListener) -> DriveError {
    let error = timeout(Duration::from_secs(5), client.list_files(None, None, None))
        .await
        .expect("expected a token error before sending the request")
        .err()
        .expect("expected a token error");
    assert!(
        listener.accept().now_or_never().is_none(),
        "unexpected TCP connection"
    );
    error
}

#[tokio::test]
async fn revocation_after_refresh_prevents_request_dispatch() {
    #[derive(Default)]
    struct PausedTokenProvider {
        refreshed: Notify,
        handoff: Notify,
        revoked: AtomicBool,
    }

    #[async_trait]
    impl AccessTokenProvider for Arc<PausedTokenProvider> {
        async fn access_token(&self) -> Result<String, DriveError> {
            let token = TOKEN.to_owned();
            self.refreshed.notify_one();
            self.handoff.notified().await;
            Ok(token)
        }

        fn ensure_request_admission(&self) -> Result<(), DriveError> {
            if self.revoked.load(Ordering::Acquire) {
                Err(DriveError::TokenUnavailable)
            } else {
                Ok(())
            }
        }
    }

    let provider = Arc::new(PausedTokenProvider::default());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client = DriveClient::with_loopback_provider(
        Arc::clone(&provider),
        DriveLimits::default(),
        listener.local_addr().unwrap(),
    )
    .unwrap();
    let (error, ()) = bounded(list_auth_error(&client, &listener), async {
        provider.refreshed.notified().await;
        provider.revoked.store(true, Ordering::Release);
        provider.handoff.notify_one();
    })
    .await;
    assert_eq!(error, DriveError::TokenUnavailable);
}

#[tokio::test]
async fn rejects_invalid_provider_tokens_before_connecting() {
    let (client, listener) =
        provider_loopback(&[Ok(""), Ok("bad\r\nheader"), Ok("has space")]).await;
    for _ in 0..3 {
        assert_eq!(
            list_auth_error(&client, &listener).await,
            DriveError::InvalidToken
        );
    }
}

#[test]
fn loopback_test_client_rejects_non_loopback_endpoints() {
    let addr = "192.0.2.1:4321".parse().unwrap();
    assert!(matches!(
        DriveClient::with_loopback("test-access", DriveLimits::default(), addr),
        Err(DriveError::Client)
    ));
}

#[tokio::test]
async fn adapter_maps_unavailable_token_source_to_authentication() {
    let (client, listener) = provider_loopback(&[Err(DriveError::TokenUnavailable)]).await;
    let adapter = GoogleDriveAdapter::new(client, BackendId("fixture-drive".into()));
    let error = adapter
        .stat(&object("file-id", "display.txt"))
        .await
        .unwrap_err();
    assert!(matches!(error, BackendError::Auth(detail) if !detail.is_token_expired));
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
async fn sanitizes_provider_failure_without_connecting() {
    let (client, listener) = provider_loopback(&[Err(DriveError::TokenUnavailable)]).await;
    let error = list_auth_error(&client, &listener).await;
    assert_eq!(error, DriveError::TokenUnavailable);
    assert_eq!(
        error.to_string(),
        "could not obtain a Google Drive access token"
    );
    assert!(!format!("{error:?}").contains(TOKEN));
    assert!(error.source().is_none());
}

#[tokio::test]
async fn lists_pages_and_url_encodes_query_and_cursor() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let query = r"trashed = false and name = 'café & a+b\'s \\ sample'";
    let cursor = "next+/=&%";
    bounded(async {
        let first = client.list_files(Some(query), None, None).await.unwrap();
        assert!(first.files.is_empty());
        assert_eq!(first.next_page_token.as_deref(), Some(cursor));
        let last = client.list_files(Some(query), first.next_page_token.as_deref(), None).await.unwrap();
        assert!(last.next_page_token.is_none());
        assert!(last.incomplete_search);
        assert_eq!(last.files.len(), 1);
        assert_eq!(last.files[0].id, "folder-1");
        assert!(last.files[0].size.is_none());
        assert!(last.files[0].drive_id.is_none());
    }, async {
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", query)]).await;
        reply(socket, 200, br#"{"nextPageToken":"next+/=&%","files":[]}"#).await;
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", query), ("pageToken", cursor)]).await;
        reply(socket, 200, br#"{"incompleteSearch":true,"files":[{"id":"folder-1","name":"sample","mimeType":"application/vnd.google-apps.folder"}]}"#).await;
    }).await;
}

#[tokio::test]
async fn adapter_discovers_exact_shared_drives_across_pages_with_the_same_token_provider() {
    const ROTATED: &str = "catalog-rotated-fixture";
    let (client, listener) =
        provider_loopback(&[Ok(TOKEN), Ok(ROTATED), Ok(ROTATED), Ok(ROTATED)]).await;
    let my = GoogleDriveAdapter::new(client, object("root", "").key.backend_id);
    let root = catalog_object(SHARED_DRIVE_CATALOG_ROOT_ID, "");
    let catalog = my
        .shared_drive_catalog(root.key.backend_id.clone(), DriveScope::FullDrive)
        .unwrap();
    let cursor = "next+/=&%";
    let params = [
        ("fields", "nextPageToken,drives(id,name)"),
        ("pageSize", "100"),
        ("pageToken", cursor),
    ];
    bounded(
        async {
            my.list_names(&object("root", ""), None).await.unwrap();
            let first = catalog.list_names(&root, None).await.unwrap();
            assert!(first.entries.is_empty());
            assert_eq!(first.next_cursor.as_ref().unwrap().0, cursor);
            let last = catalog.list_names(&root, first.next_cursor).await.unwrap();
            assert!(last.next_cursor.is_none());
            assert_eq!(last.entries.len(), 2);
            for (entry, id) in last.entries.iter().zip(["shared-1", "shared/+?&=%"]) {
                let entry = entry.name();
                assert!(entry.is_dir);
                assert_eq!(entry.name, "Team files");
                assert_eq!(entry.object_ref.display_path, "Team files");
                assert_eq!(entry.object_ref.key.backend_id, root.key.backend_id);
                assert_eq!(entry.object_ref.key.stable_id.0, id);
                assert_eq!(entry.object_ref.parent_stable_id.as_ref(), Some(&root.key.stable_id));
            }
            assert!(matches!(catalog.list_names(&root, None).await, Err(BackendError::Internal(_))));
        },
        async {
            children(&listener, "'root' in parents and trashed = false", None, serde_json::json!({})).await;
            let path = "/drive/v3/drives";
            let socket = accept_request(&listener, path, &params[..2], ROTATED, None).await;
            reply(socket, 200, br#"{"nextPageToken":"next+/=&%"}"#).await;
            let socket = accept_request(&listener, path, &params, ROTATED, None).await;
            reply(socket, 200, br#"{"drives":[{"id":"shared-1","name":"Team files"},{"id":"shared/+?&=%","name":"Team files"}]}"#).await;
            let socket = accept_request(&listener, path, &params[..2], ROTATED, None).await;
            reply_json(socket, 200, serde_json::json!({"drives": [{"id": SHARED_DRIVE_CATALOG_ROOT_ID, "name": "Not a real drive"}]})).await;
        },
    ).await;
}

#[tokio::test]
async fn lists_files_in_the_exact_selected_shared_drive() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let id = "shared/+?&=%";
    let query = "trashed = false";
    let cursor = "next+/=&%";
    let (page, ()) = bounded(
        client.list_files(Some(query), Some(cursor), Some(id)),
        async {
            let socket = accept(
                &listener,
                FILES_PATH,
                &[
                    ("fields", PAGE_FIELDS),
                    ("pageSize", "1000"),
                    ALL_DRIVES,
                    ("q", query),
                    ("pageToken", cursor),
                    ("corpora", "drive"),
                    ("driveId", id),
                    ("includeItemsFromAllDrives", "true"),
                ],
            )
            .await;
            reply(socket, 200, br#"{"files":[{"id":"file-1","name":"sample","mimeType":"text/plain","driveId":"shared/+?&=%"}]}"#).await;
        },
    )
    .await;
    let page = page.unwrap();
    let [file] = page.files.as_slice() else {
        panic!("expected one Shared Drive file");
    };
    assert_eq!(file.drive_id.as_deref(), Some(id));
}

#[tokio::test]
async fn gets_metadata_downloads_binary_and_exports_requested_mime() {
    let (client, listener) = loopback(DriveLimits {
        max_json_bytes: 256,
        ..DriveLimits::default()
    })
    .await;
    let id = "one/%?#";
    let path = "/drive/v3/files/one%2F%25%3F%23";
    let export_mime = "image/svg+xml";
    let binary = [0xff; 257];
    bounded(async {
        let file = client.metadata(id).await.unwrap();
        assert_eq!((&*file.id, &*file.name, &*file.mime_type), ("one/%?#", "test.bin", "application/octet-stream"));
        assert_eq!(file.size.as_deref(), Some("257"));
        assert_eq!(file.modified_time.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(file.drive_id.as_deref(), Some("shared-1"));
        let (stream, length) = client.download(id).await.unwrap();
        assert_eq!(length, Some(binary.len() as u64));
        assert_eq!(collect(stream).await, binary);
        let (stream, length) = client.export(id, export_mime).await.unwrap();
        assert_eq!(length, Some(6));
        assert_eq!(collect(stream).await, b"<svg/>");
    }, async {
        let socket = accept(&listener, path, &[("fields", "id,name,mimeType,parents,size,modifiedTime,driveId,trashed,capabilities(canDownload),resourceKey,shortcutDetails(targetId,targetResourceKey)"), ALL_DRIVES]).await;
        reply(socket, 200, br#"{"id":"one/%?#","name":"test.bin","mimeType":"application/octet-stream","size":"257","modifiedTime":"2026-01-01T00:00:00Z","driveId":"shared-1"}"#).await;
        let socket = accept(&listener, path, &MEDIA_QUERY).await;
        reply(socket, 200, &binary).await;
        let socket = accept(&listener, &format!("{path}/export"), &[("mimeType", export_mime)]).await;
        reply(socket, 200, b"<svg/>").await;
    }).await;
}

#[tokio::test]
async fn sanitizes_api_errors_and_refuses_same_origin_redirects() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    bounded(async {
        let error = client.list_files(None, None, None).await.err().expect("expected a status error");
        assert_eq!(error, DriveError::Status(StatusCode::FORBIDDEN));
        assert_eq!(error.to_string(), "Google Drive returned HTTP 403");
        assert!(matches!(client.metadata("test").await, Err(DriveError::InvalidJson)));
        let error = client.download("test").await.err().expect("expected a redirect error");
        assert_eq!(error, DriveError::Status(StatusCode::FOUND));
    }, async {
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES]).await;
        reply(socket, 403, br#"{"error":{"code":403,"message":"fixture-only detail"}}"#).await;
        let socket = accept(&listener, "/drive/v3/files/test", &METADATA_QUERY).await;
        reply(socket, 200, b"not JSON").await;
        let mut socket = accept(&listener, "/drive/v3/files/test", &MEDIA_QUERY).await;
        socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /redirect-target\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    }).await;
}

#[tokio::test]
async fn caps_declared_and_chunked_json_bodies() {
    let (client, listener) = loopback(DriveLimits {
        max_json_bytes: 8,
        ..DriveLimits::default()
    })
    .await;
    for response in [
        // Only headers: reject the declared size before trying to read the incomplete body.
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n".as_slice(),
        // Both chunks fit individually, but the cumulative body does not.
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{    \r\n4\r\n   }\r\n0\r\n\r\n",
    ] {
        let (result, ()) = bounded(client.list_files(None, None, None), async {
            let mut socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES]).await;
            socket.write_all(response).await.unwrap();
        }).await;
        assert!(matches!(result, Err(DriveError::JsonTooLarge)));
    }
}

#[tokio::test]
async fn media_yields_before_completion_and_reports_read_idle_timeout() {
    let idle = Duration::from_secs(3);
    let (client, listener) = loopback(DriveLimits {
        read_idle_timeout: idle,
        ..DriveLimits::default()
    })
    .await;
    let (response, _socket) = bounded(client.download("test"), async {
        let mut socket = accept(&listener, "/drive/v3/files/test", &MEDIA_QUERY).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na")
            .await
            .unwrap();
        socket // Stay connected without sending the rest of the promised body.
    })
    .await;
    let (mut stream, _) = response.unwrap();
    assert_eq!(
        timeout(idle, stream.try_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        &b"a"[..]
    );
    // The first byte has arrived; advancing virtual time now needs no further socket I/O.
    tokio::time::pause();
    assert_eq!(
        timeout(idle * 2, stream.try_next()).await.unwrap(),
        Err(DriveError::Timeout)
    );
}

fn object(id: &str, display_path: &str) -> ObjectRef {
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

async fn adapter_loopback() -> (GoogleDriveAdapter, TcpListener) {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let adapter = GoogleDriveAdapter::new(client, BackendId("fixture-drive".into()));
    (adapter, listener)
}

fn catalog_object(id: &str, path: &str) -> ObjectRef {
    let mut object = object(id, path);
    object.key.backend_id = BackendId("fixture-catalog".into());
    object
}

async fn catalog_loopback() -> (GoogleDriveAdapter, TcpListener) {
    let (my, listener) = adapter_loopback().await;
    let id = catalog_object(SHARED_DRIVE_CATALOG_ROOT_ID, "")
        .key
        .backend_id;
    (
        my.shared_drive_catalog(id, DriveScope::FullDrive).unwrap(),
        listener,
    )
}

#[tokio::test]
async fn catalog_requires_full_scope_and_its_virtual_root_never_mutates() {
    let (client, listener) = provider_loopback(&[]).await;
    let my_backend_id = object("root", "").key.backend_id;
    let my = GoogleDriveAdapter::new(client, my_backend_id.clone());
    let root = catalog_object(SHARED_DRIVE_CATALOG_ROOT_ID, "");
    let backend_id = root.key.backend_id.clone();
    assert!(matches!(
        my.shared_drive_catalog(backend_id.clone(), DriveScope::File),
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        my.shared_drive_catalog(my_backend_id, DriveScope::FullDrive),
        Err(BackendError::Internal(_))
    ));
    let catalog = my
        .shared_drive_catalog(backend_id.clone(), DriveScope::FullDrive)
        .unwrap();
    async {
        let session = catalog.connect().await.unwrap();
        assert_eq!(session.backend_id, backend_id);
        assert_eq!(session.display_name, "Shared Drives");
        let meta = catalog
            .get_metadata(&root, MetadataLevel::L1)
            .await
            .unwrap();
        assert!(meta.is_dir);
        assert_eq!(meta.level, MetadataLevel::L1);
        assert_eq!(meta.content_type.as_deref(), Some(FOLDER));
        assert_eq!(
            catalog.get_stable_id(&root).await.unwrap(),
            root.key.stable_id
        );
        assert!(catalog.mkdir(&root, "new").await.is_err());
        let mut dst = catalog_object("pending:new", "sample.bin");
        dst.parent_stable_id = Some(root.key.stable_id.clone());
        assert!(catalog
            .write_object(&dst, Vec::new(), ConflictResolution::Fail)
            .await
            .is_err());
        dst.key.stable_id = root.key.stable_id.clone();
        dst.parent_stable_id = Some(StableId("real-folder".into()));
        assert!(catalog
            .write_object(&dst, Vec::new(), ConflictResolution::Overwrite)
            .await
            .is_err());
        for mode in [DeleteMode::Trash, DeleteMode::Permanent] {
            assert!(matches!(
                catalog.delete(&root, mode).await,
                Err(BackendError::Unsupported { .. })
            ));
        }
        let mut drive_root = catalog_object("shared-1", "Team files");
        drive_root.parent_stable_id = Some(root.key.stable_id.clone());
        assert!(matches!(
            catalog.delete(&drive_root, DeleteMode::Trash).await,
            Err(BackendError::Unsupported { .. })
        ));
    }
    .now_or_never()
    .expect("virtual root must complete without network I/O");
    no_connection(&listener);
}

#[tokio::test]
async fn catalog_lists_nested_folders_in_the_drive_reported_by_exact_metadata() {
    use serde_json::json;
    let (catalog, listener) = catalog_loopback().await;
    let dir = catalog_object("shared-1", "Team files");
    let (result, ()) = bounded(
        async {
            let page = catalog.list_names(&dir, None).await.unwrap();
            let folder = &page.entries[0].name().object_ref;
            assert_eq!(folder.key.stable_id.0, "parent-id");
            catalog.list_names(folder, None).await.unwrap()
        },
        async {
            for (id, child) in [
                (
                    "shared-1",
                    file_in_drive("parent-id", "subfolder", FOLDER, "shared-1", "shared-1"),
                ),
                (
                    "parent-id",
                    file_in_drive(
                        "child-id",
                        "sample/Reports.bin",
                        BINARY_MIME,
                        "parent-id",
                        "shared-1",
                    ),
                ),
            ] {
                serve_folder_metadata(
                    &listener,
                    id,
                    json!({"id": id, "name": "folder", "mimeType": FOLDER, "driveId": "shared-1"}),
                )
                .await;
                children_in_corpus(
                    &listener,
                    &format!("'{id}' in parents and trashed = false"),
                    None,
                    Some("shared-1"),
                    json!({"files": [child]}),
                )
                .await;
            }
        },
    )
    .await;
    let entry = result.entries[0].name();
    assert_eq!(entry.object_ref.key.stable_id.0, "child-id");
    assert_eq!(
        entry.object_ref.display_path,
        "Team files/subfolder/sample%2FReports.bin"
    );
}

#[tokio::test]
async fn catalog_escapes_unsafe_drive_names_without_hiding_valid_siblings() {
    let (catalog, listener) = catalog_loopback().await;
    let root = catalog_object(SHARED_DRIVE_CATALOG_ROOT_ID, "");
    let (page, ()) = bounded(catalog.list_names(&root, None), async {
        let socket = accept(
            &listener,
            "/drive/v3/drives",
            &[
                ("fields", "nextPageToken,drives(id,name)"),
                ("pageSize", "100"),
            ],
        )
        .await;
        reply_json(
            socket,
            200,
            serde_json::json!({"drives": [
                {"id": "slash", "name": "Sales/EMEA"},
                {"id": "backslash", "name": "Team\\Ops"},
                {"id": "control", "name": "Team\nOps"},
                {"id": "dot", "name": ".."},
                {"id": "literal", "name": "%2F"},
                {"id": "empty", "name": ""},
                {"id": "valid", "name": "Projects"}
            ]}),
        )
        .await;
    })
    .await;
    let page = page.unwrap();
    let paths = page
        .entries
        .iter()
        .map(|entry| {
            let entry = entry.name();
            (
                entry.name.as_str(),
                entry.object_ref.display_path.as_str(),
                entry.object_ref.key.stable_id.0.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            ("Sales/EMEA", "Sales%2FEMEA", "slash"),
            ("Team\\Ops", "Team%5COps", "backslash"),
            ("Team\nOps", "Team%0AOps", "control"),
            ("..", "%2E%2E", "dot"),
            ("%2F", "%252F", "literal"),
            ("", "%EMPTY", "empty"),
            ("Projects", "Projects", "valid"),
        ]
    );
    assert_eq!(
        paths
            .iter()
            .map(|(_, path, _)| *path)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        paths.len()
    );
    no_connection(&listener);
}

#[tokio::test]
async fn catalog_rejects_children_reported_for_another_drive() {
    let (catalog, listener) = catalog_loopback().await;
    let dir = catalog_object("parent-id", "folder");
    let (result, ()) = bounded(catalog.list_names(&dir, None), async {
        serve_folder_metadata(
            &listener,
            "parent-id",
            serde_json::json!({
                "id": "parent-id",
                "name": "folder",
                "mimeType": FOLDER,
                "driveId": "selected-drive"
            }),
        )
        .await;
        children_in_corpus(
            &listener,
            "'parent-id' in parents and trashed = false",
            None,
            Some("selected-drive"),
            serde_json::json!({
                "files": [{
                    "id": "child-id",
                    "name": "wrong drive",
                    "mimeType": BINARY_MIME,
                    "driveId": "other-drive"
                }]
            }),
        )
        .await;
    })
    .await;
    assert!(matches!(result, Err(BackendError::Internal(_))));
    no_connection(&listener);
}

#[tokio::test]
async fn catalog_fails_closed_when_folder_metadata_does_not_establish_a_drive() {
    use serde_json::json;
    let (catalog, listener) = catalog_loopback().await;
    let dir = catalog_object("parent-id", "folder");
    for (id, mime, drive_id) in [
        ("parent-id", FOLDER, None),
        ("parent-id", FOLDER, Some("..")),
        ("other-id", FOLDER, Some("shared-1")),
        ("parent-id", BINARY_MIME, Some("shared-1")),
    ] {
        let mut meta = json!({"id": id, "name": "folder", "mimeType": mime});
        if let Some(drive_id) = drive_id {
            meta["driveId"] = json!(drive_id);
        }
        let (result, ()) = bounded(
            catalog.list_names(&dir, None),
            serve_folder_metadata(&listener, "parent-id", meta),
        )
        .await;
        assert!(matches!(result, Err(BackendError::Internal(_))));
        no_connection(&listener);
    }
}

#[tokio::test]
async fn catalog_checks_complete_name_conflicts_in_the_selected_drive() {
    use serde_json::json;
    let (catalog, listener) = catalog_loopback().await;
    let dir = catalog_object("parent-id", "folder");
    let mut dst = catalog_object("pending:new", "folder/sample.bin");
    dst.parent_stable_id = Some(dir.key.stable_id.clone());
    let drive_id = "exact/+?&=%";
    bounded(
        async {
            let result = catalog.write_object(&dst, Vec::new(), ConflictResolution::Overwrite).await;
            assert!(matches!(result, Err(BackendError::Conflict { object }) if object.key == dst.key));
            let result = catalog.mkdir(&dir, "sample.bin").await;
            assert!(matches!(result, Err(BackendError::Conflict { object }) if object.key.stable_id.0 == "existing-id"));
        },
        async {
            let meta = json!({"id": "parent-id", "name": "folder", "mimeType": FOLDER, "driveId": drive_id});
            for _ in 0..2 {
                serve_folder_metadata(&listener, "parent-id", meta.clone()).await;
                children_in_corpus(&listener, STANDARD_Q, None, Some(drive_id), json!({"nextPageToken": "next"})).await;
                let existing = file_in_drive("existing-id", "sample.bin", BINARY_MIME, "parent-id", drive_id);
                children_in_corpus(&listener, STANDARD_Q, Some("next"), Some(drive_id), json!({"files": [existing]})).await;
            }
        },
    ).await;
    no_connection(&listener);
}

async fn serve_folder_metadata(listener: &TcpListener, id: &str, metadata: serde_json::Value) {
    let socket = accept(listener, &format!("{FILES_PATH}/{id}"), &METADATA_QUERY).await;
    reply_json(socket, 200, metadata).await;
}

async fn ordinary_folder(listener: &TcpListener, id: &str) {
    let mut url = Url::parse("http://localhost/drive/v3/files").unwrap();
    url.path_segments_mut().unwrap().push(id);
    shortcut_metadata(listener, url.path(), folder_metadata(id)).await;
}

fn folder_metadata(id: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": "Physical folder", "mimeType": FOLDER, "trashed": false})
}

#[tokio::test]
async fn adapter_validates_my_drive_root_and_resolves_its_alias() {
    let (adapter, listener) = adapter_loopback().await;
    let root = object("root", "");
    bounded(
        async {
            let session = adapter.connect().await.unwrap();
            assert_eq!(session.backend_id, root.key.backend_id);
            assert_eq!(session.display_name, "Google Drive");
            assert_eq!(adapter.get_stable_id(&root).await.unwrap().0, "drive-root-id");
            for _ in 0..2 {
                let err = adapter.connect().await.unwrap_err();
                assert!(matches!(&err, BackendError::Internal(_)));
                assert_eq!(err.to_string(), "internal error: Google Drive root is not a folder with a file ID");
            }
        },
        async {
            let valid = br#"{"id":"drive-root-id","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#;
            let not_folder = br#"{"id":"drive-root-id","name":"My Drive","mimeType":"application/octet-stream"}"#;
            let no_id = br#"{"id":"","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#;
            for body in [valid.as_slice(), valid, not_folder, no_id] {
                let socket = accept(&listener, "/drive/v3/files/root", &METADATA_QUERY).await;
                reply(socket, 200, body).await;
            }
        },
    ).await;
}

#[tokio::test]
async fn adapter_lists_escaped_parent_pages_using_drive_ids_not_names() {
    let (adapter, listener) = adapter_loopback().await;
    let dir = object(r"fixture\' &+parent", "parent");
    let q = r"'fixture\\\' &+parent' in parents and trashed = false";
    let cursor = "next+/=&%";
    bounded(
        async {
            let first = adapter.list_names(&dir, None).await.unwrap();
            assert!(first.entries.is_empty());
            let bound = first.next_cursor.as_ref().unwrap().0.clone();
            let decoded: serde_json::Value = serde_json::from_str(&bound).unwrap();
            assert_eq!(decoded["t"], cursor);
            assert_eq!(decoded["l"], dir.key.stable_id.0);
            assert_eq!(decoded["p"], dir.key.stable_id.0);
            let last = adapter.list_names(&dir, first.next_cursor).await.unwrap();
            assert!(last.next_cursor.is_none());
            let [
                ListedEntry::WithMeta(file),
                ListedEntry::WithMeta(folder),
                ListedEntry::WithMeta(normal),
            ] = last.entries.as_slice()
            else {
                panic!("expected three entries with L1 metadata");
            };
            assert!(!file.name.is_dir);
            assert_eq!(file.size, Some(42));
            assert!(folder.name.is_dir);
            assert_eq!(folder.size, None);
            assert!(!normal.name.is_dir);
            for (entry, name, path, id) in [
                (&file.name, "Sales/EMEA", "parent/Sales%2FEMEA", "file-id"),
                (
                    &folder.name,
                    "Sales%2FEMEA",
                    "parent/Sales%252FEMEA",
                    "folder-id",
                ),
                (&normal.name, "Projects", "parent/Projects", "normal-id"),
            ] {
                assert_eq!(entry.name, name);
                assert!(!entry.is_symlink);
                assert!(!entry.is_inaccessible);
                assert_eq!(entry.object_ref.display_path, path);
                assert_eq!(entry.object_ref.key.backend_id, dir.key.backend_id);
                assert_eq!(entry.object_ref.parent_stable_id.as_ref(), Some(&dir.key.stable_id));
                assert_eq!(adapter.get_stable_id(&entry.object_ref).await.unwrap().0, id);
            }
            assert_eq!(
                [
                    file.name.object_ref.display_path.as_str(),
                    folder.name.object_ref.display_path.as_str(),
                    normal.name.object_ref.display_path.as_str(),
                ]
                .into_iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
                3
            );
        },
        async {
            let query = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", q), ("pageToken", cursor)];
            ordinary_folder(&listener, &dir.key.stable_id.0).await;
            let socket = accept(&listener, FILES_PATH, &query[..4]).await;
            reply(socket, 200, br#"{"files":[],"nextPageToken":"next+/=&%"}"#).await;
            ordinary_folder(&listener, &dir.key.stable_id.0).await;
            let socket = accept(&listener, FILES_PATH, &query).await;
            reply(socket, 200, br#"{"files":[{"id":"file-id","name":"Sales/EMEA","mimeType":"application/octet-stream","size":"42"},{"id":"folder-id","name":"Sales%2FEMEA","mimeType":"application/vnd.google-apps.folder"},{"id":"normal-id","name":"Projects","mimeType":"application/octet-stream","size":"7"}]}"#).await;
        },
    ).await;
}

#[tokio::test]
async fn adapter_returns_only_l1_metadata_with_optional_fields() {
    let (adapter, listener) = adapter_loopback().await;
    bounded(
        async {
            let file = adapter.stat(&object("object/%?", "ignored/path.txt")).await.unwrap();
            assert_eq!(file.level, MetadataLevel::L1);
            assert!(!file.is_dir);
            assert_eq!(file.size, Some(123));
            assert_eq!(file.mtime, Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1250)));
            assert_eq!(file.content_type.as_deref(), Some("image/jpeg"));
            assert_eq!(file.ctime, None);
            assert_eq!(file.etag, None);
            let folder = adapter.get_metadata(&object("folder-id", "ignored"), MetadataLevel::L3).await.unwrap();
            assert_eq!(folder.level, MetadataLevel::L1);
            assert!(folder.is_dir);
            assert_eq!(folder.size, None);
            assert_eq!(folder.mtime, None);
        },
        async {
            let socket = accept(&listener, "/drive/v3/files/object%2F%25%3F", &METADATA_QUERY).await;
            reply(socket, 200, br#"{"id":"object/%?","name":"photo","mimeType":"image/jpeg","size":"123","modifiedTime":"1970-01-01T01:00:01.250+01:00"}"#).await;
            let socket = accept(&listener, "/drive/v3/files/folder-id", &METADATA_QUERY).await;
            reply(socket, 200, br#"{"id":"folder-id","name":"folder","mimeType":"application/vnd.google-apps.folder"}"#).await;
        },
    ).await;
}

#[tokio::test]
async fn adapter_rejects_incomplete_search_even_with_entries_and_a_cursor() {
    let (adapter, listener) = adapter_loopback().await;
    let root = object("root", "");
    let (result, ()) = bounded(adapter.list_names(&root, None), async {
        let query = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", "'root' in parents and trashed = false")];
        let socket = accept(&listener, FILES_PATH, &query).await;
        reply(socket, 200, br#"{"incompleteSearch":true,"nextPageToken":"next","files":[{"id":"file-id","name":"file","mimeType":"text/plain"}]}"#).await;
    }).await;
    let err = result.unwrap_err();
    assert!(matches!(&err, BackendError::Internal(_)));
    assert_eq!(
        err.to_string(),
        "internal error: Google Drive returned an incomplete listing"
    );
}

#[tokio::test]
async fn adapter_maps_errors_without_server_details() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "display.txt");
    let statuses = [401, 403, 404, 429, 504, 200];
    bounded(
        async {
            for status in statuses {
                let err = adapter.stat(&target).await.unwrap_err();
                assert!(!format!("{err:?} {err}").contains("fixture-only detail"));
                match (status, err) {
                    (401, BackendError::Auth(detail)) => assert!(!detail.is_token_expired),
                    (403, BackendError::PermissionDenied { object, operation }) => {
                        assert_eq!(operation, "metadata");
                        assert_eq!(object.key, target.key);
                    }
                    (404, BackendError::NotFound { object }) => assert_eq!(object.key, target.key),
                    (429 | 504, BackendError::Network(detail)) => {
                        assert_eq!(detail.is_timeout, status == 504)
                    }
                    (200, BackendError::Internal(err)) => {
                        assert_eq!(err.to_string(), "invalid Google Drive JSON response")
                    }
                    _ => panic!("wrong backend error type for status {status}"),
                }
            }
            let result = adapter.read(&target, None).await;
            assert!(matches!(result, Err(BackendError::Network(detail))
                if !detail.is_timeout && detail.message == "Google Drive returned HTTP 503"));
        },
        async {
            for status in statuses {
                let socket = accept(&listener, "/drive/v3/files/file-id", &METADATA_QUERY).await;
                reply(socket, status, b"fixture-only detail").await;
            }
            let socket = accept_media(&listener, None).await;
            reply(socket, 503, b"fixture-only detail").await;
        },
    )
    .await;
}

const MEDIA_PATH: &str = "/drive/v3/files/file-id";
const BINARY_MIME: &str = "application/octet-stream";

async fn serve_read_metadata(listener: &TcpListener, id: &str, mime: &str) {
    let socket = accept(listener, MEDIA_PATH, &METADATA_QUERY).await;
    let body = serde_json::json!({"id": id, "name": "test.bin", "mimeType": mime, "size": "5"});
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn accept_media(listener: &TcpListener, range: Option<&str>) -> TcpStream {
    serve_read_metadata(listener, "file-id", BINARY_MIME).await;
    accept_request(listener, MEDIA_PATH, &MEDIA_QUERY, TOKEN, range).await
}

async fn media_headers(socket: &mut TcpStream, status: u16, headers: &str) {
    let head = format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n");
    socket.write_all(head.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn adapter_streams_stored_binary_before_the_full_body_arrives() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "different-display-name.bin");
    let (handle, mut socket) = bounded(adapter.read(&target, None), async {
        let mut socket = accept_media(&listener, None).await;
        // The metadata request reported 5 bytes, but this response carries 6.
        media_headers(&mut socket, 200, "Content-Length: 6\r\n").await;
        socket.write_all(b"\xff\0").await.unwrap();
        socket
    })
    .await;
    let mut handle = handle.unwrap();
    assert_eq!(handle.content_length, Some(6));
    assert!(handle.content_range.is_none());
    let mut prefix = [0; 2];
    timeout(
        Duration::from_secs(5),
        handle.stream.read_exact(&mut prefix),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(prefix, [0xff, 0]);
    let mut rest = Vec::new();
    let (read, write) = bounded(
        handle.stream.read_to_end(&mut rest),
        socket.write_all(b"a\x80bc"),
    )
    .await;
    read.unwrap();
    write.unwrap();
    assert_eq!(rest, b"a\x80bc");
}

#[tokio::test]
async fn adapter_leaves_chunked_media_length_unknown() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "test.bin");
    bounded(
        async {
            let mut handle = adapter.read(&target, None).await.unwrap();
            assert_eq!(handle.content_length, None);
            let mut bytes = Vec::new();
            handle.stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"abcdef");
        },
        async {
            let mut socket = accept_media(&listener, None).await;
            media_headers(&mut socket, 200, "Transfer-Encoding: chunked\r\n").await;
            socket.write_all(b"6\r\nabcdef\r\n0\r\n\r\n").await.unwrap();
        },
    )
    .await;
}

#[tokio::test]
async fn trashes_only_the_exact_id_without_enabling_permanent_delete() {
    let (adapter, listener) = adapter_loopback().await;
    assert!(adapter.capabilities().can_trash);
    assert!(!adapter.capabilities().can_permanently_delete);
    let target = object("file-id", "parent/sample.bin");
    let (result, ()) = bounded(
        adapter.delete(&target, iris_core_domain::types::options::DeleteMode::Trash),
        async {
            let (socket, url, headers) = request(&listener, "PATCH", TOKEN).await;
            assert_target(&url, "/drive/v3/files/file-id", &WRITE_QUERY);
            let socket = request_json(socket, &headers, serde_json::json!({"trashed": true})).await;
            let mut response = file("file-id", "sample.bin", BINARY_MIME, "parent");
            response["trashed"] = serde_json::json!(true);
            reply_json(socket, 200, response).await;
        },
    )
    .await;
    assert!(matches!(
        result.unwrap().kind,
        iris_core_domain::types::operation::OperationKind::Delete
    ));
    assert!(matches!(
        adapter
            .delete(
                &target,
                iris_core_domain::types::options::DeleteMode::Permanent
            )
            .now_or_never(),
        Some(Err(BackendError::Unsupported { .. }))
    ));
    let root = object("root", "");
    assert!(matches!(
        adapter
            .delete(&root, iris_core_domain::types::options::DeleteMode::Trash)
            .now_or_never(),
        Some(Err(BackendError::Unsupported { .. }))
    ));
    let pending = object("pending:unknown", "parent/sample.bin");
    assert!(matches!(
        adapter
            .delete(
                &pending,
                iris_core_domain::types::options::DeleteMode::Trash
            )
            .now_or_never(),
        Some(Err(BackendError::Internal(_)))
    ));
    no_connection(&listener);
}

#[tokio::test]
async fn adapter_reports_the_served_range_and_length() {
    let (adapter, listener) = adapter_loopback().await;
    assert!(adapter.capabilities().can_range_read);
    assert!(!adapter.capabilities().can_permanently_delete);
    let target = object("file-id", "test.bin");
    for (length, request, headers, body) in [
        (
            Some(2),
            "bytes=2-3",
            "Content-Range: bytes 2-3/*\r\nContent-Length: 2\r\n",
            b"\x80b".as_slice(),
        ),
        (
            Some(9),
            "bytes=2-10",
            "Content-Range: bytes 2-4/5\r\nContent-Length: 3\r\n",
            b"\x80bc".as_slice(),
        ),
        (
            None,
            "bytes=2-",
            "Content-Range: bytes 2-4/5\r\n",
            b"\x80bc".as_slice(),
        ),
    ] {
        bounded(
            async {
                let mut handle = adapter
                    .read(&target, Some(ByteRange { offset: 2, length }))
                    .await
                    .unwrap();
                let actual = handle.content_range.unwrap();
                assert_eq!(actual.offset, 2);
                assert_eq!(actual.length, Some(body.len() as u64));
                assert_eq!(handle.content_length, actual.length);
                let mut bytes = Vec::new();
                handle.stream.read_to_end(&mut bytes).await.unwrap();
                assert_eq!(bytes, body);
            },
            async {
                let mut socket = accept_media(&listener, Some(request)).await;
                media_headers(&mut socket, 206, headers).await;
                socket.write_all(body).await.unwrap();
            },
        )
        .await;
    }
}

#[tokio::test]
async fn download_range_rejects_incomplete_ranges() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    for (length, request, content_range) in [
        (Some(9), "bytes=2-10", "bytes 2-3/5"),
        (Some(9), "bytes=2-10", "bytes 2-3/*"),
        (None, "bytes=2-", "bytes 2-3/5"),
        (None, "bytes=2-", "bytes 2-3/*"),
    ] {
        let (result, _socket) = bounded(
            client.download_range("file-id", ByteRange { offset: 2, length }),
            async {
                let mut socket =
                    accept_request(&listener, MEDIA_PATH, &MEDIA_QUERY, TOKEN, Some(request)).await;
                let headers = format!("Content-Range: {content_range}\r\nContent-Length: 2\r\n");
                media_headers(&mut socket, 206, &headers).await;
                socket // The read must fail on headers alone.
            },
        )
        .await;
        assert!(
            matches!(result, Err(DriveError::InvalidMediaResponse)),
            "accepted {content_range} for {request} or returned the wrong error"
        );
    }
}

#[tokio::test]
async fn adapter_rejects_invalid_media_headers_without_reading_or_retrying() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "test.bin");
    for (status, ranged, headers) in [
        (200, true, "Content-Length: 5\r\n"), // Ignored Range.
        (206, false, "Content-Range: bytes 2-3/5\r\n"),
        (206, true, ""),
        (206, true, "Content-Range: fixture-only-header\r\n"),
        (206, true, "Content-Range: bytes +2-3/5\r\n"),
        (206, true, "Content-Range: bytes 1-2/5\r\n"),
        (206, true, "Content-Range: bytes 2-1/5\r\n"),
        (206, true, "Content-Range: bytes 2-3/3\r\n"),
        (206, true, "Content-Range: bytes 2-4/5\r\n"),
        (
            206,
            true,
            "Content-Range: bytes 2-3/5\r\nContent-Range: bytes 2-3/5\r\n",
        ),
        (
            206,
            true,
            "Content-Range: bytes 2-3/5\r\nContent-Encoding: gzip\r\n",
        ),
        (
            206,
            true,
            "Content-Range: bytes 2-3/5\r\nContent-Length: 3\r\n",
        ),
        (
            206,
            true,
            "Content-Range: bytes 2-3/5\r\nContent-Length: 2\r\nContent-Length: 2\r\n",
        ),
        (
            206,
            true,
            "Content-Range: bytes 2-3/5\r\nContent-Length: 2, 2\r\n",
        ),
    ] {
        let range = ranged.then_some(ByteRange {
            offset: 2,
            length: Some(2),
        });
        let (result, _socket) = bounded(adapter.read(&target, range), async {
            let mut socket = accept_media(&listener, ranged.then_some("bytes=2-3")).await;
            media_headers(&mut socket, status, headers).await;
            socket // The read must fail on headers alone.
        })
        .await;
        assert!(
            matches!(result, Err(BackendError::Internal(err))
            if err.downcast_ref::<DriveError>() == Some(&DriveError::InvalidMediaResponse)),
            "wrong result for {status} {headers:?}"
        );
    }
}

#[tokio::test]
async fn adapter_rejects_wrong_range_body_length_without_content_length() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "test.bin");
    for body in [b"a".as_slice(), b"abc".as_slice()] {
        bounded(
            async {
                let mut handle = adapter
                    .read(
                        &target,
                        Some(ByteRange {
                            offset: 2,
                            length: Some(2),
                        }),
                    )
                    .await
                    .unwrap();
                let mut bytes = Vec::new();
                let error = handle.stream.read_to_end(&mut bytes).await.unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                assert!(bytes.len() <= 2);
            },
            async {
                let mut socket = accept_media(&listener, Some("bytes=2-3")).await;
                media_headers(&mut socket, 206, "Content-Range: bytes 2-3/5\r\n").await;
                socket.write_all(body).await.unwrap();
            },
        )
        .await;
    }
}

#[tokio::test]
async fn adapter_rejects_unsupported_or_invalid_reads_before_requesting_media() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "test.bin");
    for (id, mime, range, expected) in [
        (
            "file-id",
            "application/vnd.google-apps.folder",
            None,
            "read Google Drive folders",
        ),
        (
            "file-id",
            "application/vnd.google-apps.form",
            None,
            "read unsupported Google Drive native file types",
        ),
        (
            "file-id",
            DRAWING_MIME,
            Some((0, 1)),
            "range read Google Workspace exports",
        ),
        (
            "other-id",
            BINARY_MIME,
            None,
            "Google Drive returned metadata for a different file",
        ),
        (
            "file-id",
            BINARY_MIME,
            Some((0, 0)),
            "invalid Google Drive byte range",
        ),
        (
            "file-id",
            BINARY_MIME,
            Some((u64::MAX, 2)),
            "invalid Google Drive byte range",
        ),
    ] {
        let range = range.map(|(offset, length)| ByteRange {
            offset,
            length: Some(length),
        });
        let (result, ()) = bounded(
            adapter.read(&target, range),
            serve_read_metadata(&listener, id, mime),
        )
        .await;
        match result {
            Err(BackendError::Unsupported { operation }) if mime != BINARY_MIME => {
                assert_eq!(operation, expected)
            }
            Err(BackendError::Internal(error)) if mime == BINARY_MIME => {
                assert_eq!(error.to_string(), expected)
            }
            _ => panic!("wrong result for {mime}"),
        }
        no_connection(&listener);
    }
}

const SHORTCUT_PATH: &str = "/drive/v3/files/alias-id";
const SHORTCUT_TARGET_PATH: &str = "/drive/v3/files/target-id";

fn shortcut() -> serde_json::Value {
    serde_json::json!({
        "id": "alias-id", "name": "Alias.bin", "mimeType": SHORTCUT_MIME_TYPE, "size": "999",
        "shortcutDetails": {"targetId": "target-id"}
    })
}

async fn shortcut_metadata(listener: &TcpListener, path: &str, payload: serde_json::Value) {
    reply_json(accept(listener, path, &METADATA_QUERY).await, 200, payload).await;
}

async fn parent_metadata(listener: &TcpListener, id: &str, payload: serde_json::Value) {
    let socket = accept(
        listener,
        &format!("{FILES_PATH}/{id}"),
        &[("fields", MOVE_METADATA_FIELDS), ALL_DRIVES],
    )
    .await;
    reply_json(socket, 200, payload).await;
}

#[tokio::test]
async fn shortcut_siblings_use_only_listing_hints() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let parent = object("parent-id", "folder");
    let (page, ()) = bounded(
        adapter.list_names(&parent, None),
        async {
        ordinary_folder(&listener, "parent-id").await;
        children(
            &listener,
            "'parent-id' in parents and trashed = false",
            None,
            // Even if Drive supplies target IDs, listing does not follow them.
            json!({"files": [
                {"id": "plan-alias", "name": "Plan/Map", "mimeType": SHORTCUT_MIME_TYPE,
                 "shortcutDetails": {"targetId": "plan-target", "targetMimeType": DRAWING_MIME}},
                {"id": "folder-alias", "name": "Folder", "mimeType": SHORTCUT_MIME_TYPE,
                 "shortcutDetails": {"targetId": "folder-target", "targetMimeType": FOLDER_MIME_TYPE}},
                {"id": "broken-alias", "name": "Broken", "mimeType": SHORTCUT_MIME_TYPE},
            ]}),
        ).await;
        },
    )
    .await;
    no_connection(&listener);
    let entries = page.unwrap().entries;
    let expected = [
        ("plan-alias", "Plan/Map.svg", "folder/Plan%2FMap.svg"),
        ("folder-alias", "Folder", "folder/Folder"),
        ("broken-alias", "Broken", "folder/Broken"),
    ];
    assert_eq!(entries.len(), expected.len());
    for (entry, (id, name, path)) in entries.into_iter().zip(expected) {
        let ListedEntry::WithMeta(row) = entry else {
            panic!("expected shortcut row");
        };
        assert!(row.name.is_symlink);
        assert_eq!(row.name.is_dir, id == "folder-alias");
        assert_eq!(row.name.name, name);
        assert_eq!(row.name.object_ref.display_path, path);
        assert_eq!(row.name.object_ref.key.stable_id.0, id);
    }
}

#[tokio::test]
async fn folder_shortcut_browsing_uses_the_physical_folder_and_keeps_logical_children() {
    use serde_json::json;
    for drive in [None, Some("team")] {
        let (adapter, listener, alias) = if drive.is_some() {
            let (adapter, listener) = catalog_loopback().await;
            (
                adapter,
                listener,
                catalog_object("alias-id", "Team/Alias%2FDocs"),
            )
        } else {
            let (adapter, listener) = adapter_loopback().await;
            (
                adapter,
                listener,
                object("alias-id", "My Drive/Alias%2FDocs"),
            )
        };
        let (page, ()) = bounded(
            async {
                let stat = adapter.stat(&alias).await.unwrap();
                assert!(stat.is_dir);
                assert_eq!(stat.content_type.as_deref(), Some(FOLDER));
                assert_eq!(
                    adapter.get_stable_id(&alias).await.unwrap(),
                    alias.key.stable_id
                );
                adapter.list_names(&alias, None).await.unwrap()
            },
            async {
                // Metadata has no MIME hint: only the current target controls stat and navigation.
                let mut shortcut = shortcut();
                let mut folder = folder_metadata("target-id");
                let mut child = file("child-id", "Child/Name", BINARY_MIME, "target-id");
                for file in [&mut shortcut, &mut folder, &mut child] {
                    file["driveId"] = json!(drive);
                }
                if drive.is_none() {
                    shortcut["parents"] = json!(["canonical-root"]);
                    folder["parents"] = json!(["canonical-root"]);
                }
                for _ in 0..2 {
                    shortcut_metadata(&listener, SHORTCUT_PATH, shortcut.clone()).await;
                    shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, folder.clone()).await;
                    if drive.is_none() {
                        parent_metadata(
                            &listener,
                            "root",
                            json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
                        )
                        .await;
                    }
                }
                children_in_corpus(
                    &listener,
                    "'target-id' in parents and trashed = false",
                    None,
                    drive,
                    json!({"files": [child]}),
                )
                .await;
            },
        )
        .await;
        let child = &page.entries[0].name().object_ref;
        assert_eq!(child.key.stable_id.0, "child-id");
        assert_eq!(child.parent_stable_id.as_ref(), Some(&alias.key.stable_id));
        assert_eq!(
            child.display_path,
            format!("{}/Child%2FName", alias.display_path)
        );
        no_connection(&listener);
    }
}

#[tokio::test]
async fn folder_shortcut_rejects_my_drive_routes_outside_the_same_canonical_root() {
    use serde_json::json;
    for foreign_route in ["target", "shortcut"] {
        let (adapter, listener) = adapter_loopback().await;
        let alias = object("alias-id", "Alias");
        let alias_parent = if foreign_route == "shortcut" {
            "foreign-root"
        } else {
            "canonical-root"
        };
        let target_parent = if foreign_route == "target" {
            "foreign-root"
        } else {
            "canonical-root"
        };
        let shortcut = json!({
            "id": "alias-id", "name": "Alias", "mimeType": SHORTCUT_MIME_TYPE,
            "parents": [alias_parent],
            "shortcutDetails": {"targetId": "target-id", "targetMimeType": FOLDER}
        });
        let target = json!({
            "id": "target-id", "name": "Shared folder", "mimeType": FOLDER,
            "parents": [target_parent]
        });
        let (result, ()) = bounded(adapter.list_names(&alias, None), async {
            shortcut_metadata(&listener, SHORTCUT_PATH, shortcut.clone()).await;
            shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, target.clone()).await;
            parent_metadata(
                &listener,
                "root",
                json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
            )
            .await;
            parent_metadata(&listener, "foreign-root", folder_metadata("foreign-root")).await;
        })
        .await;
        assert!(
            matches!(result, Err(BackendError::Internal(_))),
            "{foreign_route}"
        );
        no_connection(&listener);
    }
}

#[tokio::test]
async fn folder_shortcut_rejects_cyclic_my_drive_parent_chains() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let alias = object("alias-id", "Alias");
    let shortcut = json!({
        "id": "alias-id", "name": "Alias", "mimeType": SHORTCUT_MIME_TYPE,
        "parents": ["canonical-root"],
        "shortcutDetails": {"targetId": "target-id", "targetMimeType": FOLDER}
    });
    let target = json!({
        "id": "target-id", "name": "Shared folder", "mimeType": FOLDER,
        "parents": ["ancestor-id"]
    });
    let (result, ()) = bounded(adapter.list_names(&alias, None), async {
        shortcut_metadata(&listener, SHORTCUT_PATH, shortcut).await;
        shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, target.clone()).await;
        parent_metadata(
            &listener,
            "root",
            json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
        )
        .await;
        parent_metadata(
            &listener,
            "ancestor-id",
            json!({
                "id": "ancestor-id", "name": "Ancestor", "mimeType": FOLDER,
                "parents": ["target-id"]
            }),
        )
        .await;
        parent_metadata(&listener, "target-id", target).await;
    })
    .await;
    assert!(matches!(result, Err(BackendError::Internal(_))));
    no_connection(&listener);
}

#[tokio::test]
async fn folder_shortcut_pagination_rejects_retarget_without_second_list() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let alias = object("alias-id", "Alias");
    let first_shortcut = json!({
        "id": "alias-id", "name": "Alias", "mimeType": SHORTCUT_MIME_TYPE,
        "parents": ["canonical-root"],
        "shortcutDetails": {"targetId": "target-id", "targetMimeType": FOLDER}
    });
    let first_target = json!({
        "id": "target-id", "name": "Physical", "mimeType": FOLDER,
        "parents": ["canonical-root"]
    });
    let (first, ()) = bounded(adapter.list_names(&alias, None), async {
        shortcut_metadata(&listener, SHORTCUT_PATH, first_shortcut.clone()).await;
        shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, first_target.clone()).await;
        parent_metadata(
            &listener,
            "root",
            json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
        )
        .await;
        children(
            &listener,
            "'target-id' in parents and trashed = false",
            None,
            json!({
                "files": [{"id": "child-id", "name": "Child", "mimeType": BINARY_MIME}],
                "nextPageToken": "page-2"
            }),
        )
        .await;
    })
    .await;
    let first = first.unwrap();
    assert_eq!(first.entries.len(), 1);
    let cursor = first.next_cursor.unwrap();
    let decoded: serde_json::Value = serde_json::from_str(&cursor.0).unwrap();
    assert_eq!(decoded["l"], "alias-id");
    assert_eq!(decoded["p"], "target-id");
    assert_eq!(decoded["t"], "page-2");
    // The alias retargets between pages. Continuation must fail closed after fresh
    // resolution and must not send the stale page token as a second list request.
    let retargeted_shortcut = json!({
        "id": "alias-id", "name": "Alias", "mimeType": SHORTCUT_MIME_TYPE,
        "parents": ["canonical-root"],
        "shortcutDetails": {"targetId": "other-id", "targetMimeType": FOLDER}
    });
    let retargeted_target = json!({
        "id": "other-id", "name": "Other", "mimeType": FOLDER,
        "parents": ["canonical-root"]
    });
    let (second, ()) = bounded(adapter.list_names(&alias, Some(cursor)), async {
        shortcut_metadata(&listener, SHORTCUT_PATH, retargeted_shortcut.clone()).await;
        shortcut_metadata(
            &listener,
            "/drive/v3/files/other-id",
            retargeted_target.clone(),
        )
        .await;
        parent_metadata(
            &listener,
            "root",
            json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
        )
        .await;
    })
    .await;
    assert!(matches!(second, Err(BackendError::Internal(_))));
    no_connection(&listener);
}

#[tokio::test]
async fn folder_shortcut_navigation_and_stat_reject_unverified_targets() {
    use serde_json::json;
    for case in [
        "wrong-alias",
        "trashed-alias",
        "missing-target-id",
        "403",
        "404",
        "wrong-target",
        "trashed-target",
        "nested",
        "stale-hint",
        "cross-drive",
        "other-team",
        "incomplete",
    ] {
        let shared = case == "other-team";
        let (adapter, listener, alias) = if shared {
            let (adapter, listener) = catalog_loopback().await;
            (adapter, listener, catalog_object("alias-id", "Team/Alias"))
        } else {
            let (adapter, listener) = adapter_loopback().await;
            (adapter, listener, object("alias-id", "Alias"))
        };
        let mut shortcut = shortcut();
        shortcut["shortcutDetails"]["targetMimeType"] = json!(FOLDER);
        if shared {
            shortcut["driveId"] = json!("team");
        } else {
            shortcut["parents"] = json!(["canonical-root"]);
        }
        let mut folder = folder_metadata("target-id");
        folder["parents"] = json!(["canonical-root"]);
        match case {
            "wrong-alias" => shortcut["id"] = json!("different-alias"),
            "trashed-alias" => shortcut["trashed"] = json!(true),
            "missing-target-id" => shortcut["shortcutDetails"]["targetId"] = json!(null),
            "wrong-target" => folder["id"] = json!("different-target"),
            "trashed-target" => folder["trashed"] = json!(true),
            "nested" => {
                folder["mimeType"] = json!(SHORTCUT_MIME_TYPE);
                folder["shortcutDetails"] = json!({"targetId": "never-follow"});
            }
            "stale-hint" => folder["mimeType"] = json!(BINARY_MIME),
            "cross-drive" | "other-team" => folder["driveId"] = json!("different-team"),
            _ => {}
        }
        bounded(async {
            assert!(adapter.list_names(&alias, None).await.is_err(), "{case}");
            let meta = adapter.stat(&alias).await;
            if case == "wrong-alias" {
                assert!(meta.is_err());
            } else {
                assert_eq!(meta.unwrap().is_dir, case == "incomplete", "{case}");
            }
        }, async {
            for navigation in [true, false] {
                shortcut_metadata(&listener, SHORTCUT_PATH, shortcut.clone()).await;
                match case {
                    "wrong-alias" | "trashed-alias" | "missing-target-id" => continue,
                    "403" | "404" => {
                        let socket = accept(&listener, SHORTCUT_TARGET_PATH, &METADATA_QUERY).await;
                        reply_json(socket, case.parse().unwrap(), json!({})).await;
                    }
                    _ => shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, folder.clone()).await,
                }
                if case == "incomplete" {
                    parent_metadata(
                        &listener,
                        "root",
                        json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
                    )
                    .await;
                }
                if navigation && case == "incomplete" {
                    children(&listener, "'target-id' in parents and trashed = false", None, json!({"incompleteSearch": true, "files": [file("partial-id", "Partial", BINARY_MIME, "target-id")]})).await;
                }
            }
        }).await;
        no_connection(&listener);
    }
}

#[tokio::test]
async fn shortcut_stat_and_reads_use_current_target_but_trash_uses_the_alias() {
    let (adapter, listener) = adapter_loopback().await;
    let parent = object("parent-id", "folder");
    bounded(
        async {
            let page = adapter.list_names(&parent, None).await.unwrap();
            let [ListedEntry::WithMeta(row)] = page.entries.as_slice() else {
                panic!("expected one shortcut row");
            };
            assert!(row.name.is_symlink);
            assert!(!row.name.is_dir);
            assert_eq!(row.name.name, "Alias.bin.svg");
            assert_eq!(row.size, None);
            let alias = &row.name.object_ref;
            assert_eq!(alias.display_path, "folder/Alias.bin.svg");
            assert_eq!(alias.key.stable_id.0, "alias-id");
            let metadata = adapter.stat(alias).await.unwrap();
            assert!(!metadata.is_dir);
            assert_eq!(metadata.size, Some(6));
            assert_eq!(metadata.content_type.as_deref(), Some(BINARY_MIME));
            assert_eq!(
                adapter.get_stable_id(alias).await.unwrap(),
                alias.key.stable_id
            );

            for (range, expected) in [(None, &b"binary"[..]), (Some((2, Some(3))), &b"nar"[..])] {
                let mut handle = adapter
                    .read(
                        alias,
                        range.map(|(offset, length)| ByteRange { offset, length }),
                    )
                    .await
                    .unwrap();
                assert_eq!(handle.content_length, Some(expected.len() as u64));
                assert_eq!(handle.content_range.map(|r| (r.offset, r.length)), range);
                let mut bytes = Vec::new();
                handle.stream.read_to_end(&mut bytes).await.unwrap();
                assert_eq!(bytes, expected);
            }
            assert!(adapter.capabilities().can_rename);
            adapter.delete(alias, DeleteMode::Trash).await.unwrap();
        },
        async {
            ordinary_folder(&listener, "parent-id").await;
            // The listing hint is stale; stat and read must still see the binary target.
            let mut listed = shortcut();
            listed["shortcutDetails"] = serde_json::json!({"targetMimeType": DRAWING_MIME});
            children(
                &listener,
                "'parent-id' in parents and trashed = false",
                None,
                serde_json::json!({"files": [listed]}),
            )
            .await;
            let binary = serde_json::json!({
                "id": "target-id", "mimeType": BINARY_MIME, "name": "Actual.bin", "size": "6"
            });
            for read in [None, Some(false), Some(true)] {
                shortcut_metadata(&listener, SHORTCUT_PATH, shortcut()).await;
                shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, binary.clone()).await;
                if let Some(ranged) = read {
                    let mut socket = accept_request(
                        &listener,
                        SHORTCUT_TARGET_PATH,
                        &MEDIA_QUERY,
                        TOKEN,
                        ranged.then_some("bytes=2-4"),
                    )
                    .await;
                    if ranged {
                        media_headers(
                            &mut socket,
                            206,
                            "Content-Range: bytes 2-4/6\r\nContent-Length: 3\r\n",
                        )
                        .await;
                        socket.write_all(b"nar").await.unwrap();
                    } else {
                        reply(socket, 200, b"binary").await;
                    }
                }
            }
            let (socket, url, headers) = request(&listener, "PATCH", TOKEN).await;
            assert_target(&url, SHORTCUT_PATH, &WRITE_QUERY);
            let socket = request_json(socket, &headers, serde_json::json!({"trashed": true})).await;
            let mut response = shortcut();
            response["trashed"] = true.into();
            reply_json(socket, 200, response).await;
        },
    )
    .await;
    no_connection(&listener);
}

#[tokio::test]
async fn shortcut_read_rejects_missing_or_invalid_target_ids_without_following_them() {
    use serde_json::{json, Value};
    let (adapter, listener) = adapter_loopback().await;
    let alias = object("alias-id", "Alias.bin");
    for target in [
        Value::Null,
        json!(""),
        json!(".."),
        json!("target\n"),
        json!("root"),
        json!("alias-id"),
        json!(7),
    ] {
        let mut metadata = shortcut();
        metadata["shortcutDetails"] = if target.is_null() {
            Value::Null
        } else {
            json!({"targetId": target})
        };
        let (result, ()) = bounded(
            adapter.read(&alias, None),
            shortcut_metadata(&listener, SHORTCUT_PATH, metadata),
        )
        .await;
        assert!(matches!(result, Err(BackendError::Internal(_))));
        no_connection(&listener);
    }
}

#[tokio::test]
async fn shortcut_reads_fail_closed_on_inaccessible_or_invalid_current_targets() {
    use serde_json::{json, Value};
    let (adapter, listener) = adapter_loopback().await;
    let alias = object("alias-id", "Alias.bin");
    for (status, fields, expected) in [
        (403, json!({}), "denied"),
        (404, json!({}), "missing"),
        (200, json!({"mimeType": FOLDER_MIME_TYPE}), "unsupported"),
        (
            200,
            json!({"mimeType": SHORTCUT_MIME_TYPE, "shortcutDetails": {"targetId": "nested-id"}}),
            "unsupported",
        ),
        (
            200,
            json!({"mimeType": "application/vnd.google-apps.form"}),
            "unsupported",
        ),
        (200, json!({"mimeType": "not a MIME type"}), "unsupported"),
        (200, json!({"mimeType": Value::Null}), "invalid"),
        (200, json!({"id": "different-id"}), "invalid"),
        (200, json!({"size": "-1"}), "invalid"),
        (200, json!({"trashed": true}), "invalid"),
        (
            200,
            json!({"capabilities": {"canDownload": false}}),
            "denied",
        ),
    ] {
        let mut target = json!({"id": "target-id", "name": "Target", "mimeType": BINARY_MIME});
        target
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let (result, ()) = bounded(adapter.read(&alias, None), async {
            shortcut_metadata(&listener, SHORTCUT_PATH, shortcut()).await;
            let socket = accept(&listener, SHORTCUT_TARGET_PATH, &METADATA_QUERY).await;
            reply_json(socket, status, target).await;
        })
        .await;
        match (expected, result) {
            ("denied", Err(BackendError::PermissionDenied { object, .. }))
            | ("missing", Err(BackendError::NotFound { object })) => {
                assert_eq!(object.key, alias.key)
            }
            ("unsupported", Err(BackendError::Unsupported { .. }))
            | ("invalid", Err(BackendError::Internal(_))) => {}
            _ => panic!("expected {expected}"),
        }
        no_connection(&listener);
    }
}

const DRAWING_MIME: &str = "application/vnd.google-apps.drawing";
const EXPORT_PATH: &str = "/drive/v3/files/file-id/export";

async fn accept_drawing_export(listener: &TcpListener) -> TcpStream {
    let metadata = serde_json::json!({
        "id": "file-id", "mimeType": DRAWING_MIME, "name": "Plan",
        "capabilities": {"canDownload": true}
    });
    reply_json(
        accept(listener, MEDIA_PATH, &METADATA_QUERY).await,
        200,
        metadata,
    )
    .await;
    accept(listener, EXPORT_PATH, &[("mimeType", "image/svg+xml")]).await
}

#[tokio::test]
async fn workspace_listing_and_exports_share_format_and_exact_drive_id() {
    let (adapter, listener) = adapter_loopback().await;
    let parent = object("parent-id", "folder");
    let cases = [
        (
            "doc%1",
            "Report",
            "application/vnd.google-apps.document",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "Report.docx",
        ),
        (
            "sheet-1",
            "Budget",
            "application/vnd.google-apps.spreadsheet",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "Budget.xlsx",
        ),
        (
            "slides-1",
            "Staff",
            "application/vnd.google-apps.presentation",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "Staff.pptx",
        ),
        (
            "drawing-1",
            "Plan",
            DRAWING_MIME,
            "image/svg+xml",
            "Plan.svg",
        ),
        (
            "doc-2",
            "Existing.docx",
            "application/vnd.google-apps.document",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "Existing.docx",
        ),
        (
            "drawing-2",
            "既存.SVG",
            DRAWING_MIME,
            "image/svg+xml",
            "既存.SVG",
        ),
        (
            "doc-3",
            "Upper",
            "APPLICATION/VND.GOOGLE-APPS.DOCUMENT",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "Upper.docx",
        ),
    ];
    bounded(
        async {
            let page = adapter.list_names(&parent, None).await.unwrap();
            assert_eq!(page.entries.len(), cases.len());
            for (entry, (id, _, _, export_mime, name)) in page.entries.into_iter().zip(cases) {
                let ListedEntry::WithMeta(entry) = entry else {
                    panic!("missing listing metadata")
                };
                let target = &entry.name.object_ref;
                assert_eq!(entry.name.name, name);
                assert!(!entry.name.is_dir);
                assert_eq!(entry.size, None);
                assert_eq!(target.display_path, format!("folder/{name}"));
                assert_eq!(target.key.stable_id.0, id);
                assert_eq!(
                    target.parent_stable_id.as_ref(),
                    Some(&parent.key.stable_id)
                );
                assert_eq!(adapter.get_stable_id(target).await.unwrap().0, id);
                let metadata = adapter.stat(target).await.unwrap();
                assert_eq!(metadata.size, None);
                assert_eq!(metadata.content_type.as_deref(), Some(export_mime));
                let mut handle = adapter.read(target, None).await.unwrap();
                assert_eq!(handle.content_length, Some(6));
                assert!(handle.content_range.is_none());
                let mut stored = Vec::new();
                handle.stream.read_to_end(&mut stored).await.unwrap();
                assert_eq!(stored, b"export");
            }
        },
        async {
            ordinary_folder(&listener, "parent-id").await;
            let files: Vec<_> = cases.iter().map(|(id, name, mime, _, _)| {
            serde_json::json!({"id": id, "name": name, "mimeType": mime, "size": "123456789"})
        }).collect();
            children(
                &listener,
                "'parent-id' in parents and trashed = false",
                None,
                serde_json::json!({"files": files}),
            )
            .await;
            for (mut file, (id, _, _, export_mime, _)) in files.into_iter().zip(cases) {
                file["capabilities"] = serde_json::json!({"canDownload": true});
                let path = format!("{FILES_PATH}/{}", id.replace('%', "%25"));
                for _ in 0..2 {
                    let socket = accept(&listener, &path, &METADATA_QUERY).await;
                    reply_json(socket, 200, file.clone()).await;
                }
                let socket = accept(
                    &listener,
                    &format!("{path}/export"),
                    &[("mimeType", export_mime)],
                )
                .await;
                reply(socket, 200, b"export").await;
            }
        },
    )
    .await;
    no_connection(&listener);
}

#[tokio::test]
async fn workspace_export_requires_explicit_download_permission_and_maps_http_errors() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "Plan.svg");
    for capabilities in [
        None,
        Some(serde_json::json!({})),
        Some(serde_json::json!({"canDownload": false})),
    ] {
        let mut metadata =
            serde_json::json!({"id": "file-id", "name": "Plan", "mimeType": DRAWING_MIME});
        if let Some(capabilities) = capabilities {
            metadata["capabilities"] = capabilities;
        }
        let (result, ()) = bounded(adapter.read(&target, None), async {
            let socket = accept(&listener, MEDIA_PATH, &METADATA_QUERY).await;
            reply_json(socket, 200, metadata).await;
        })
        .await;
        assert!(
            matches!(result, Err(BackendError::PermissionDenied { object, operation: "read" }) if object.key == target.key)
        );
        no_connection(&listener);
    }
    for status in [401, 403] {
        let (result, ()) = bounded(adapter.read(&target, None), async {
            reply(
                accept_drawing_export(&listener).await,
                status,
                b"fixture-only detail",
            )
            .await;
        })
        .await;
        match result {
            Err(BackendError::Auth(detail)) if status == 401 => {
                assert_eq!(detail.message, "Google Drive returned HTTP 401")
            }
            Err(BackendError::PermissionDenied {
                object,
                operation: "read",
            }) if status == 403 => assert_eq!(object.key, target.key),
            _ => panic!("wrong export error for status {status}"),
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn workspace_export_rejects_oversized_or_partial_responses_at_headers() {
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "Plan.svg");
    for (status, headers, expected) in [
        (
            200,
            "Content-Length: 10000001\r\n",
            DriveError::ExportTooLarge,
        ),
        (
            206,
            "Content-Length: 1\r\nContent-Range: bytes 0-0/5\r\n",
            DriveError::InvalidMediaResponse,
        ),
        (
            200,
            "Content-Length: 1\r\nContent-Range: bytes 0-0/5\r\n",
            DriveError::InvalidMediaResponse,
        ),
        (204, "", DriveError::InvalidMediaResponse),
    ] {
        let (result, _socket) = bounded(adapter.read(&target, None), async {
            let mut socket = accept_drawing_export(&listener).await;
            media_headers(&mut socket, status, headers).await;
            socket // keep the body pending while the client rejects the response
        })
        .await;
        assert!(
            matches!(result, Err(BackendError::Internal(error)) if error.downcast_ref::<DriveError>() == Some(&expected))
        );
        no_connection(&listener);
    }
}

#[tokio::test]
async fn workspace_export_streams_unknown_length_and_never_yields_bytes_past_cap() {
    const CAP: u64 = 10_000_000;
    let (adapter, listener) = adapter_loopback().await;
    let target = object("file-id", "Plan.svg");
    let (handle, mut socket) = bounded(adapter.read(&target, None), async {
        let mut socket = accept_drawing_export(&listener).await;
        media_headers(&mut socket, 200, "Transfer-Encoding: chunked\r\n").await;
        socket
    })
    .await;
    let mut handle = handle.unwrap();
    assert_eq!(handle.content_length, None);
    assert!(handle.content_range.is_none());
    bounded(
        async {
            let copied =
                tokio::io::copy(&mut (&mut handle.stream).take(CAP), &mut tokio::io::sink())
                    .await
                    .unwrap();
            assert_eq!(copied, CAP);
            let error = handle.stream.read_u8().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<DriveError>()),
                Some(&DriveError::ExportTooLarge)
            );
        },
        async {
            // Send bounded chunks without constructing or retaining a whole export.
            let chunk = [b'x'; 50_000];
            for _ in 0..(CAP / chunk.len() as u64) {
                socket.write_all(b"c350\r\n").await.unwrap();
                socket.write_all(&chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            socket.write_all(b"1\r\nx\r\n0\r\n\r\n").await.unwrap();
        },
    )
    .await;
    no_connection(&listener);
}

const FOLDER: &str = "application/vnd.google-apps.folder";
const SESSION_QUERY: &str = "upload_id=fixture%2f%2B+%2525&x=1&x=2";
const STANDARD_Q: &str = "'parent-id' in parents and trashed = false and name = 'sample.bin'";

fn pending(parent: &str, path: &str) -> ObjectRef {
    destination(&format!("pending:fixture-drive:{path}"), parent, path)
}

fn destination(id: &str, parent: &str, path: &str) -> ObjectRef {
    let mut dst = object(id, path);
    dst.parent_stable_id = Some(StableId(parent.into()));
    dst
}

fn no_connection(listener: &TcpListener) {
    assert!(
        listener.accept().now_or_never().is_none(),
        "unexpected TCP connection"
    );
}

async fn children(
    listener: &TcpListener,
    query: &str,
    token: Option<&str>,
    page: serde_json::Value,
) {
    children_in_corpus(listener, query, token, None, page).await;
}

async fn children_in_corpus(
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

fn file(id: &str, name: &str, mime: &str, parent: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": name, "mimeType": mime, "parents": [parent]})
}

fn file_in_drive(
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

async fn reply_json(socket: TcpStream, status: u16, value: serde_json::Value) {
    reply(socket, status, value.to_string().as_bytes()).await;
}

async fn request_json(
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

async fn initiation(
    listener: &TcpListener,
    target: Option<&str>,
    mime: &str,
    len: usize,
    metadata: serde_json::Value,
) -> TcpStream {
    let (method, path) = match target {
        Some(encoded_id) => ("PATCH", format!("{UPLOAD_PATH}/{encoded_id}")),
        None => ("POST", UPLOAD_PATH.to_owned()),
    };
    let (socket, url, headers) = request(listener, method, TOKEN).await;
    assert_target(
        &url,
        &path,
        &[
            ("uploadType", "resumable"),
            ("fields", WRITE_FIELDS),
            ALL_DRIVES,
        ],
    );
    assert_eq!(headers["x-upload-content-type"], mime);
    assert_eq!(headers["x-upload-content-length"], len.to_string());
    request_json(socket, &headers, metadata).await
}

async fn start_session(mut socket: TcpStream, listener: &TcpListener, path: &str) {
    let address = listener.local_addr().unwrap();
    media_headers(
        &mut socket,
        200,
        &format!("Content-Length: 0\r\nLocation: http://{address}{path}?{SESSION_QUERY}\r\n"),
    )
    .await;
}

async fn chunk(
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

#[test]
fn requires_positive_aligned_upload_chunks() {
    assert_eq!(DriveLimits::default().upload_chunk_bytes, 4 * 1024 * 1024);
    for upload_chunk_bytes in [0, 1, UPLOAD_CHUNK_UNIT + 1] {
        assert!(matches!(
            DriveClient::with_limits(
                TOKEN,
                DriveLimits {
                    upload_chunk_bytes,
                    ..DriveLimits::default()
                }
            ),
            Err(DriveError::Client)
        ));
    }
}

#[tokio::test]
async fn creates_binary_with_exact_parent_and_streams_multiple_chunks() {
    let (client, listener) = loopback(DriveLimits {
        upload_chunk_bytes: UPLOAD_CHUNK_UNIT,
        ..DriveLimits::default()
    })
    .await;
    let adapter = GoogleDriveAdapter::new(client, BackendId("fixture-drive".into()));
    let name = "l'été\\100%+ photo.jpg";
    let parent = "id'\\p";
    let component = adapter.encode_path_component(name);
    let dst = pending(parent, &format!("not-an-id/nested/{component}"));
    let query = r"'id\'\\p' in parents and trashed = false and name = 'l\'été\\100%+ photo.jpg'";
    let len = 2 * UPLOAD_CHUNK_UNIT + 3;
    let mime = "image/jpeg";
    let (mut writer, reader) = tokio::io::duplex(8192);
    let (advance, advance_rx) = tokio::sync::oneshot::channel();
    let full = vec![0x5a; UPLOAD_CHUNK_UNIT];
    let (result, ()) = bounded(
        adapter.write_from_reader(
            &dst,
            Box::pin(reader),
            Some(len as u64),
            ConflictResolution::Overwrite,
        ),
        async {
            let producer = async {
                writer.write_all(&full).await.unwrap();
                // Make the remainder unavailable until the first chunk reaches the server.
                advance_rx.await.unwrap();
                writer.write_all(&full).await.unwrap();
                writer.write_all(b"end").await.unwrap();
                writer.shutdown().await.unwrap();
            };
            let server = async {
                ordinary_folder(&listener, parent).await;
                children(
                    &listener,
                    query,
                    None,
                    serde_json::json!({"files": [], "nextPageToken": "next+%"}),
                )
                .await;
                children(
                    &listener,
                    query,
                    Some("next+%"),
                    serde_json::json!({"files": []}),
                )
                .await;
                let socket = initiation(
                    &listener,
                    None,
                    mime,
                    len,
                    serde_json::json!({"name": name, "parents": [parent]}),
                )
                .await;
                start_session(socket, &listener, UPLOAD_PATH).await;
                let mut advance = Some(advance);
                for offset in [0, UPLOAD_CHUNK_UNIT] {
                    let end = offset + UPLOAD_CHUNK_UNIT - 1;
                    let mut socket = chunk(
                        &listener,
                        UPLOAD_PATH,
                        mime,
                        Some(&format!("bytes {offset}-{end}/{len}")),
                        &full,
                    )
                    .await;
                    media_headers(
                        &mut socket,
                        308,
                        &format!("Content-Length: 0\r\nRange: bytes=0-{end}\r\n"),
                    )
                    .await;
                    if let Some(advance) = advance.take() {
                        advance.send(()).unwrap();
                    }
                }
                let end = 2 * UPLOAD_CHUNK_UNIT - 1;
                let socket = chunk(
                    &listener,
                    UPLOAD_PATH,
                    mime,
                    Some(&format!("bytes {}-{}/{len}", end + 1, len - 1)),
                    b"end",
                )
                .await;
                let mut metadata = file("new-id", name, mime, parent);
                metadata["size"] = serde_json::json!(len.to_string());
                reply_json(socket, 201, metadata).await;
            };
            tokio::join!(producer, server);
        },
    )
    .await;
    assert!(result.is_ok());
    assert!(!adapter.capabilities().can_range_write);
    no_connection(&listener);
}

#[tokio::test]
async fn uploads_to_folder_shortcut_parent_using_the_exact_target_folder_id() {
    let (adapter, listener) = adapter_loopback().await;
    let mut alias = shortcut();
    alias["shortcutDetails"]["targetId"] = "target-id".into();
    alias["shortcutDetails"]["targetMimeType"] = FOLDER.into();
    alias["parents"] = serde_json::json!(["canonical-root"]);
    let mut target = folder_metadata("target-id");
    target["parents"] = serde_json::json!(["canonical-root"]);
    let dst = pending("alias-id", "Alias/new.bin");
    let (result, ()) = bounded(
        adapter.write_object(&dst, vec![7], ConflictResolution::Fail),
        async {
            shortcut_metadata(&listener, SHORTCUT_PATH, alias.clone()).await;
            shortcut_metadata(&listener, SHORTCUT_TARGET_PATH, target.clone()).await;
            parent_metadata(
                &listener,
                "root",
                serde_json::json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
            )
            .await;
            children(
                &listener,
                "'target-id' in parents and trashed = false and name = 'new.bin'",
                None,
                serde_json::json!({"files": []}),
            )
            .await;
            let socket = initiation(
                &listener,
                None,
                BINARY_MIME,
                1,
                serde_json::json!({"name": "new.bin", "parents": ["target-id"]}),
            )
            .await;
            start_session(socket, &listener, UPLOAD_PATH).await;
            let socket = chunk(
                &listener,
                UPLOAD_PATH,
                BINARY_MIME,
                Some("bytes 0-0/1"),
                &[7],
            )
            .await;
            let mut created = file("new-id", "new.bin", BINARY_MIME, "target-id");
            created["size"] = serde_json::json!("1");
            reply_json(socket, 201, created).await;
        },
    )
    .await;
    assert!(result.is_ok());
    no_connection(&listener);
}

#[tokio::test]
async fn creates_zero_byte_file_with_literal_percent_escape_in_its_name() {
    let (adapter, listener) = adapter_loopback().await;
    // The slash spelling decodes before create validation; it cannot create the percent name.
    let slash = pending("parent-id", "Sales%2FEMEA");
    assert!(adapter
        .write_object(&slash, Vec::new(), ConflictResolution::Fail)
        .await
        .is_err());
    no_connection(&listener);

    let dst = pending("parent-id", "Sales%252FEMEA");
    let query = "'parent-id' in parents and trashed = false and name = 'Sales%2FEMEA'";
    let (result, ()) = bounded(
        adapter.write_object(&dst, Vec::new(), ConflictResolution::Fail),
        async {
            ordinary_folder(&listener, "parent-id").await;
            children(&listener, query, None, serde_json::json!({"files": []})).await;
            let socket = initiation(
                &listener,
                None,
                BINARY_MIME,
                0,
                serde_json::json!({"name": "Sales%2FEMEA", "parents": ["parent-id"]}),
            )
            .await;
            start_session(socket, &listener, UPLOAD_PATH).await;
            let socket = chunk(&listener, UPLOAD_PATH, BINARY_MIME, Some("bytes */0"), &[]).await;
            let mut metadata = file("new-empty", "Sales%2FEMEA", BINARY_MIME, "parent-id");
            metadata["size"] = serde_json::json!("0");
            reply_json(socket, 201, metadata).await;
        },
    )
    .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn overwrites_only_verified_binary_id_including_root_alias() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = destination("file/%?", "root", "sample.unmapped-iris-type");
    let encoded = "file%2F%25%3F";
    let (result, ()) = bounded(
        adapter.write_object(&dst, Vec::new(), ConflictResolution::Overwrite),
        async {
            let socket = accept(&listener, "/drive/v3/files/root", &METADATA_QUERY).await;
            reply_json(
                socket,
                200,
                file("canonical-root", "My Drive", FOLDER, "unused"),
            )
            .await;
            let socket = accept(&listener, &format!("{FILES_PATH}/{encoded}"), &WRITE_QUERY).await;
            let mut metadata = file(
                "file/%?",
                "sample.unmapped-iris-type",
                BINARY_MIME,
                "canonical-root",
            );
            metadata["size"] = serde_json::json!("0");
            reply_json(socket, 200, metadata.clone()).await;
            let socket = initiation(
                &listener,
                Some(encoded),
                BINARY_MIME,
                0,
                serde_json::json!({}),
            )
            .await;
            let path = format!("{UPLOAD_PATH}/{encoded}");
            start_session(socket, &listener, &path).await;
            let socket = chunk(&listener, &path, BINARY_MIME, Some("bytes */0"), b"").await;
            reply_json(socket, 200, metadata).await;
        },
    )
    .await;
    assert!(result.is_ok());
    no_connection(&listener);
}

#[tokio::test]
async fn overwrites_escaped_drive_names_only_when_the_exact_id_has_the_expected_raw_name() {
    let (adapter, listener) = adapter_loopback().await;
    for (id, component, name, other_name) in [
        ("slash-id", "Sales%2FEMEA", "Sales/EMEA", "Sales%2FEMEA"),
        ("percent-id", "Sales%252FEMEA", "Sales%2FEMEA", "Sales/EMEA"),
    ] {
        let dst = destination(id, "parent-id", component);
        let route = format!("{FILES_PATH}/{id}");
        let (result, ()) = bounded(
            adapter.write_object(&dst, Vec::new(), ConflictResolution::Overwrite),
            async {
                ordinary_folder(&listener, "parent-id").await;
                let socket = accept(&listener, &route, &WRITE_QUERY).await;
                reply_json(socket, 200, file(id, other_name, BINARY_MIME, "parent-id")).await;
            },
        )
        .await;
        assert!(result.is_err());
        no_connection(&listener);

        let (result, ()) = bounded(
            adapter.write_object(&dst, Vec::new(), ConflictResolution::Overwrite),
            async {
                ordinary_folder(&listener, "parent-id").await;
                let mut metadata = file(id, name, BINARY_MIME, "parent-id");
                metadata["size"] = serde_json::json!("0");
                let socket = accept(&listener, &route, &WRITE_QUERY).await;
                reply_json(socket, 200, metadata.clone()).await;
                let socket =
                    initiation(&listener, Some(id), BINARY_MIME, 0, serde_json::json!({})).await;
                let path = format!("{UPLOAD_PATH}/{id}");
                start_session(socket, &listener, &path).await;
                let socket = chunk(&listener, &path, BINARY_MIME, Some("bytes */0"), b"").await;
                reply_json(socket, 200, metadata).await;
            },
        )
        .await;
        assert!(result.is_ok());
        no_connection(&listener);
    }
}

#[tokio::test]
async fn refuses_stale_exact_targets_and_nonbinary_overwrite() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = destination("file-id", "parent-id", "sample.bin");
    let valid = file("file-id", "sample.bin", BINARY_MIME, "parent-id");
    for (field, bad_value) in [
        ("id", serde_json::json!("other")),
        ("name", serde_json::json!("other")),
        ("parents", serde_json::json!(["other"])),
        ("parents", serde_json::Value::Null),
        ("trashed", serde_json::json!(true)),
        ("mimeType", serde_json::json!(FOLDER)),
        ("mimeType", serde_json::json!(SHORTCUT_MIME_TYPE)),
        (
            "mimeType",
            serde_json::json!("application/vnd.google-apps.document"),
        ),
    ] {
        let mut metadata = valid.clone();
        metadata[field] = bad_value;
        let (result, ()) = bounded(
            adapter.write_object(&dst, vec![], ConflictResolution::Overwrite),
            async {
                ordinary_folder(&listener, "parent-id").await;
                let socket = accept(&listener, MEDIA_PATH, &WRITE_QUERY).await;
                reply_json(socket, 200, metadata).await;
            },
        )
        .await;
        let err = result.unwrap_err();
        if field == "mimeType" {
            assert!(matches!(err, BackendError::Conflict { .. }));
        } else {
            assert!(matches!(err, BackendError::Internal(_)));
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn pending_conflicts_never_replace_by_name_and_rename_uses_a_free_candidate() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = pending("parent-id", "elsewhere/sample.bin");
    let occupied = file("existing", "sample.bin", BINARY_MIME, "parent-id");
    for policy in [
        ConflictResolution::Fail,
        ConflictResolution::Skip,
        ConflictResolution::Overwrite,
    ] {
        let (result, ()) = bounded(adapter.write_object(&dst, Vec::new(), policy), async {
            ordinary_folder(&listener, "parent-id").await;
            children(
                &listener,
                STANDARD_Q,
                None,
                serde_json::json!({"files": [occupied]}),
            )
            .await;
        })
        .await;
        assert!(matches!(result, Err(BackendError::Conflict { object }) if object.key == dst.key));
        no_connection(&listener);
    }
    let (result, ()) = bounded(adapter.write_object(&dst, vec![7], ConflictResolution::Rename), async {
        ordinary_folder(&listener, "parent-id").await;
        children(&listener, STANDARD_Q, None, serde_json::json!({"files": [occupied]})).await;
        children(&listener, "'parent-id' in parents and trashed = false and name = 'sample (1).bin'", None,
            serde_json::json!({"files": [file("other", "sample (1).bin", FOLDER, "parent-id")]})).await;
        children(&listener, "'parent-id' in parents and trashed = false and name = 'sample (2).bin'", None,
            serde_json::json!({"files": []})).await;
        let socket = initiation(&listener, None, BINARY_MIME, 1, serde_json::json!({"name": "sample (2).bin", "parents": ["parent-id"]})).await;
        start_session(socket, &listener, UPLOAD_PATH).await;
        let socket = chunk(&listener, UPLOAD_PATH, BINARY_MIME, Some("bytes 0-0/1"), &[7]).await;
        let mut metadata = file("new", "sample (2).bin", BINARY_MIME, "parent-id");
        metadata["size"] = serde_json::json!("1");
        reply_json(socket, 200, metadata).await;
    }).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn does_not_mutate_after_an_incomplete_ambiguous_or_cyclic_listing() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = pending("parent-id", "sample.bin");
    for second_page in [
        serde_json::json!({"incompleteSearch": true}),
        serde_json::json!({"files": [file("second", "sample.bin", BINARY_MIME, "parent-id")]}),
        serde_json::json!({"nextPageToken": "next"}),
    ] {
        let (result, ()) = bounded(adapter.write_object(&dst, Vec::new(), ConflictResolution::Rename), async {
            ordinary_folder(&listener, "parent-id").await;
            children(&listener, STANDARD_Q, None, serde_json::json!({"files": [file("first", "sample.bin", BINARY_MIME, "parent-id")], "nextPageToken": "next"})).await;
            children(&listener, STANDARD_Q, Some("next"), second_page).await;
        }).await;
        assert!(matches!(result, Err(BackendError::Internal(_))));
        no_connection(&listener);
    }
}

#[tokio::test]
async fn creates_folder_under_shortcut_and_checks_returned_identity() {
    let (adapter, listener) = adapter_loopback().await;
    let parent = object("alias-id", "display/parent");
    let name = "new/folder%";
    for id in ["new-id", "root", "parent-id"] {
        let (result, ()) = bounded(adapter.mkdir(&parent, name), async {
            let mut alias = shortcut();
            alias["shortcutDetails"]["targetId"] = "parent-id".into();
            alias["parents"] = serde_json::json!(["canonical-root"]);
            let mut target = folder_metadata("parent-id");
            target["parents"] = serde_json::json!(["canonical-root"]);
            shortcut_metadata(&listener, SHORTCUT_PATH, alias.clone()).await;
            shortcut_metadata(&listener, "/drive/v3/files/parent-id", target.clone()).await;
            parent_metadata(
                &listener,
                "root",
                serde_json::json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER}),
            )
            .await;
            children(
                &listener,
                "'parent-id' in parents and trashed = false and name = 'new/folder%'",
                None,
                serde_json::json!({"files": []}),
            )
            .await;
            let (socket, url, headers) = request(&listener, "POST", TOKEN).await;
            assert_target(&url, FILES_PATH, &WRITE_QUERY);
            let socket = request_json(
                socket,
                &headers,
                serde_json::json!({"name": name, "parents": ["parent-id"], "mimeType": FOLDER}),
            )
            .await;
            reply_json(socket, 200, file(id, name, FOLDER, "parent-id")).await;
        })
        .await;
        if id == "new-id" {
            let folder = result.unwrap();
            assert_eq!(folder.key.stable_id.0, id);
            assert_eq!(folder.parent_stable_id, Some(parent.key.stable_id.clone()));
            assert_eq!(folder.display_path, "display/parent/new%2Ffolder%25");
        } else {
            assert!(matches!(result, Err(BackendError::Internal(_))));
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn rejects_unknown_length_and_invalid_targets_without_network_or_reading() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = pending("parent-id", "file.bin");
    let (_writer, reader) = tokio::io::duplex(1);
    assert!(matches!(
        adapter
            .write_from_reader(&dst, Box::pin(reader), None, ConflictResolution::Fail)
            .now_or_never(),
        Some(Err(BackendError::Unsupported { .. }))
    ));
    let mut foreign = dst.clone();
    foreign.key.backend_id = BackendId("foreign".into());
    for invalid in [
        foreign.clone(),
        object("file-id", "file.bin"),
        pending("pending:fixture-drive:p", "file.bin"),
        pending("parent-id", "parent/"),
    ] {
        assert!(matches!(
            adapter
                .write_object(&invalid, Vec::new(), ConflictResolution::Fail)
                .now_or_never(),
            Some(Err(_))
        ));
    }
    assert!(matches!(
        adapter.mkdir(&foreign, "valid").now_or_never(),
        Some(Err(_))
    ));
    let parent = object("parent-id", "display parent");
    for name in ["", ".", "..", "x/\0y"] {
        assert!(matches!(
            adapter.mkdir(&parent, name).now_or_never(),
            Some(Err(_))
        ));
    }
    no_connection(&listener);
}

async fn sample_initiation(listener: &TcpListener, len: usize) -> TcpStream {
    initiation(
        listener,
        None,
        BINARY_MIME,
        len,
        serde_json::json!({"name": "sample.bin", "parents": ["parent-id"]}),
    )
    .await
}

fn assert_sanitized(err: DriveError) {
    let text = format!("{err:?} {err}");
    for private in [TOKEN, SESSION_QUERY, "source-only detail", "127.0.0.1"] {
        assert!(!text.contains(private), "error disclosed private data");
    }
    assert!(err.source().is_none());
}

#[tokio::test]
async fn rejects_short_long_and_erroring_streams_before_sending_the_final_chunk() {
    let (client, listener) = loopback(DriveLimits {
        upload_chunk_bytes: UPLOAD_CHUNK_UNIT,
        ..DriveLimits::default()
    })
    .await;
    use tokio_util::io::StreamReader;
    let full = vec![1; UPLOAD_CHUNK_UNIT];
    for (tail, expected) in [
        (Ok(Bytes::new()), DriveError::UploadLength),
        (
            Ok(Bytes::from_static(b"too long")),
            DriveError::UploadLength,
        ),
        (
            Err(std::io::Error::other("source-only detail")),
            DriveError::UploadSource,
        ),
    ] {
        let len = UPLOAD_CHUNK_UNIT + 1;
        let input = stream::iter([Ok(Bytes::copy_from_slice(&full)), tail]);
        let (result, ()) = bounded(
            client.upload(
                FileAccess::unkeyed("parent-id"),
                "sample.bin",
                None,
                Box::pin(StreamReader::new(input)),
                len as u64,
            ),
            async {
                start_session(
                    sample_initiation(&listener, len).await,
                    &listener,
                    UPLOAD_PATH,
                )
                .await;
                let end = UPLOAD_CHUNK_UNIT - 1;
                let mut socket = chunk(
                    &listener,
                    UPLOAD_PATH,
                    BINARY_MIME,
                    Some(&format!("bytes 0-{end}/{len}")),
                    &full,
                )
                .await;
                media_headers(
                    &mut socket,
                    308,
                    &format!("Content-Length: 0\r\nRange: bytes=0-{end}\r\n"),
                )
                .await;
            },
        )
        .await;
        assert!(matches!(result, Err(err) if err == expected));
        assert_sanitized(result.err().unwrap());
        no_connection(&listener);
    }
}

#[tokio::test]
async fn refuses_invalid_session_locations_before_connecting_or_authorizing() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let other_addr = other.local_addr().unwrap();
    let base = format!("http://{addr}{UPLOAD_PATH}?{SESSION_QUERY}");
    for header in [
        String::new(),
        "Location: not a URL\r\n".into(),
        format!("Location: {UPLOAD_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: http://{other_addr}{UPLOAD_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: https://{addr}{UPLOAD_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: http://{addr}{FILES_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: http://{addr}{UPLOAD_PATH}/other-id?{SESSION_QUERY}\r\n"),
        format!("Location: http://{addr}/other/..{UPLOAD_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: http://@{addr}{UPLOAD_PATH}?{SESSION_QUERY}\r\n"),
        format!("Location: {base}#fragment\r\n"),
        format!("Location: {base}\r\nLocation: {base}\r\n"),
    ] {
        let (result, ()) = bounded(
            client.upload(
                FileAccess::unkeyed("parent-id"),
                "sample.bin",
                None,
                Box::pin(&b"x"[..]),
                1,
            ),
            async {
                let mut socket = sample_initiation(&listener, 1).await;
                media_headers(&mut socket, 200, &format!("Content-Length: 0\r\n{header}")).await;
            },
        )
        .await;
        assert!(matches!(result, Err(DriveError::InvalidUploadSession)));
        no_connection(&listener);
        no_connection(&other);
    }
}

#[tokio::test]
async fn rejects_missing_or_partial_acknowledgments_and_early_completion() {
    let (client, listener) = loopback(DriveLimits {
        upload_chunk_bytes: UPLOAD_CHUNK_UNIT,
        ..DriveLimits::default()
    })
    .await;
    let data = vec![7; UPLOAD_CHUNK_UNIT + 1];
    let len = data.len();
    for (status, headers) in [(308, ""), (308, "Range: bytes=0-3\r\n"), (201, "")] {
        let (result, ()) = bounded(
            client.upload(
                FileAccess::unkeyed("parent-id"),
                "sample.bin",
                None,
                Box::pin(std::io::Cursor::new(data.clone())),
                len as u64,
            ),
            async {
                start_session(
                    sample_initiation(&listener, len).await,
                    &listener,
                    UPLOAD_PATH,
                )
                .await;
                let end = UPLOAD_CHUNK_UNIT - 1;
                let mut socket = chunk(
                    &listener,
                    UPLOAD_PATH,
                    BINARY_MIME,
                    Some(&format!("bytes 0-{end}/{len}")),
                    &data[..UPLOAD_CHUNK_UNIT],
                )
                .await;
                media_headers(
                    &mut socket,
                    status,
                    &format!("Content-Length: 0\r\n{headers}"),
                )
                .await;
            },
        )
        .await;
        assert!(matches!(result, Err(DriveError::InvalidUploadResponse)));
        no_connection(&listener);
    }
}

#[tokio::test]
async fn upload_errors_are_sanitized_and_redirects_are_not_followed() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    for status in [None, Some(503), Some(308), Some(307)] {
        let (result, ()) = bounded(client.upload(FileAccess::unkeyed("parent-id"), "sample.bin", None, Box::pin(&b"x"[..]), 1), async {
            start_session(sample_initiation(&listener, 1).await, &listener, UPLOAD_PATH).await;
            let mut socket = chunk(&listener, UPLOAD_PATH, BINARY_MIME, Some("bytes 0-0/1"), b"x").await;
            match status {
                None => drop(socket),
                Some(307) => {
                    let addr = listener.local_addr().unwrap();
                    media_headers(&mut socket, 307, &format!("Content-Length: 0\r\nLocation: http://{addr}{UPLOAD_PATH}?{SESSION_QUERY}\r\n")).await;
                }
                Some(code) => reply(socket, code, format!("{TOKEN} {SESSION_QUERY}").as_bytes()).await,
            }
        }).await;
        let err = result.err().expect("upload must fail");
        assert_eq!(
            err,
            match status {
                None => DriveError::Transport,
                Some(308) => DriveError::InvalidUploadResponse,
                Some(code) => DriveError::Status(StatusCode::from_u16(code).unwrap()),
            }
        );
        assert_sanitized(err);
        no_connection(&listener);
    }
}

#[tokio::test]
async fn validates_binary_result_metadata_and_does_not_request_native_mime() {
    let (adapter, listener) = adapter_loopback().await;
    let dst = pending("parent-id", "sample.gdoc");
    let metadata = file("new-id", "sample.gdoc", BINARY_MIME, "parent-id");
    for (field, value) in [
        ("id", serde_json::json!("root")),
        ("mimeType", serde_json::json!(FOLDER)),
        ("mimeType", serde_json::json!(SHORTCUT_MIME_TYPE)),
        (
            "mimeType",
            serde_json::json!("application/vnd.google-apps.document"),
        ),
        ("size", serde_json::json!("9")),
    ] {
        let mut invalid = metadata.clone();
        invalid[field] = value;
        let (result, ()) = bounded(
            adapter.write_object(&dst, vec![1], ConflictResolution::Fail),
            async {
                ordinary_folder(&listener, "parent-id").await;
                children(
                    &listener,
                    "'parent-id' in parents and trashed = false and name = 'sample.gdoc'",
                    None,
                    serde_json::json!({"files": []}),
                )
                .await;
                let socket = initiation(
                    &listener,
                    None,
                    BINARY_MIME,
                    1,
                    serde_json::json!({"name": "sample.gdoc", "parents": ["parent-id"]}),
                )
                .await;
                start_session(socket, &listener, UPLOAD_PATH).await;
                let socket = chunk(
                    &listener,
                    UPLOAD_PATH,
                    BINARY_MIME,
                    Some("bytes 0-0/1"),
                    &[1],
                )
                .await;
                reply_json(socket, 200, invalid).await;
            },
        )
        .await;
        assert!(matches!(result, Err(BackendError::Internal(_))));
        no_connection(&listener);
    }
}

mod moves {
    use super::*;
    use iris_core_domain::types::options::{ExactMoveOptions, MoveOptions};
    use serde_json::{json, Value};

    const META: [(&str, &str); 2] = [("fields", MOVE_FIELDS), ALL_DRIVES];
    const SRC: &str = "/drive/v3/files/source-id";

    async fn metadata(listener: &TcpListener, id: &str, response: Value) {
        let socket = accept(
            listener,
            &format!("{FILES_PATH}/{id}"),
            &[("fields", MOVE_METADATA_FIELDS), ALL_DRIVES],
        )
        .await;
        reply_json(socket, 200, response).await;
    }

    async fn listing(
        listener: &TcpListener,
        parent: &str,
        drive: Option<&str>,
        token: Option<&str>,
        body: Value,
    ) {
        let fields = format!("nextPageToken,incompleteSearch,files({MOVE_FIELDS})");
        let q = format!("'{parent}' in parents and trashed = false");
        let mut query = vec![
            ("fields", fields.as_str()),
            ("pageSize", "1000"),
            ALL_DRIVES,
            ("q", &q),
        ];
        if let Some(token) = token {
            query.push(("pageToken", token));
        }
        if let Some(drive) = drive {
            query.extend([
                ("corpora", "drive"),
                ("driveId", drive),
                ("includeItemsFromAllDrives", "true"),
            ]);
        }
        reply_json(accept(listener, FILES_PATH, &query).await, 200, body).await;
    }

    #[tokio::test]
    async fn renames_exact_shortcut_and_requires_exact_patch_response() {
        for invalid in [None, Some("id"), Some("parents"), Some("wrong-parent")] {
            let (adapter, listener) = adapter_loopback().await;
            let mut src = destination("source-id", "root", "Original");
            src.display_path = "Original.docx".into();
            let dst = adapter
                .rename_destination(&src, "100% new")
                .unwrap()
                .unwrap();
            assert_eq!(dst.key, src.key);
            assert_eq!(dst.display_path, "100%25 new");
            assert!(adapter.rename_destination(&src, "not/a/rename").is_err());
            let (result, ()) = bounded(adapter.move_with_identity(&src, &dst, ExactMoveOptions {
                name: Some("100% new"),
                on_conflict: ConflictResolution::Fail,
                ..ExactMoveOptions::default()
            }), async {
                let mut alias = file("source-id", "Original", SHORTCUT_MIME_TYPE, "canonical-root");
                alias["shortcutDetails"] = json!({
                    "targetId": "never-touch-this-id",
                    "targetMimeType": "application/vnd.google-apps.document"
                });
                metadata(&listener, "source-id", alias.clone()).await;
                metadata(&listener, "root", json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE})).await;
                listing(&listener, "canonical-root", None, None, json!({"files": [alias, file("same-name-other-id", "Original", BINARY_MIME, "canonical-root")]})).await;
                let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
                assert_target(&url, SRC, &META);
                let sock = request_json(sock, &headers, json!({"name": "100% new"})).await;
                let mut moved = file("source-id", "100% new", SHORTCUT_MIME_TYPE, "canonical-root");
                moved["shortcutDetails"] = json!({
                    "targetId": "never-touch-this-id",
                    "targetMimeType": "application/vnd.google-apps.spreadsheet"
                });
                match invalid {
                    Some("id") => moved["id"] = json!("same-name-other-id"),
                    Some("parents") => moved["parents"] = json!(["canonical-root", "other"]),
                    Some("wrong-parent") => moved["parents"] = json!(["other"]),
                    _ => {}
                }
                reply_json(sock, 200, moved).await;
            }).await;
            assert_eq!(result.is_ok(), invalid.is_none());
            if invalid.is_none() {
                let receipt = result.unwrap().unwrap();
                assert_eq!(receipt.after.object.key, src.key);
                assert_eq!(receipt.after.name, "100% new");
                assert_eq!(receipt.after.object.display_path, "100%25 new.xlsx");
            }
            no_connection(&listener);
        }
    }

    #[tokio::test]
    async fn moves_a_child_from_a_folder_shortcut_using_its_physical_parent_id() {
        let (adapter, listener) = adapter_loopback().await;
        let src = destination("source-id", "alias-id", "Alias/File.bin");
        let dst = ObjectRef {
            parent_stable_id: Some(StableId("root".into())),
            display_path: "File.bin".into(),
            ..src.clone()
        };
        let (result, ()) = bounded(
            adapter.move_with_identity(&src, &dst, ExactMoveOptions::default()),
            async {
                metadata(
                    &listener,
                    "source-id",
                    file("source-id", "File.bin", BINARY_MIME, "target-id"),
                )
                .await;
                metadata(
                    &listener,
                    "root",
                    json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
                )
                .await;
                let mut alias = file("alias-id", "Alias", SHORTCUT_MIME_TYPE, "canonical-root");
                alias["shortcutDetails"] = json!({
                    "targetId": "target-id",
                    "targetMimeType": FOLDER_MIME_TYPE
                });
                metadata(&listener, "alias-id", alias.clone()).await;
                let target = file("target-id", "Target", FOLDER_MIME_TYPE, "canonical-root");
                metadata(&listener, "target-id", target.clone()).await;
                metadata(
                    &listener,
                    "root",
                    json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
                )
                .await;
                listing(&listener, "canonical-root", None, None, json!({"files": []})).await;
                let (socket, url, headers) = request(&listener, "PATCH", TOKEN).await;
                assert_target(
                    &url,
                    SRC,
                    &[
                        META[0],
                        META[1],
                        ("addParents", "canonical-root"),
                        ("removeParents", "target-id"),
                    ],
                );
                let socket = request_json(socket, &headers, json!({})).await;
                reply_json(
                    socket,
                    200,
                    file("source-id", "File.bin", BINARY_MIME, "canonical-root"),
                )
                .await;
            },
        )
        .await;
        let receipt = result.unwrap().unwrap();
        assert_eq!(
            receipt.before.object.parent_stable_id,
            Some(StableId("alias-id".into()))
        );
        assert_eq!(
            receipt.after.object.parent_stable_id,
            Some(StableId("root".into()))
        );
        no_connection(&listener);
    }

    #[tokio::test]
    async fn moves_preserve_existing_slash_names_but_never_auto_rename_them() {
        for rename_conflict in [false, true] {
            let (adapter, listener) = adapter_loopback().await;
            let src = destination("source-id", "root", "Sales%2FEMEA");
            let dst = ObjectRef {
                parent_stable_id: Some(StableId("destination-id".into())),
                display_path: "Destination/Sales%2FEMEA".into(),
                ..src.clone()
            };
            let (result, ()) = bounded(
                adapter.move_with_identity(
                    &src,
                    &dst,
                    ExactMoveOptions {
                        on_conflict: if rename_conflict {
                            ConflictResolution::Rename
                        } else {
                            ConflictResolution::Fail
                        },
                        ..ExactMoveOptions::default()
                    },
                ),
                async {
                    metadata(
                        &listener,
                        "source-id",
                        file("source-id", "Sales/EMEA", BINARY_MIME, "canonical-root"),
                    )
                    .await;
                    metadata(
                        &listener,
                        "root",
                        json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
                    )
                    .await;
                    metadata(
                        &listener,
                        "destination-id",
                        file("destination-id", "Destination", FOLDER_MIME_TYPE, "canonical-root"),
                    )
                    .await;
                    let siblings = if rename_conflict {
                        json!({"files": [file("occupied-id", "Sales/EMEA", BINARY_MIME, "destination-id")]})
                    } else {
                        json!({"files": []})
                    };
                    listing(&listener, "destination-id", None, None, siblings).await;
                    if !rename_conflict {
                        let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
                        assert_target(
                            &url,
                            SRC,
                            &[
                                META[0],
                                META[1],
                                ("addParents", "destination-id"),
                                ("removeParents", "canonical-root"),
                            ],
                        );
                        let sock = request_json(sock, &headers, json!({})).await;
                        reply_json(
                            sock,
                            200,
                            file("source-id", "Sales/EMEA", BINARY_MIME, "destination-id"),
                        )
                        .await;
                    }
                },
            )
            .await;
            if rename_conflict {
                assert!(result.is_err());
            } else {
                let receipt = result.unwrap().unwrap();
                assert_eq!(receipt.after.name, "Sales/EMEA");
                assert_eq!(
                    receipt.after.object.display_path,
                    "Destination/Sales%2FEMEA"
                );
            }
            no_connection(&listener);
        }
    }

    #[tokio::test]
    async fn shared_drive_move_checks_destination_and_uses_a_parent_only_patch() {
        for (source_mime, folder_drive, folder_mime, success) in [
            (FOLDER_MIME_TYPE, "team", FOLDER_MIME_TYPE, true),
            (BINARY_MIME, "team", FOLDER_MIME_TYPE, true),
            (FOLDER_MIME_TYPE, "other-team", FOLDER_MIME_TYPE, false),
            (FOLDER_MIME_TYPE, "team", SHORTCUT_MIME_TYPE, false),
        ] {
            let (adapter, listener) = adapter_loopback().await;
            let adapter = adapter
                .shared_drive_catalog(BackendId("fixture-catalog".into()), DriveScope::FullDrive)
                .unwrap();
            let mut src = catalog_object("source-id", "Team/Folder");
            src.parent_stable_id = Some(StableId("team".into()));
            let mut dst = catalog_object("ignored-leaf", "Team/Destination/Folder");
            dst.parent_stable_id = Some(StableId("destination-id".into()));
            let (result, ()) = bounded(adapter.move_with_identity(&src, &dst, ExactMoveOptions::default()), async {
                let mut source = file_in_drive("source-id", "Folder", source_mime, "team", "team");
                source["resourceKey"] = "synthetic-resource-key-source".into();
                metadata(&listener, "source-id", source).await;
                metadata(&listener, "team", json!({"id": "team", "name": "Team", "mimeType": FOLDER_MIME_TYPE, "driveId": "team", "resourceKey":"synthetic-resource-key-old"})).await;
                let mut destination = file_in_drive("destination-id", "Destination", folder_mime, "team", folder_drive);
                destination["resourceKey"] = "synthetic-resource-key-new".into();
                metadata(&listener, "destination-id", destination).await;
                if success {
                    let fields = format!("nextPageToken,incompleteSearch,files({MOVE_FIELDS})");
                    let (socket, _) = keyed_get(&listener, FILES_PATH, &[
                        ("fields", &fields), ("pageSize", "1000"), ALL_DRIVES,
                        ("q", "'destination-id' in parents and trashed = false"),
                        ("corpora", "drive"), ("driveId", "team"), ("includeItemsFromAllDrives", "true"),
                    ], Some("destination-id/synthetic-resource-key-new")).await;
                    reply_json(socket, 200, json!({"files": []})).await;
                    let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
                    assert_target(&url, SRC, &[META[0], META[1], ("addParents", "destination-id"), ("removeParents", "team")]);
                    assert_resource_keys(&url, &headers, Some("source-id/synthetic-resource-key-source,team/synthetic-resource-key-old,destination-id/synthetic-resource-key-new"));
                    let sock = request_json(sock, &headers, json!({})).await;
                    reply_json(sock, 200, file_in_drive("source-id", "Folder", source_mime, "destination-id", "team")).await;
                }
            }).await;
            if success {
                let receipt = result.unwrap().unwrap();
                assert_eq!(receipt.after.object.key, src.key);
                assert!(receipt.after.object.context.is_some());
                assert_eq!(receipt.after.object.parent_stable_id, dst.parent_stable_id);
                assert_eq!(receipt.after.object.display_path, dst.display_path);
            } else {
                assert!(result.is_err());
            }
            no_connection(&listener);
        }
    }

    #[tokio::test]
    async fn refuses_incomplete_ambiguous_and_overwrite_conflicts_before_writing() {
        for case in [
            "incomplete",
            "duplicate",
            "overwrite",
            "stale-parent",
            "other-backend",
        ] {
            let (adapter, listener) = adapter_loopback().await;
            let src = destination("source-id", "root", "Original");
            let mut dst = adapter
                .rename_destination(&src, "Occupied")
                .unwrap()
                .unwrap();
            if case == "other-backend" {
                dst.key.backend_id = BackendId("other".into());
            }
            let policy = if case == "overwrite" {
                ConflictResolution::Overwrite
            } else {
                ConflictResolution::Rename
            };
            let (result, ()) = bounded(adapter.move_object(&src, &dst, MoveOptions { on_conflict: policy }), async {
                if case == "other-backend" { return; }
                let parent = if case == "stale-parent" { "moved-away" } else { "canonical-root" };
                metadata(&listener, "source-id", file("source-id", "Original", BINARY_MIME, parent)).await;
                metadata(&listener, "root", json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE})).await;
                if case == "stale-parent" { return; }
                let first = file("existing", "Occupied", BINARY_MIME, parent);
                listing(&listener, parent, None, None, json!({"files": [first], "nextPageToken": "next"})).await;
                let page = match case {
                    "incomplete" => json!({"incompleteSearch": true}),
                    "duplicate" => json!({"files": [file("another", "Occupied", BINARY_MIME, parent)]}),
                    _ => json!({"files": []}),
                };
                listing(&listener, parent, None, Some("next"), page).await;
            }).await;
            assert!(result.is_err(), "accepted {case}");
            no_connection(&listener);
        }
    }
}

const MOVE_SOURCE_PATH: &str = "/drive/v3/files/move-source";
const MOVE_SOURCE_QUERY: [(&str, &str); 2] = [("fields", MOVE_SOURCE_FIELDS), ALL_DRIVES];

fn move_source_metadata(version: u64, trashed: bool) -> serde_json::Value {
    serde_json::json!({
        "id":"move-source", "name":"binary", "parents":["folder"],
        "mimeType":"application/octet-stream", "size":"4", "headRevisionId":"binary-revision",
        "version":version.to_string(), "trashed":trashed, "explicitlyTrashed":trashed,
    })
}

async fn move_source_get(listener: &TcpListener, body: &serde_json::Value) {
    let socket = accept(listener, MOVE_SOURCE_PATH, &MOVE_SOURCE_QUERY).await;
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn move_source_list(listener: &TcpListener, file: &serde_json::Value) {
    move_source_named_list(listener, file, "binary").await;
}

async fn move_source_named_list(listener: &TcpListener, file: &serde_json::Value, name: &str) {
    let query = format!("'folder' in parents and trashed = false and name = '{name}'");
    let socket = accept(
        listener,
        FILES_PATH,
        &[
            ("fields", PAGE_FIELDS),
            ("pageSize", "1000"),
            ALL_DRIVES,
            ("q", &query),
        ],
    )
    .await;
    reply(
        socket,
        200,
        serde_json::json!({"files":[file]}).to_string().as_bytes(),
    )
    .await;
}

async fn move_source_parent_get(listener: &TcpListener, body: &serde_json::Value) {
    let socket = accept(
        listener,
        "/drive/v3/files/folder",
        &[("fields", FILE_FIELDS), ALL_DRIVES],
    )
    .await;
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn move_source_patch(listener: &TcpListener, trashed: bool, add_parent: bool) -> TcpStream {
    let (mut socket, url, headers) = request(listener, "PATCH", TOKEN).await;
    let mut query = MOVE_SOURCE_QUERY.to_vec();
    if add_parent {
        query.push(("addParents", "folder"));
    }
    assert_target(&url, MOVE_SOURCE_PATH, &query);
    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
    socket.read_exact(&mut bytes).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        serde_json::json!({"trashed":trashed})
    );
    socket.into_inner()
}

#[tokio::test]
async fn drive_move_source_rejects_native_mime_and_fresh_shortcut_listing() {
    for (mime, listed_link) in [
        (FOLDER_MIME_TYPE, false),
        (SHORTCUT_MIME_TYPE, false),
        ("application/vnd.google-apps.document", false),
        ("application/octet-stream", true),
    ] {
        let (client, listener) = loopback(DriveLimits::default()).await;
        let mut source = object("move-source", "binary");
        source.parent_stable_id = Some(StableId("folder".into()));
        let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
        let (result, ()) = bounded(adapter.capture_move_source(&source), async {
            let mut metadata = move_source_metadata(1, false);
            metadata["mimeType"] = mime.into();
            move_source_get(&listener, &metadata).await;
            if listed_link {
                metadata["mimeType"] = SHORTCUT_MIME_TYPE.into();
                move_source_list(&listener, &metadata).await;
            }
        })
        .await;
        assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    }
}

#[tokio::test]
async fn drive_move_source_reconciles_lost_trash_response_and_restores_original_parent() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let mut trashed = move_source_metadata(2, true);
    trashed["parents"] = serde_json::json!([]);
    let ((), ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .unwrap();
            assert!(adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .is_err());
            adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .unwrap();
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            drop(move_source_patch(&listener, true, false).await);
            move_source_get(&listener, &trashed).await;
            move_source_get(&listener, &trashed).await;
            let restored = move_source_metadata(3, false);
            let mut wrong_parent = restored.clone();
            wrong_parent["parents"] = serde_json::json!(["other-folder"]);
            reply(
                move_source_patch(&listener, false, true).await,
                200,
                wrong_parent.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &wrong_parent).await;
            // Only the exact original parent can settle the uncertainty on retry.
            move_source_get(&listener, &restored).await;
        },
    )
    .await;
}

#[tokio::test]
async fn drive_cross_move_recovery_does_not_restore_into_conflicting_name() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let mut changed_trashed = move_source_metadata(2, true);
    changed_trashed["headRevisionId"] = "changed-revision".into();
    changed_trashed["name"] = "changed-name".into();
    let occupant = serde_json::json!({
        "id":"occupant", "name":"changed-name", "mimeType":"application/octet-stream",
        "parents":["folder"],
    });
    let folder = serde_json::json!({
        "id":"folder", "name":"parent", "mimeType":FOLDER_MIME_TYPE,
        "parents":["root"],
    });
    let (result, ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            adapter
                .set_cross_drive_move_trashed(&mut receipt, true)
                .await
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            reply(
                move_source_patch(&listener, true, false).await,
                200,
                changed_trashed.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &changed_trashed).await;
            move_source_parent_get(&listener, &folder).await;
            move_source_named_list(&listener, &occupant, "changed-name").await;
        },
    )
    .await;
    assert!(result.is_err());
    no_connection(&listener);
}

#[tokio::test]
async fn drive_move_source_rejects_mismatched_trash_and_never_guesses_on_retry() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let ((), ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            assert!(adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .is_err());
            assert!(adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .is_err());
            assert!(adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .is_err());
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            let mut mismatched = move_source_metadata(2, true);
            mismatched["id"] = "unrelated".into();
            reply(
                move_source_patch(&listener, true, false).await,
                200,
                mismatched.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &active).await;
            move_source_get(&listener, &active).await;
            let mut raced = move_source_metadata(2, true);
            raced["headRevisionId"] = "different-revision".into();
            move_source_get(&listener, &raced).await;
        },
    )
    .await;
}

const KEY_SENTINEL: &str = "synthetic-resource-key";

fn assert_resource_keys(url: &Url, headers: &HashMap<String, String>, expected: Option<&str>) {
    assert!(!url.as_str().contains(KEY_SENTINEL), "resource key in URL");
    assert!(
        headers.get(RESOURCE_KEYS_HEADER).map(String::as_str) == expected,
        "wrong resource-key header"
    );
}

async fn keyed_get(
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

#[test]
fn resource_key_header_is_sensitive_and_rejects_injection() {
    let client = DriveClient::new(TOKEN).unwrap();
    let request = || client.http.get(client.files_url.clone());
    let keyed = FileAccess {
        id: "file",
        key: Some(KEY_SENTINEL),
    };
    let request_with_key =
        with_resource_keys(request(), [keyed, FileAccess::unkeyed("missing"), keyed])
            .unwrap()
            .build()
            .unwrap();
    let header = &request_with_key.headers()[RESOURCE_KEYS_HEADER];
    assert!(header.is_sensitive());
    assert!(header == "file/synthetic-resource-key");
    assert!(!format!("{request_with_key:?} {header:?}").contains(KEY_SENTINEL));

    assert!(matches!(
        with_resource_keys(
            request(),
            [
                FileAccess {
                    id: "file",
                    key: Some("first-key"),
                },
                FileAccess {
                    id: "file",
                    key: Some("different-key"),
                },
            ],
        ),
        Err(DriveError::InvalidResourceKey)
    ));

    for bad in [",", "/", "\r", "\n", "\t", "\u{7f}", " "] {
        let invalid = format!("{KEY_SENTINEL}{bad}");
        for file in [
            FileAccess {
                id: &invalid,
                ..keyed
            },
            FileAccess {
                key: Some(&invalid),
                ..keyed
            },
        ] {
            let Err(error) = with_resource_keys(request(), [file]) else {
                panic!("invalid key entry accepted");
            };
            assert!(!format!("{error} {error:?}").contains(KEY_SENTINEL));
        }
    }
}

#[tokio::test]
async fn resource_keys_follow_shortcut_folders_and_exact_children() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let ((), ()) = bounded(async {
        let root = object("root", "");
        let page = adapter.list_names(&root, None).await.unwrap();
        let alias = &page.entries[0].name().object_ref;
        let page = adapter.list_names(alias, None).await.unwrap();
        let child = &page.entries[0].name().object_ref;
        assert_eq!(child.parent_stable_id.as_ref(), Some(&alias.key.stable_id));
        assert!(!format!("{page:?} {:?}", child.context).contains(KEY_SENTINEL));
        let cursor = page.next_cursor.unwrap();
        assert!(!cursor.0.contains(KEY_SENTINEL));
        let read = adapter.read(child, Some(ByteRange { offset: 1, length: Some(1) })).await.unwrap();
        assert_eq!(read.content_range.unwrap().offset, 1);
        let renamed = adapter.rename_destination(child, "renamed.bin").unwrap().unwrap();
        // Trash addresses the alias's child ID and its logical parent, not the resolved folder.
        adapter.delete(&renamed, DeleteMode::Trash).await.unwrap();
    }, async {
        let alias = json!({"id":"alias-id", "name":"Alias", "mimeType":SHORTCUT_MIME_TYPE,
            "resourceKey":"synthetic-resource-key-alias", "parents":["canonical-root"],
            "shortcutDetails":{"targetId":"target-id", "targetMimeType":FOLDER,
                "targetResourceKey":"synthetic-resource-key-hint"}});
        children(&listener, "'root' in parents and trashed = false", None, json!({"files":[alias]})).await;
        let (socket, _) = keyed_get(&listener, SHORTCUT_PATH, &METADATA_QUERY, Some("alias-id/synthetic-resource-key-alias")).await;
        // Omission by files.get must not lose the verified alias key in this operation.
        let mut metadata = alias.clone();
        metadata.as_object_mut().unwrap().remove("resourceKey");
        reply_json(socket, 200, metadata).await;
        let (socket, _) = keyed_get(&listener, SHORTCUT_TARGET_PATH, &METADATA_QUERY, Some("target-id/synthetic-resource-key-hint")).await;
        reply_json(socket, 200, json!({"id":"target-id", "name":"Target", "mimeType":FOLDER,
            "parents":["canonical-root"], "resourceKey":"synthetic-resource-key-folder"})).await;
        parent_metadata(&listener, "root", json!({"id":"canonical-root", "name":"My Drive", "mimeType":FOLDER})).await;
        let (socket, _) = keyed_get(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", "'target-id' in parents and trashed = false")], Some("target-id/synthetic-resource-key-folder")).await;
        reply_json(socket, 200, json!({"nextPageToken":"second-page", "files":[{"id":"child-id", "name":"child.bin", "mimeType":BINARY_MIME, "resourceKey":"synthetic-resource-key-child"}]})).await;
        let path = "/drive/v3/files/child-id";
        let key = Some("child-id/synthetic-resource-key-child");
        let (socket, _) = keyed_get(&listener, path, &METADATA_QUERY, key).await;
        reply_json(socket, 200, file("child-id", "child.bin", BINARY_MIME, "target-id")).await;
        let (mut socket, headers) = keyed_get(&listener, path, &MEDIA_QUERY, key).await;
        assert_eq!(headers["range"], "bytes=1-1");
        media_headers(&mut socket, 206, "Content-Length: 1\r\nContent-Range: bytes 1-1/2\r\n").await;
        socket.write_all(b"b").await.unwrap();
        let (socket, url, headers) = request(&listener, "PATCH", TOKEN).await;
        assert_target(&url, path, &WRITE_QUERY);
        assert_resource_keys(&url, &headers, Some("child-id/synthetic-resource-key-child,alias-id/synthetic-resource-key-alias"));
        let socket = request_json(socket, &headers, json!({"trashed":true})).await;
        let mut trashed = file("child-id", "child.bin", BINARY_MIME, "target-id");
        trashed["trashed"] = true.into();
        reply_json(socket, 200, trashed).await;
    }).await;
    no_connection(&listener);
}

#[tokio::test]
async fn shortcut_resource_key_is_not_substituted_when_target_key_is_absent() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let (error, ()) = bounded(
        async {
            let page = adapter.list_names(&object("root", ""), None).await.unwrap();
            adapter
                .read(&page.entries[0].name().object_ref, None)
                .await
                .err()
                .expect("expected access denial")
        },
        async {
            let mut alias = shortcut();
            alias["resourceKey"] = KEY_SENTINEL.into();
            children(
                &listener,
                "'root' in parents and trashed = false",
                None,
                json!({"files":[alias]}),
            )
            .await;
            let (socket, _) = keyed_get(
                &listener,
                SHORTCUT_PATH,
                &METADATA_QUERY,
                Some("alias-id/synthetic-resource-key"),
            )
            .await;
            reply_json(socket, 200, alias).await;
            // No targetResourceKey: the alias key must never be sent for the target ID.
            let socket = accept(&listener, SHORTCUT_TARGET_PATH, &METADATA_QUERY).await;
            reply_json(socket, 403, json!({"error":KEY_SENTINEL})).await;
        },
    )
    .await;
    assert!(matches!(error, BackendError::PermissionDenied { .. }));
    assert!(!format!("{error} {error:?}").contains(KEY_SENTINEL));
    no_connection(&listener);
}

#[tokio::test]
async fn resource_keys_protect_upload_initiation_but_stay_out_of_the_session() {
    use serde_json::json;
    let (adapter, listener) = adapter_loopback().await;
    let ((), ()) = bounded(async {
        let root = adapter.list_names(&object("root", ""), None).await.unwrap();
        let folder = &root.entries[0].name().object_ref;
        let listing = adapter.list_names(folder, None).await.unwrap();
        let existing = &listing.entries[0].name().object_ref;
        let pending = adapter.object_ref_for_child(folder, "new.bin").unwrap().unwrap();
        adapter.write_object(&pending, vec![7], ConflictResolution::Fail).await.unwrap();
        adapter.write_object(existing, vec![7], ConflictResolution::Overwrite).await.unwrap();
    }, async {
        let parent_key = Some("parent-id/synthetic-resource-key-folder");
        let parent = folder_metadata("parent-id");
        let mut listed_parent = parent.clone();
        listed_parent["resourceKey"] = "synthetic-resource-key-folder".into();
        children(&listener, "'root' in parents and trashed = false", None, json!({"files":[listed_parent]})).await;
        let parent_path = "/drive/v3/files/parent-id";
        let (socket, _) = keyed_get(&listener, parent_path, &METADATA_QUERY, parent_key).await;
        reply_json(socket, 200, parent.clone()).await;
        let mut existing = file("existing-id", "existing.bin", BINARY_MIME, "parent-id");
        existing["resourceKey"] = "synthetic-resource-key-file".into();
        let list = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ALL_DRIVES, ("q", "'parent-id' in parents and trashed = false")];
        let (socket, _) = keyed_get(&listener, FILES_PATH, &list, parent_key).await;
        reply_json(socket, 200, json!({"files":[existing]})).await;
        for overwrite in [false, true] {
            let (socket, _) = keyed_get(&listener, parent_path, &METADATA_QUERY, parent_key).await;
            reply_json(socket, 200, parent.clone()).await;
            let (method, upload_path, keys, payload, mut result) = if overwrite {
                let (socket, _) = keyed_get(&listener, "/drive/v3/files/existing-id", &WRITE_QUERY, Some("existing-id/synthetic-resource-key-file")).await;
                reply_json(socket, 200, existing.clone()).await;
                ("PATCH", "/upload/drive/v3/files/existing-id", Some("existing-id/synthetic-resource-key-file,parent-id/synthetic-resource-key-folder"), json!({}), existing.clone())
            } else {
                let mut list = list;
                list[3].1 = "'parent-id' in parents and trashed = false and name = 'new.bin'";
                let (socket, _) = keyed_get(&listener, FILES_PATH, &list, parent_key).await;
                reply_json(socket, 200, json!({"files":[]})).await;
                ("POST", UPLOAD_PATH, parent_key, json!({"name":"new.bin", "parents":["parent-id"]}), file("new-id", "new.bin", BINARY_MIME, "parent-id"))
            };
            let (socket, url, headers) = request(&listener, method, TOKEN).await;
            assert_target(&url, upload_path, &[("uploadType", "resumable"), ("fields", WRITE_FIELDS), ALL_DRIVES]);
            assert_resource_keys(&url, &headers, keys);
            let socket = request_json(socket, &headers, payload).await;
            start_session(socket, &listener, UPLOAD_PATH).await;
            let socket = chunk(&listener, UPLOAD_PATH, BINARY_MIME, Some("bytes 0-0/1"), &[7]).await;
            result["size"] = "1".into();
            reply_json(socket, 200, result).await;
        }
    }).await;
    no_connection(&listener);
}
