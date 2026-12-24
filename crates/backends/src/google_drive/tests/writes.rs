use super::super::*;
use super::common::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{error::BackendError, object::BackendId, options::ConflictResolution},
};
use std::net::Ipv4Addr;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};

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
    let (result, ()) = bounded(
        adapter.write_from_reader(
            &dst,
            Box::pin(std::io::Cursor::new(vec![7])),
            Some(1),
            ConflictResolution::Rename,
        ),
        async {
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
    let outcome = result.expect("renamed upload");
    let destination = outcome.destination.expect("exact committed object");
    assert_eq!(destination.key.stable_id.0, "new");
    assert_eq!(destination.display_path, "elsewhere/sample (2).bin");
    assert_eq!(
        destination
            .parent_stable_id
            .as_ref()
            .map(|id| id.0.as_str()),
        Some("parent-id")
    );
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
