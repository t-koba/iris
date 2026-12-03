use super::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        list::ListedEntry,
        metadata::MetadataLevel,
        object::{BackendId, ObjectKey, ObjectRef, StableId},
        options::ConflictResolution,
    },
};
use std::{
    future::Future,
    net::Ipv4Addr,
    sync::atomic::{AtomicUsize, Ordering},
    time::SystemTime,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

// Fixture only. Assertions about Authorization never print its value.
const TOKEN: &str = "synthetic-drive-token";
const FILES_PATH: &str = "/drive/v3/files";
const PAGE_FIELDS: &str =
    "nextPageToken,incompleteSearch,files(id,name,mimeType,size,modifiedTime)";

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
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let target = line
        .strip_prefix("GET ")
        .and_then(|line| line.strip_suffix(" HTTP/1.1\r\n"))
        .expect("expected an HTTP GET");
    assert!(
        !target.contains(expected_token),
        "authorization leaked into request target"
    );
    let url = Url::parse(&format!("http://localhost{target}")).unwrap();
    assert_eq!(url.path(), path);
    let mut actual = url.query_pairs();
    for &(key, value) in query {
        assert!(
            actual.next().is_some_and(|(k, v)| k == key && v == value),
            "wrong query parameter"
        );
    }
    assert!(actual.next().is_none(), "extra query parameter");

    let mut authorized = false;
    let mut range = None;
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
            if name.eq_ignore_ascii_case("range") {
                assert!(range.replace(value.trim().to_owned()).is_none());
            }
        }
    }
    assert!(authorized, "missing Authorization header");
    assert_eq!(range.as_deref(), expected_range);
    socket.into_inner()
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
                client.list_files(None, None).await.unwrap();
            }
        },
        async {
            let query = [("fields", PAGE_FIELDS), ("pageSize", "1000")];
            for token in [TOKEN, ROTATED] {
                let socket = accept_request(&listener, FILES_PATH, &query, token, None).await;
                reply(socket, 200, br#"{"files":[]}"#).await;
            }
        },
    )
    .await;
}

async fn list_auth_error(client: &DriveClient, listener: &TcpListener) -> DriveError {
    let error = timeout(Duration::from_secs(5), client.list_files(None, None))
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
        let first = client.list_files(Some(query), None).await.unwrap();
        assert!(first.files.is_empty());
        assert_eq!(first.next_page_token.as_deref(), Some(cursor));
        let last = client.list_files(Some(query), first.next_page_token.as_deref()).await.unwrap();
        assert!(last.next_page_token.is_none());
        assert!(last.incomplete_search);
        assert_eq!(last.files.len(), 1);
        assert_eq!(last.files[0].id, "folder-1");
        assert!(last.files[0].size.is_none());
    }, async {
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ("q", query)]).await;
        reply(socket, 200, br#"{"nextPageToken":"next+/=&%","files":[]}"#).await;
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000"), ("q", query), ("pageToken", cursor)]).await;
        reply(socket, 200, br#"{"incompleteSearch":true,"files":[{"id":"folder-1","name":"sample","mimeType":"application/vnd.google-apps.folder"}]}"#).await;
    }).await;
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
        let (stream, length) = client.download(id).await.unwrap();
        assert_eq!(length, Some(binary.len() as u64));
        assert_eq!(collect(stream).await, binary);
        assert_eq!(collect(client.export(id, export_mime).await.unwrap()).await, b"<svg/>");
    }, async {
        let socket = accept(&listener, path, &[("fields", "id,name,mimeType,size,modifiedTime")]).await;
        reply(socket, 200, br#"{"id":"one/%?#","name":"test.bin","mimeType":"application/octet-stream","size":"257","modifiedTime":"2026-01-01T00:00:00Z"}"#).await;
        let socket = accept(&listener, path, &[("alt", "media")]).await;
        reply(socket, 200, &binary).await;
        let socket = accept(&listener, &format!("{path}/export"), &[("mimeType", export_mime)]).await;
        reply(socket, 200, b"<svg/>").await;
    }).await;
}

#[tokio::test]
async fn sanitizes_api_errors_and_refuses_same_origin_redirects() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    bounded(async {
        let error = client.list_files(None, None).await.err().expect("expected a status error");
        assert_eq!(error, DriveError::Status(StatusCode::FORBIDDEN));
        assert_eq!(error.to_string(), "Google Drive returned HTTP 403");
        assert!(matches!(client.metadata("test").await, Err(DriveError::InvalidJson)));
        let error = client.download("test").await.err().expect("expected a redirect error");
        assert_eq!(error, DriveError::Status(StatusCode::FOUND));
    }, async {
        let socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000")]).await;
        reply(socket, 403, br#"{"error":{"code":403,"message":"fixture-only detail"}}"#).await;
        let socket = accept(&listener, "/drive/v3/files/test", &[("fields", FILE_FIELDS)]).await;
        reply(socket, 200, b"not JSON").await;
        let mut socket = accept(&listener, "/drive/v3/files/test", &[("alt", "media")]).await;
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
        let (result, ()) = bounded(client.list_files(None, None), async {
            let mut socket = accept(&listener, FILES_PATH, &[("fields", PAGE_FIELDS), ("pageSize", "1000")]).await;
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
        let mut socket = accept(&listener, "/drive/v3/files/test", &[("alt", "media")]).await;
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
        local_path_is_lossy: false,
    }
}

async fn adapter_loopback() -> (GoogleDriveAdapter, TcpListener) {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let adapter = GoogleDriveAdapter::new(client, BackendId("fixture-drive".into()));
    (adapter, listener)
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
                let socket = accept(&listener, "/drive/v3/files/root", &[("fields", FILE_FIELDS)]).await;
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
            assert_eq!(first.next_cursor.as_ref().unwrap().0, cursor);
            let last = adapter.list_names(&dir, first.next_cursor).await.unwrap();
            assert!(last.next_cursor.is_none());
            let [ListedEntry::WithMeta(file), ListedEntry::WithMeta(folder)] = last.entries.as_slice() else {
                panic!("expected two entries with L1 metadata");
            };
            assert!(!file.name.is_dir);
            assert_eq!(file.size, Some(42));
            assert!(folder.name.is_dir);
            assert_eq!(folder.size, None);
            for (entry, id) in [(&file.name, "file-id"), (&folder.name, "folder-id")] {
                assert_eq!(entry.name, "same name");
                assert!(!entry.is_symlink);
                assert!(!entry.is_inaccessible);
                assert_eq!(entry.object_ref.display_path, "parent/same name");
                assert_eq!(entry.object_ref.key.backend_id, dir.key.backend_id);
                assert_eq!(entry.object_ref.parent_stable_id.as_ref(), Some(&dir.key.stable_id));
                assert_eq!(adapter.get_stable_id(&entry.object_ref).await.unwrap().0, id);
            }
        },
        async {
            let query = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ("q", q), ("pageToken", cursor)];
            let socket = accept(&listener, FILES_PATH, &query[..3]).await;
            reply(socket, 200, br#"{"files":[],"nextPageToken":"next+/=&%"}"#).await;
            let socket = accept(&listener, FILES_PATH, &query).await;
            reply(socket, 200, br#"{"files":[{"id":"file-id","name":"same name","mimeType":"application/octet-stream","size":"42"},{"id":"folder-id","name":"same name","mimeType":"application/vnd.google-apps.folder"}]}"#).await;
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
            let socket = accept(&listener, "/drive/v3/files/object%2F%25%3F", &[("fields", FILE_FIELDS)]).await;
            reply(socket, 200, br#"{"id":"object/%?","name":"photo","mimeType":"image/jpeg","size":"123","modifiedTime":"1970-01-01T01:00:01.250+01:00"}"#).await;
            let socket = accept(&listener, "/drive/v3/files/folder-id", &[("fields", FILE_FIELDS)]).await;
            reply(socket, 200, br#"{"id":"folder-id","name":"folder","mimeType":"application/vnd.google-apps.folder"}"#).await;
        },
    ).await;
}

#[tokio::test]
async fn adapter_rejects_incomplete_search_even_with_entries_and_a_cursor() {
    let (adapter, listener) = adapter_loopback().await;
    let root = object("root", "");
    let (result, ()) = bounded(adapter.list_names(&root, None), async {
        let query = [("fields", PAGE_FIELDS), ("pageSize", "1000"), ("q", "'root' in parents and trashed = false")];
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
                let socket = accept(
                    &listener,
                    "/drive/v3/files/file-id",
                    &[("fields", FILE_FIELDS)],
                )
                .await;
                reply(socket, status, b"fixture-only detail").await;
            }
            let socket = accept_media(&listener, None).await;
            reply(socket, 503, b"fixture-only detail").await;
        },
    )
    .await;
}

#[tokio::test]
async fn adapter_rejects_stream_writes_without_polling_the_reader() {
    use futures_util::FutureExt;

    let (adapter, _listener) = adapter_loopback().await;
    let (_writer, reader) = tokio::io::duplex(1);
    let result = adapter
        .write_from_reader(
            &object("file-id", "display.txt"),
            Box::pin(reader),
            Some(1),
            ConflictResolution::Overwrite,
        )
        .now_or_never();
    assert!(matches!(
        result,
        Some(Err(BackendError::Unsupported {
            operation: "write_from_reader"
        }))
    ));
}

const MEDIA_PATH: &str = "/drive/v3/files/file-id";
const BINARY_MIME: &str = "application/octet-stream";

async fn serve_read_metadata(listener: &TcpListener, id: &str, mime: &str) {
    let socket = accept(listener, MEDIA_PATH, &[("fields", FILE_FIELDS)]).await;
    let body = serde_json::json!({"id": id, "name": "test.bin", "mimeType": mime, "size": "5"});
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn accept_media(listener: &TcpListener, range: Option<&str>) -> TcpStream {
    serve_read_metadata(listener, "file-id", BINARY_MIME).await;
    accept_request(listener, MEDIA_PATH, &[("alt", "media")], TOKEN, range).await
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
async fn adapter_reports_the_served_range_and_length() {
    let (adapter, listener) = adapter_loopback().await;
    assert!(adapter.capabilities().can_range_read);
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
                let mut socket = accept_request(
                    &listener,
                    MEDIA_PATH,
                    &[("alt", "media")],
                    TOKEN,
                    Some(request),
                )
                .await;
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
            "application/vnd.google-apps.document",
            None,
            "read Google Drive native files or shortcuts",
        ),
        (
            "file-id",
            "application/vnd.google-apps.shortcut",
            Some((0, 1)),
            "read Google Drive native files or shortcuts",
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
    }
}
