use super::super::*;
use super::common::*;
use futures_util::FutureExt;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        list::ListedEntry,
        metadata::MetadataLevel,
        object::StableId,
        options::{ConflictResolution, DeleteMode},
    },
};
use oauth::DriveScope;
use std::time::SystemTime;
use tokio::net::TcpListener;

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
            assert_eq!(folder.ctime, Some(SystemTime::UNIX_EPOCH - Duration::from_millis(250)));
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
            reply(socket, 200, br#"{"files":[{"id":"file-id","name":"Sales/EMEA","mimeType":"application/octet-stream","size":"42"},{"id":"folder-id","name":"Sales%2FEMEA","createdTime":"1969-12-31T23:59:59.750Z","mimeType":"application/vnd.google-apps.folder"},{"id":"normal-id","name":"Projects","mimeType":"application/octet-stream","size":"7"}]}"#).await;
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
            assert_eq!(file.ctime, Some(SystemTime::UNIX_EPOCH));
            assert_eq!(file.etag, None);
            let folder = adapter.get_metadata(&object("folder-id", "ignored"), MetadataLevel::L3).await.unwrap();
            assert_eq!(folder.level, MetadataLevel::L1);
            assert!(folder.is_dir);
            assert_eq!(folder.size, None);
            assert_eq!(folder.mtime, None);
        },
        async {
            let socket = accept(&listener, "/drive/v3/files/object%2F%25%3F", &METADATA_QUERY).await;
            reply(socket, 200, br#"{"id":"object/%?","name":"photo","mimeType":"image/jpeg","size":"123","createdTime":"1970-01-01T00:00:00Z","modifiedTime":"1970-01-01T01:00:01.250+01:00"}"#).await;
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
