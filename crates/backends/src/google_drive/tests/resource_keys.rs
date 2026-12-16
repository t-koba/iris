use super::super::*;
use super::common::*;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        options::{ConflictResolution, DeleteMode},
    },
};
use tokio::io::AsyncWriteExt;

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
