use super::*;
use std::{future::Future, net::Ipv4Addr};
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
    let files_url = format!("http://{}{FILES_PATH}", listener.local_addr().unwrap());
    let client = DriveClient {
        http: http_builder(limits).unwrap().no_proxy().build().unwrap(),
        files_url: Url::parse(&files_url).unwrap(),
        authorization: bearer_header(TOKEN).unwrap(),
        max_json_bytes: limits.max_json_bytes,
    };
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
