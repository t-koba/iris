use super::super::*;
use super::common::*;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{error::BackendError, list::ListedEntry},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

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
