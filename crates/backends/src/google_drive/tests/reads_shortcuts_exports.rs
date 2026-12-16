use super::super::*;
use super::common::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{error::BackendError, list::ListedEntry, options::DeleteMode},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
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
