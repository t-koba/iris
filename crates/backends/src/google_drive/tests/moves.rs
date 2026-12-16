use super::super::*;
use super::common::*;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        object::{BackendId, ObjectRef, StableId},
        options::{ConflictResolution, ExactMoveOptions, MoveOptions},
    },
};
use oauth::DriveScope;
use serde_json::{json, Value};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};

const META: [(&str, &str); 2] = [("fields", MOVE_FIELDS), ALL_DRIVES];
const SRC: &str = "/drive/v3/files/source-id";

async fn metadata(listener: &TcpListener, id: &str, response: Value) {
    let socket = accept(
        listener,
        &format!("{FILES_PATH}/{id}"),
        &[("fields", MOVE_METADATA_FIELDS), ALL_DRIVES],
    )
    .await;
    reply_json(socket, 200, response).await;
}

async fn listing(
    listener: &TcpListener,
    parent: &str,
    drive: Option<&str>,
    token: Option<&str>,
    body: Value,
) {
    let fields = format!("nextPageToken,incompleteSearch,files({MOVE_FIELDS})");
    let q = format!("'{parent}' in parents and trashed = false");
    let mut query = vec![
        ("fields", fields.as_str()),
        ("pageSize", "1000"),
        ALL_DRIVES,
        ("q", &q),
    ];
    if let Some(token) = token {
        query.push(("pageToken", token));
    }
    if let Some(drive) = drive {
        query.extend([
            ("corpora", "drive"),
            ("driveId", drive),
            ("includeItemsFromAllDrives", "true"),
        ]);
    }
    reply_json(accept(listener, FILES_PATH, &query).await, 200, body).await;
}

#[tokio::test]
async fn renames_exact_shortcut_and_requires_exact_patch_response() {
    for invalid in [None, Some("id"), Some("parents"), Some("wrong-parent")] {
        let (adapter, listener) = adapter_loopback().await;
        let mut src = destination("source-id", "root", "Original");
        src.display_path = "Original.docx".into();
        let dst = adapter
            .rename_destination(&src, "100% new")
            .unwrap()
            .unwrap();
        assert_eq!(dst.key, src.key);
        assert_eq!(dst.display_path, "100%25 new");
        assert!(adapter.rename_destination(&src, "not/a/rename").is_err());
        let (result, ()) = bounded(adapter.move_with_identity(&src, &dst, ExactMoveOptions {
            name: Some("100% new"),
            on_conflict: ConflictResolution::Fail,
            ..ExactMoveOptions::default()
        }), async {
            let mut alias = file("source-id", "Original", SHORTCUT_MIME_TYPE, "canonical-root");
            alias["shortcutDetails"] = json!({
                "targetId": "never-touch-this-id",
                "targetMimeType": "application/vnd.google-apps.document"
            });
            metadata(&listener, "source-id", alias.clone()).await;
            metadata(&listener, "root", json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE})).await;
            listing(&listener, "canonical-root", None, None, json!({"files": [alias, file("same-name-other-id", "Original", BINARY_MIME, "canonical-root")]})).await;
            let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
            assert_target(&url, SRC, &META);
            let sock = request_json(sock, &headers, json!({"name": "100% new"})).await;
            let mut moved = file("source-id", "100% new", SHORTCUT_MIME_TYPE, "canonical-root");
            moved["shortcutDetails"] = json!({
                "targetId": "never-touch-this-id",
                "targetMimeType": "application/vnd.google-apps.spreadsheet"
            });
            match invalid {
                Some("id") => moved["id"] = json!("same-name-other-id"),
                Some("parents") => moved["parents"] = json!(["canonical-root", "other"]),
                Some("wrong-parent") => moved["parents"] = json!(["other"]),
                _ => {}
            }
            reply_json(sock, 200, moved).await;
        }).await;
        assert_eq!(result.is_ok(), invalid.is_none());
        if invalid.is_none() {
            let receipt = result.unwrap().unwrap();
            assert_eq!(receipt.after.object.key, src.key);
            assert_eq!(receipt.after.name, "100% new");
            assert_eq!(receipt.after.object.display_path, "100%25 new.xlsx");
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn moves_a_child_from_a_folder_shortcut_using_its_physical_parent_id() {
    let (adapter, listener) = adapter_loopback().await;
    let src = destination("source-id", "alias-id", "Alias/File.bin");
    let dst = ObjectRef {
        parent_stable_id: Some(StableId("root".into())),
        display_path: "File.bin".into(),
        ..src.clone()
    };
    let (result, ()) = bounded(
        adapter.move_with_identity(&src, &dst, ExactMoveOptions::default()),
        async {
            metadata(
                &listener,
                "source-id",
                file("source-id", "File.bin", BINARY_MIME, "target-id"),
            )
            .await;
            metadata(
                &listener,
                "root",
                json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
            )
            .await;
            let mut alias = file("alias-id", "Alias", SHORTCUT_MIME_TYPE, "canonical-root");
            alias["shortcutDetails"] = json!({
                "targetId": "target-id",
                "targetMimeType": FOLDER_MIME_TYPE
            });
            metadata(&listener, "alias-id", alias.clone()).await;
            let target = file("target-id", "Target", FOLDER_MIME_TYPE, "canonical-root");
            metadata(&listener, "target-id", target.clone()).await;
            metadata(
                &listener,
                "root",
                json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
            )
            .await;
            listing(
                &listener,
                "canonical-root",
                None,
                None,
                json!({"files": []}),
            )
            .await;
            let (socket, url, headers) = request(&listener, "PATCH", TOKEN).await;
            assert_target(
                &url,
                SRC,
                &[
                    META[0],
                    META[1],
                    ("addParents", "canonical-root"),
                    ("removeParents", "target-id"),
                ],
            );
            let socket = request_json(socket, &headers, json!({})).await;
            reply_json(
                socket,
                200,
                file("source-id", "File.bin", BINARY_MIME, "canonical-root"),
            )
            .await;
        },
    )
    .await;
    let receipt = result.unwrap().unwrap();
    assert_eq!(
        receipt.before.object.parent_stable_id,
        Some(StableId("alias-id".into()))
    );
    assert_eq!(
        receipt.after.object.parent_stable_id,
        Some(StableId("root".into()))
    );
    no_connection(&listener);
}

#[tokio::test]
async fn moves_preserve_existing_slash_names_but_never_auto_rename_them() {
    for rename_conflict in [false, true] {
        let (adapter, listener) = adapter_loopback().await;
        let src = destination("source-id", "root", "Sales%2FEMEA");
        let dst = ObjectRef {
            parent_stable_id: Some(StableId("destination-id".into())),
            display_path: "Destination/Sales%2FEMEA".into(),
            ..src.clone()
        };
        let (result, ()) = bounded(
            adapter.move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    on_conflict: if rename_conflict {
                        ConflictResolution::Rename
                    } else {
                        ConflictResolution::Fail
                    },
                    ..ExactMoveOptions::default()
                },
            ),
            async {
                metadata(
                    &listener,
                    "source-id",
                    file("source-id", "Sales/EMEA", BINARY_MIME, "canonical-root"),
                )
                .await;
                metadata(
                    &listener,
                    "root",
                    json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE}),
                )
                .await;
                metadata(
                    &listener,
                    "destination-id",
                    file("destination-id", "Destination", FOLDER_MIME_TYPE, "canonical-root"),
                )
                .await;
                let siblings = if rename_conflict {
                    json!({"files": [file("occupied-id", "Sales/EMEA", BINARY_MIME, "destination-id")]})
                } else {
                    json!({"files": []})
                };
                listing(&listener, "destination-id", None, None, siblings).await;
                if !rename_conflict {
                    let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
                    assert_target(
                        &url,
                        SRC,
                        &[
                            META[0],
                            META[1],
                            ("addParents", "destination-id"),
                            ("removeParents", "canonical-root"),
                        ],
                    );
                    let sock = request_json(sock, &headers, json!({})).await;
                    reply_json(
                        sock,
                        200,
                        file("source-id", "Sales/EMEA", BINARY_MIME, "destination-id"),
                    )
                    .await;
                }
            },
        )
        .await;
        if rename_conflict {
            assert!(result.is_err());
        } else {
            let receipt = result.unwrap().unwrap();
            assert_eq!(receipt.after.name, "Sales/EMEA");
            assert_eq!(
                receipt.after.object.display_path,
                "Destination/Sales%2FEMEA"
            );
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn shared_drive_move_checks_destination_and_uses_a_parent_only_patch() {
    for (source_mime, folder_drive, folder_mime, success) in [
        (FOLDER_MIME_TYPE, "team", FOLDER_MIME_TYPE, true),
        (BINARY_MIME, "team", FOLDER_MIME_TYPE, true),
        (FOLDER_MIME_TYPE, "other-team", FOLDER_MIME_TYPE, false),
        (FOLDER_MIME_TYPE, "team", SHORTCUT_MIME_TYPE, false),
    ] {
        let (adapter, listener) = adapter_loopback().await;
        let adapter = adapter
            .shared_drive_catalog(BackendId("fixture-catalog".into()), DriveScope::FullDrive)
            .unwrap();
        let mut src = catalog_object("source-id", "Team/Folder");
        src.parent_stable_id = Some(StableId("team".into()));
        let mut dst = catalog_object("ignored-leaf", "Team/Destination/Folder");
        dst.parent_stable_id = Some(StableId("destination-id".into()));
        let (result, ()) = bounded(adapter.move_with_identity(&src, &dst, ExactMoveOptions::default()), async {
            let mut source = file_in_drive("source-id", "Folder", source_mime, "team", "team");
            source["resourceKey"] = "synthetic-resource-key-source".into();
            metadata(&listener, "source-id", source).await;
            metadata(&listener, "team", json!({"id": "team", "name": "Team", "mimeType": FOLDER_MIME_TYPE, "driveId": "team", "resourceKey":"synthetic-resource-key-old"})).await;
            let mut destination = file_in_drive("destination-id", "Destination", folder_mime, "team", folder_drive);
            destination["resourceKey"] = "synthetic-resource-key-new".into();
            metadata(&listener, "destination-id", destination).await;
            if success {
                let fields = format!("nextPageToken,incompleteSearch,files({MOVE_FIELDS})");
                let (socket, _) = keyed_get(&listener, FILES_PATH, &[
                    ("fields", &fields), ("pageSize", "1000"), ALL_DRIVES,
                    ("q", "'destination-id' in parents and trashed = false"),
                    ("corpora", "drive"), ("driveId", "team"), ("includeItemsFromAllDrives", "true"),
                ], Some("destination-id/synthetic-resource-key-new")).await;
                reply_json(socket, 200, json!({"files": []})).await;
                let (sock, url, headers) = request(&listener, "PATCH", TOKEN).await;
                assert_target(&url, SRC, &[META[0], META[1], ("addParents", "destination-id"), ("removeParents", "team")]);
                assert_resource_keys(&url, &headers, Some("source-id/synthetic-resource-key-source,team/synthetic-resource-key-old,destination-id/synthetic-resource-key-new"));
                let sock = request_json(sock, &headers, json!({})).await;
                reply_json(sock, 200, file_in_drive("source-id", "Folder", source_mime, "destination-id", "team")).await;
            }
        }).await;
        if success {
            let receipt = result.unwrap().unwrap();
            assert_eq!(receipt.after.object.key, src.key);
            assert!(receipt.after.object.context.is_some());
            assert_eq!(receipt.after.object.parent_stable_id, dst.parent_stable_id);
            assert_eq!(receipt.after.object.display_path, dst.display_path);
        } else {
            assert!(result.is_err());
        }
        no_connection(&listener);
    }
}

#[tokio::test]
async fn refuses_incomplete_ambiguous_and_overwrite_conflicts_before_writing() {
    for case in [
        "incomplete",
        "duplicate",
        "overwrite",
        "stale-parent",
        "other-backend",
    ] {
        let (adapter, listener) = adapter_loopback().await;
        let src = destination("source-id", "root", "Original");
        let mut dst = adapter
            .rename_destination(&src, "Occupied")
            .unwrap()
            .unwrap();
        if case == "other-backend" {
            dst.key.backend_id = BackendId("other".into());
        }
        let policy = if case == "overwrite" {
            ConflictResolution::Overwrite
        } else {
            ConflictResolution::Rename
        };
        let (result, ()) = bounded(adapter.move_object(&src, &dst, MoveOptions { on_conflict: policy }), async {
            if case == "other-backend" { return; }
            let parent = if case == "stale-parent" { "moved-away" } else { "canonical-root" };
            metadata(&listener, "source-id", file("source-id", "Original", BINARY_MIME, parent)).await;
            metadata(&listener, "root", json!({"id": "canonical-root", "name": "My Drive", "mimeType": FOLDER_MIME_TYPE})).await;
            if case == "stale-parent" { return; }
            let first = file("existing", "Occupied", BINARY_MIME, parent);
            listing(&listener, parent, None, None, json!({"files": [first], "nextPageToken": "next"})).await;
            let page = match case {
                "incomplete" => json!({"incompleteSearch": true}),
                "duplicate" => json!({"files": [file("another", "Occupied", BINARY_MIME, parent)]}),
                _ => json!({"files": []}),
            };
            listing(&listener, parent, None, Some("next"), page).await;
        }).await;
        assert!(result.is_err(), "accepted {case}");
        no_connection(&listener);
    }
}

const MOVE_SOURCE_PATH: &str = "/drive/v3/files/move-source";
const MOVE_SOURCE_QUERY: [(&str, &str); 2] = [("fields", MOVE_SOURCE_FIELDS), ALL_DRIVES];

fn move_source_metadata(version: u64, trashed: bool) -> serde_json::Value {
    serde_json::json!({
        "id":"move-source", "name":"binary", "parents":["folder"],
        "mimeType":"application/octet-stream", "size":"4", "headRevisionId":"binary-revision",
        "version":version.to_string(), "trashed":trashed, "explicitlyTrashed":trashed,
    })
}

async fn move_source_get(listener: &TcpListener, body: &serde_json::Value) {
    let socket = accept(listener, MOVE_SOURCE_PATH, &MOVE_SOURCE_QUERY).await;
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn move_source_list(listener: &TcpListener, file: &serde_json::Value) {
    move_source_named_list(listener, file, "binary").await;
}

async fn move_source_named_list(listener: &TcpListener, file: &serde_json::Value, name: &str) {
    let query = format!("'folder' in parents and trashed = false and name = '{name}'");
    let socket = accept(
        listener,
        FILES_PATH,
        &[
            ("fields", PAGE_FIELDS),
            ("pageSize", "1000"),
            ALL_DRIVES,
            ("q", &query),
        ],
    )
    .await;
    reply(
        socket,
        200,
        serde_json::json!({"files":[file]}).to_string().as_bytes(),
    )
    .await;
}

async fn move_source_parent_get(listener: &TcpListener, body: &serde_json::Value) {
    let socket = accept(
        listener,
        "/drive/v3/files/folder",
        &[("fields", FILE_FIELDS), ALL_DRIVES],
    )
    .await;
    reply(socket, 200, body.to_string().as_bytes()).await;
}

async fn move_source_patch(listener: &TcpListener, trashed: bool, add_parent: bool) -> TcpStream {
    let (mut socket, url, headers) = request(listener, "PATCH", TOKEN).await;
    let mut query = MOVE_SOURCE_QUERY.to_vec();
    if add_parent {
        query.push(("addParents", "folder"));
    }
    assert_target(&url, MOVE_SOURCE_PATH, &query);
    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
    socket.read_exact(&mut bytes).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        serde_json::json!({"trashed":trashed})
    );
    socket.into_inner()
}

#[tokio::test]
async fn drive_move_source_rejects_native_mime_and_fresh_shortcut_listing() {
    for (mime, listed_link) in [
        (FOLDER_MIME_TYPE, false),
        (SHORTCUT_MIME_TYPE, false),
        ("application/vnd.google-apps.document", false),
        ("application/octet-stream", true),
    ] {
        let (client, listener) = loopback(DriveLimits::default()).await;
        let mut source = object("move-source", "binary");
        source.parent_stable_id = Some(StableId("folder".into()));
        let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
        let (result, ()) = bounded(adapter.capture_move_source(&source), async {
            let mut metadata = move_source_metadata(1, false);
            metadata["mimeType"] = mime.into();
            move_source_get(&listener, &metadata).await;
            if listed_link {
                metadata["mimeType"] = SHORTCUT_MIME_TYPE.into();
                move_source_list(&listener, &metadata).await;
            }
        })
        .await;
        assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    }
}

#[tokio::test]
async fn drive_move_source_reconciles_lost_trash_response_and_restores_original_parent() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let mut trashed = move_source_metadata(2, true);
    trashed["parents"] = serde_json::json!([]);
    let ((), ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .unwrap();
            assert!(adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .is_err());
            adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .unwrap();
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            drop(move_source_patch(&listener, true, false).await);
            move_source_get(&listener, &trashed).await;
            move_source_get(&listener, &trashed).await;
            let restored = move_source_metadata(3, false);
            let mut wrong_parent = restored.clone();
            wrong_parent["parents"] = serde_json::json!(["other-folder"]);
            reply(
                move_source_patch(&listener, false, true).await,
                200,
                wrong_parent.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &wrong_parent).await;
            // Only the exact original parent can settle the uncertainty on retry.
            move_source_get(&listener, &restored).await;
        },
    )
    .await;
}

#[tokio::test]
async fn drive_cross_move_recovery_does_not_restore_into_conflicting_name() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let mut changed_trashed = move_source_metadata(2, true);
    changed_trashed["headRevisionId"] = "changed-revision".into();
    changed_trashed["name"] = "changed-name".into();
    let occupant = serde_json::json!({
        "id":"occupant", "name":"changed-name", "mimeType":"application/octet-stream",
        "parents":["folder"],
    });
    let folder = serde_json::json!({
        "id":"folder", "name":"parent", "mimeType":FOLDER_MIME_TYPE,
        "parents":["root"],
    });
    let (result, ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            adapter
                .set_cross_drive_move_trashed(&mut receipt, true)
                .await
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            reply(
                move_source_patch(&listener, true, false).await,
                200,
                changed_trashed.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &changed_trashed).await;
            move_source_parent_get(&listener, &folder).await;
            move_source_named_list(&listener, &occupant, "changed-name").await;
        },
    )
    .await;
    assert!(result.is_err());
    no_connection(&listener);
}

#[tokio::test]
async fn drive_move_source_rejects_mismatched_trash_and_never_guesses_on_retry() {
    let (client, listener) = loopback(DriveLimits::default()).await;
    let mut source = object("move-source", "binary");
    source.parent_stable_id = Some(StableId("folder".into()));
    let adapter = GoogleDriveAdapter::new(client, source.key.backend_id.clone());
    let active = move_source_metadata(1, false);
    let ((), ()) = bounded(
        async {
            let mut receipt = adapter.capture_move_source(&source).await.unwrap();
            assert!(adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .is_err());
            assert!(adapter
                .set_move_source_trashed(&mut receipt, true)
                .await
                .is_err());
            assert!(adapter
                .set_move_source_trashed(&mut receipt, false)
                .await
                .is_err());
        },
        async {
            move_source_get(&listener, &active).await;
            move_source_list(&listener, &active).await;
            move_source_get(&listener, &active).await;
            let mut mismatched = move_source_metadata(2, true);
            mismatched["id"] = "unrelated".into();
            reply(
                move_source_patch(&listener, true, false).await,
                200,
                mismatched.to_string().as_bytes(),
            )
            .await;
            move_source_get(&listener, &active).await;
            move_source_get(&listener, &active).await;
            let mut raced = move_source_metadata(2, true);
            raced["headRevisionId"] = "different-revision".into();
            move_source_get(&listener, &raced).await;
        },
    )
    .await;
}
