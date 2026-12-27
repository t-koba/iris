use super::super::*;
use super::common::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{error::BackendError, object::BackendId},
};
use oauth::DriveScope;
use std::{
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::Notify, time::timeout};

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
        let socket = accept(&listener, path, &[("fields", "id,name,mimeType,parents,size,createdTime,modifiedTime,driveId,trashed,capabilities(canDownload),resourceKey,shortcutDetails(targetId,targetResourceKey)"), ALL_DRIVES]).await;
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
