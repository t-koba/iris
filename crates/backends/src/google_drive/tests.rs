use super::*;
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
use std::{future::Future, net::Ipv4Addr, time::SystemTime};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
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

async fn accept(listener: &TcpListener, path: &str, query: &[(&str, &str)]) -> TcpStream {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let target = line
        .strip_prefix("GET ")
        .and_then(|line| line.strip_suffix(" HTTP/1.1\r\n"))
        .expect("expected an HTTP GET");
    assert!(
        !target.contains(TOKEN),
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
                value.trim().strip_prefix("Bearer ") == Some(TOKEN),
                "wrong Authorization"
            );
            authorized = true;
        } else {
            assert!(
                !value.contains(TOKEN),
                "authorization leaked into another header"
            );
        }
    }
    assert!(authorized, "missing Authorization header");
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
    assert!(client.authorization.is_sensitive());
    assert!(!format!("{:?}", client.authorization).contains(TOKEN));
    assert!(matches!(
        DriveClient::new("bad\r\nheader"),
        Err(DriveError::InvalidToken)
    ));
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
        assert_eq!(collect(client.download(id).await.unwrap()).await, binary);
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
    let mut stream = response.unwrap();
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
