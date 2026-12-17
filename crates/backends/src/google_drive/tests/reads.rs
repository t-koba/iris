use super::super::*;
use super::common::*;
use futures_util::FutureExt;
use iris_core_domain::{backend_adapter::BackendAdapter, types::error::BackendError};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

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
