use super::*;
use iris_core_domain::types::{
    operation::{OperationKind, WriteOutcome},
    options::{DeleteMode, ExactMoveOptions, MoveOptions},
};
use serde_json::{json as value, Value};
use std::{
    io::{self, Cursor},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::oneshot,
};

const PARENT: &str = "disk!parent";
const FILE_ID: &str = "disk!file";
const NAME: &str = "my file.bin";
const ETAG: &str = "\"version,1\"";
const DRIVE: &str = "drive!verified";
const PENDING: &str = "pending:display/path/never-routing";
const SESSION_PATH: &str = "/temporary?proof=synthetic%2Bcapability";
const F: usize = FRAGMENT_ALIGNMENT;

fn child(id: &str, parent: &str, display_path: &str) -> ObjectRef {
    ObjectRef {
        parent_stable_id: Some(StableId(parent.into())),
        display_path: display_path.into(),
        ..object(id)
    }
}

fn file(id: &str, parent: &str, name: &str, size: usize) -> Value {
    value!({"id": id, "name": name, "size": size, "file": {}, "eTag": ETAG, "parentReference": {"id": parent, "driveId": DRIVE}})
}

fn created(value: &Value) -> String {
    reply(
        "201 Created",
        "Content-Type: application/json\r\n",
        &value.to_string(),
    )
}

fn ack(range: &str) -> String {
    reply(
        "202 Accepted",
        "",
        &value!({ "nextExpectedRanges": [range] }).to_string(),
    )
}

fn session(mock: &Mock) -> String {
    session_location(&format!("{}{SESSION_PATH}", mock.origin()))
}

fn session_location(url: &str) -> String {
    json(&value!({"uploadUrl": url, "nextExpectedRanges": ["0-"]}).to_string())
}

fn no_content() -> String {
    reply("204 No Content", "", "")
}

fn method_target(request: &str) -> &str {
    request
        .lines()
        .next()
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap()
}

fn body(request: &str) -> &str {
    request.split_once("\r\n\r\n").unwrap().1
}

fn json_body(request: &str) -> Value {
    serde_json::from_str(body(request)).unwrap()
}

fn bearer(request: &str) {
    assert_eq!(
        header_value(request, "authorization"),
        Some("Bearer mock-graph-token")
    );
}

fn preauthenticated(request: &str) {
    assert!(header_value(request, "authorization").is_none());
    assert!(header_value(request, "referer").is_none());
}

async fn write(
    adapter: &OneDriveAdapter,
    dst: &ObjectRef,
    data: Vec<u8>,
    policy: ConflictResolution,
) -> Result<WriteOutcome, BackendError> {
    let len = data.len() as u64;
    adapter
        .write_from_reader(dst, Box::pin(Cursor::new(data)), Some(len), policy)
        .await
}

#[tokio::test]
async fn mkdir_sends_conflict_fail_and_checks_folder_identity() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let parent = object("opaque:%2f!parent");
    let folder = value!({"id":"new-dir", "name":"雪 #100%", "folder":{}, "parentReference":{"id":parent.key.stable_id.0}});
    let mut wrong_parent = folder.clone();
    wrong_parent["parentReference"]["id"] = value!("other");
    let mut wrong_name = folder.clone();
    wrong_name["name"] = value!("old name");
    let mut wrong_id = folder.clone();
    wrong_id["id"] = value!(parent.key.stable_id.0);
    let mut wrong_kind = folder.clone();
    wrong_kind["folder"] = Value::Null;
    let server = graph.serve(vec![
        created(&folder),
        created(&wrong_parent),
        created(&wrong_name),
        created(&wrong_id),
        created(&wrong_kind),
        reply("409 Conflict", "", "private graph body"),
    ]);
    let made = adapter.mkdir(&parent, "雪 #100%").await.unwrap();
    assert_eq!(made.key.stable_id.0, "new-dir");
    assert_eq!(made.parent_stable_id, Some(parent.key.stable_id.clone()));
    assert_eq!(made.display_path, "display only/雪 #100%");
    for _ in 0..4 {
        graph_error(
            adapter.mkdir(&parent, "雪 #100%").await,
            GraphError::InvalidItem,
        );
    }
    assert!(matches!(
        adapter.mkdir(&parent, "雪 #100%").await,
        Err(BackendError::Conflict { .. })
    ));
    for bad in [
        "../children",
        ".",
        "..",
        "x:/content",
        "x:y",
        "x\\y",
        "x\n",
        "",
    ] {
        graph_error(adapter.mkdir(&parent, bad).await, GraphError::InvalidItem);
    }
    for request in server.await.unwrap() {
        assert_eq!(
            method_target(&request),
            "POST /v1.0/me/drive/items/opaque%3A%252f!parent/children"
        );
        assert_eq!(
            json_body(&request),
            value!({"name":"雪 #100%", "folder":{}, "@microsoft.graph.conflictBehavior":"fail"})
        );
        bearer(&request);
    }
    assert_eq!(tokens.calls(), 6);
}

#[tokio::test]
async fn metadata_rejects_a_same_etag_item_that_left_its_committed_parent() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let destination = child(FILE_ID, PARENT, NAME);
    let mut moved = file(FILE_ID, "another-parent", NAME, 4);
    moved["eTag"] = value!(ETAG);
    let server = graph.serve(vec![json(&moved.to_string())]);

    assert!(matches!(
        adapter.get_metadata(&destination, MetadataLevel::L1).await,
        Err(BackendError::Conflict { .. })
    ));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        method_target(&requests[0]).starts_with(
            "GET /v1.0/me/drive/items/disk!file?%24select=id%2Cname%2CparentReference%2CeTag%2Csize%2ClastModifiedDateTime%2CcreatedDateTime%2Cfile%2Cfolder"
        ),
        "unexpected request: {}",
        method_target(&requests[0])
    );
    assert_eq!(tokens.calls(), 1);
}

#[tokio::test]
async fn simple_create_and_empty_writes_are_length_checked_and_never_replace_by_name() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let name = "雪 #100%2F.bin";
    let dst = child(PENDING, "opaque:parent", &format!("ignored/display/{name}"));
    let existing = child(FILE_ID, "opaque:parent", &dst.display_path);
    let server = graph.serve(vec![
        created(&file("new", "opaque:parent", name, 4)),
        created(&file("empty", "opaque:parent", name, 0)),
        reply("409 Conflict", "", "private Graph body"),
        reply("409 Conflict", "", ""),
        created(&file("renamed", "opaque:parent", "雪 #100%2F (1).bin", 0)),
        created(&file(FILE_ID, "opaque:parent", name, 0)),
    ]);
    let made = write(&adapter, &dst, b"DATA".to_vec(), ConflictResolution::Fail)
        .await
        .unwrap();
    assert_eq!(made.stable_id, Some(StableId("new".into())));
    assert_eq!(made.etag.as_deref(), Some(ETAG));
    let empty = write(&adapter, &dst, Vec::new(), ConflictResolution::Fail)
        .await
        .unwrap();
    assert_eq!(empty.stable_id, Some(StableId("empty".into())));
    for policy in [ConflictResolution::Skip, ConflictResolution::Overwrite] {
        assert!(matches!(
            write(&adapter, &dst, Vec::new(), policy).await,
            Err(BackendError::Conflict { .. })
        ));
    }
    // Fail and Skip on exact existing targets don't read the source or dispatch at all.
    for policy in [ConflictResolution::Fail, ConflictResolution::Skip] {
        let (_writer, reader) = tokio::io::duplex(8);
        assert!(matches!(
            timeout(
                DEADLINE,
                adapter.write_from_reader(&existing, Box::pin(reader), Some(1), policy)
            )
            .await
            .unwrap(),
            Err(BackendError::Conflict { .. })
        ));
    }
    let renamed = write(&adapter, &existing, vec![], ConflictResolution::Rename)
        .await
        .unwrap();
    assert_eq!(renamed.stable_id, Some(StableId("renamed".into())));
    assert_eq!(
        renamed
            .destination
            .expect("exact renamed location")
            .display_path,
        "ignored/display/雪 #100%2F (1).bin"
    );
    graph_error(
        write(&adapter, &existing, vec![], ConflictResolution::Rename).await,
        GraphError::InvalidItem,
    );
    graph_error(
        adapter
            .write_from_reader(
                &dst,
                Box::pin(Cursor::new(b"x")),
                Some(0),
                ConflictResolution::Fail,
            )
            .await,
        GraphError::UploadLength,
    );
    let requests = server.await.unwrap();
    for (index, request) in requests.iter().enumerate() {
        let behavior = if index < 4 { "fail" } else { "rename" };
        assert_eq!(method_target(request), format!("PUT /v1.0/me/drive/items/opaque%3Aparent:/%E9%9B%AA%20%23100%252F.bin:/content?%40microsoft.graph.conflictBehavior={behavior}"));
        assert_eq!(body(request), if index == 0 { "DATA" } else { "" });
        assert_eq!(
            header_value(request, "content-length"),
            Some(if index == 0 { "4" } else { "0" })
        );
        bearer(request);
    }
    assert_eq!(tokens.calls(), 6);
}

#[tokio::test]
async fn replacement_pins_file_id_parent_name_and_etag_without_name_fallback() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(FILE_ID, PARENT, &format!("ignored/{NAME}"));
    let item = file(FILE_ID, PARENT, NAME, 3);
    let mut folder = item.clone();
    folder["file"] = Value::Null;
    folder["folder"] = value!({});
    let mut wildcard = item.clone();
    wildcard["eTag"] = value!("*");
    let server = graph.serve(vec![
        json(&file("other ID", PARENT, NAME, 3).to_string()),
        json(&file(FILE_ID, "wrong parent", NAME, 3).to_string()),
        json(&file(FILE_ID, PARENT, "wrong name", 3).to_string()),
        json(&folder.to_string()),
        json(&wildcard.to_string()),
        json(&item.to_string()),
        reply("412 Precondition Failed", "", ""),
        json(&item.to_string()),
        session(&host),
        json(&item.to_string()),
        json(&file(FILE_ID, PARENT, NAME, 0).to_string()),
    ]);
    let uploaded = host.serve(vec![json(&file(FILE_ID, PARENT, NAME, 3).to_string())]);
    graph_error(
        write(
            &adapter,
            &dst,
            b"new".to_vec(),
            ConflictResolution::Overwrite,
        )
        .await,
        GraphError::InvalidItem,
    );
    for _ in 0..3 {
        assert!(matches!(
            write(
                &adapter,
                &dst,
                b"new".to_vec(),
                ConflictResolution::Overwrite
            )
            .await,
            Err(BackendError::Conflict { .. })
        ));
    }
    graph_error(
        write(
            &adapter,
            &dst,
            b"new".to_vec(),
            ConflictResolution::Overwrite,
        )
        .await,
        GraphError::InvalidItem,
    );
    assert!(matches!(
        write(
            &adapter,
            &dst,
            b"new".to_vec(),
            ConflictResolution::Overwrite
        )
        .await,
        Err(BackendError::Conflict { .. })
    ));
    assert_eq!(
        write(
            &adapter,
            &dst,
            b"new".to_vec(),
            ConflictResolution::Overwrite
        )
        .await
        .unwrap()
        .stable_id,
        Some(StableId(FILE_ID.into()))
    );
    let ticket = adapter
        .write_object(&dst, vec![], ConflictResolution::Overwrite)
        .await
        .unwrap();
    assert!(matches!(ticket.kind, OperationKind::Copy));
    for (i, request) in server.await.unwrap().iter().enumerate() {
        bearer(request);
        match i {
            6 | 8 => {
                assert_eq!(
                    method_target(request),
                    "POST /v1.0/me/drive/items/disk!file/createUploadSession"
                );
                assert_eq!(
                    json_body(request),
                    value!({"item":{"@microsoft.graph.conflictBehavior":"replace"}})
                );
                assert_eq!(header_value(request, "if-match"), Some(ETAG));
            }
            10 => {
                assert_eq!(
                    method_target(request),
                    "PUT /v1.0/me/drive/items/disk!file/content"
                );
                assert_eq!(header_value(request, "if-match"), Some(ETAG));
                assert_eq!(header_value(request, "content-length"), Some("0"));
            }
            _ => {
                assert!(method_target(request)
                    .starts_with("GET /v1.0/me/drive/items/disk!file?%24select="))
            }
        }
    }
    let uploaded = uploaded.await.unwrap();
    preauthenticated(&uploaded[0]);
    assert_eq!(
        header_value(&uploaded[0], "content-range"),
        Some("bytes 0-2/3")
    );
    assert_eq!(body(&uploaded[0]), "new");
}

#[path = "write_tests/sessions.rs"]
mod sessions;

#[tokio::test]
async fn move_and_rename_preserve_the_source_id_and_do_not_replace_occupied_destinations() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let src = child(FILE_ID, PARENT, &format!("old/{NAME}"));
    let dst = child(PENDING, "disk!root", "renamed.bin");
    let item = file(FILE_ID, PARENT, NAME, 3);
    let start = json(&item.to_string());
    let moved_item = file(FILE_ID, "disk!root", "renamed.bin", 3);
    let server = graph.serve(vec![
        start.clone(),
        json(&moved_item.to_string()),
        json(&moved_item.to_string()),
        json(&file(FILE_ID, "disk!root", "new name", 3).to_string()),
        json(&file(FILE_ID, "wrong", NAME, 3).to_string()),
        start.clone(),
        reply("409 Conflict", "", ""),
        start.clone(),
        reply("409 Conflict", "", ""),
        start.clone(),
        reply("412 Precondition Failed", "", ""),
        start,
        json(&file("new ID", "disk!root", "renamed.bin", 3).to_string()),
    ]);
    assert!(adapter.move_preserves_stable_ids());
    let moved = adapter
        .move_with_identity(
            &src,
            &dst,
            ExactMoveOptions {
                name: Some("renamed.bin"),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.before.object.key, src.key);
    assert_eq!(moved.before.name, NAME);
    assert_eq!(moved.after.name, "renamed.bin");
    assert_eq!(moved.after.object.key, src.key);
    assert_eq!(moved.after.object.parent_stable_id, dst.parent_stable_id);
    let renamed = adapter
        .rename_destination(&moved.after.object, "new name")
        .unwrap()
        .unwrap();
    assert_eq!(renamed.display_path, "new name");
    assert_eq!(renamed.key, src.key);
    assert!(adapter.rename_destination(&src, "route:/children").is_err());
    let ticket = adapter
        .move_object(
            &moved.after.object,
            &renamed,
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .unwrap();
    assert!(matches!(ticket.kind, OperationKind::Move));
    assert!(matches!(
        adapter
            .move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    name: Some("renamed.bin"),
                    on_conflict: ConflictResolution::Fail,
                    expected_name: Some(NAME)
                }
            )
            .await,
        Err(BackendError::Conflict { .. })
    ));
    assert!(matches!(
        adapter
            .move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    name: Some("renamed.bin"),
                    on_conflict: ConflictResolution::Overwrite,
                    expected_name: Some(NAME)
                }
            )
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    let skip = ExactMoveOptions {
        name: Some("renamed.bin"),
        on_conflict: ConflictResolution::Skip,
        expected_name: None,
    };
    assert!(adapter
        .move_with_identity(&src, &dst, skip.clone())
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        adapter.move_with_identity(&src, &dst, skip).await,
        Err(BackendError::Conflict { .. })
    ));
    graph_error(
        adapter
            .move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    name: Some("renamed.bin"),
                    ..Default::default()
                },
            )
            .await,
        GraphError::InvalidItem,
    );
    let requests = server.await.unwrap();
    for (i, request) in requests.iter().enumerate() {
        bearer(request);
        if [1, 3, 6, 8, 10, 12].contains(&i) {
            assert_eq!(
                method_target(request),
                "PATCH /v1.0/me/drive/items/disk!file"
            );
            assert_eq!(header_value(request, "if-match"), Some(ETAG));
            assert_eq!(
                json_body(request),
                if i == 3 {
                    value!({"name":"new name"})
                } else {
                    value!({"name":"renamed.bin", "parentReference":{"id":"disk!root"}})
                }
            );
        } else {
            assert!(
                method_target(request).starts_with("GET /v1.0/me/drive/items/disk!file?%24select=")
            );
        }
    }
}

#[tokio::test]
async fn session_create_with_rename_includes_name() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(PENDING, PARENT, NAME);
    let total = F + 1;
    let server = graph.serve(vec![session(&host)]);
    let uploads = host.serve(vec![
        ack(&format!("{F}-")),
        created(&file("new", PARENT, NAME, total)),
    ]);
    let mut data = vec![b'A'; F];
    data.push(b'B');
    assert_eq!(
        write(&adapter, &dst, data, ConflictResolution::Rename)
            .await
            .unwrap()
            .stable_id,
        Some(StableId("new".into()))
    );
    let request = &server.await.unwrap()[0];
    assert_eq!(
        method_target(request),
        "POST /v1.0/me/drive/items/disk!parent:/my%20file.bin:/createUploadSession"
    );
    assert_eq!(
        json_body(request),
        value!({"item":{"@microsoft.graph.conflictBehavior":"rename", "name": NAME}})
    );
    bearer(request);
    let uploads = uploads.await.unwrap();
    assert_eq!(uploads.len(), 2);
    preauthenticated(&uploads[0]);
    assert_eq!(
        header_value(&uploads[0], "content-range"),
        Some(format!("bytes 0-{}/{}", F - 1, total).as_str())
    );
    preauthenticated(&uploads[1]);
    assert_eq!(body(&uploads[1]).len(), 1);
    assert_eq!(tokens.calls(), 1);
}

#[tokio::test]
async fn move_rename_picks_first_free_suffix_across_paginated_case_insensitive_listing() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let src = child(FILE_ID, PARENT, &format!("old/{NAME}"));
    let dst = child(PENDING, "disk!root", "renamed.bin");
    let next = format!(
        "{}/v1.0/me/drive/items/disk!root/children?$skiptoken=page2",
        graph.origin()
    );
    let page1 = json(&format!(
        r#"{{"value":[{{"id":"other1","name":"RENAMED.BIN","file":{{}}}},{{"id":"other2","name":"renamed (1).bin","file":{{}}}}],"@odata.nextLink":"{next}"}}"#
    ));
    let page2 =
        json(&value!({"value": [{"id": "other3", "name": "other.txt", "file": {}}]}).to_string());
    let moved = json(&file(FILE_ID, "disk!root", "renamed (2).bin", 3).to_string());
    let server = graph.serve(vec![
        json(&file(FILE_ID, PARENT, NAME, 3).to_string()),
        reply("409 Conflict", "", ""),
        page1,
        page2,
        moved,
    ]);
    let receipt = adapter
        .move_with_identity(
            &src,
            &dst,
            ExactMoveOptions {
                name: Some("renamed.bin"),
                on_conflict: ConflictResolution::Rename,
                expected_name: Some(NAME),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.before.name, NAME);
    assert_eq!(receipt.after.name, "renamed (2).bin");
    assert_eq!(receipt.after.object.key, src.key);
    assert_eq!(
        receipt.after.object.parent_stable_id,
        dst.parent_stable_id.clone()
    );
    assert_eq!(receipt.after.object.display_path, "renamed (2).bin");
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        method_target(&requests[0]).starts_with("GET /v1.0/me/drive/items/disk!file?%24select=")
    );
    assert_eq!(
        method_target(&requests[1]),
        "PATCH /v1.0/me/drive/items/disk!file"
    );
    assert_eq!(
        json_body(&requests[1]),
        value!({"name":"renamed.bin", "parentReference":{"id":"disk!root"}})
    );
    assert_eq!(header_value(&requests[1], "if-match"), Some(ETAG));
    assert!(method_target(&requests[2]).starts_with("GET /v1.0/me/drive/items/disk!root/children?"));
    assert_eq!(
        method_target(&requests[3]),
        "GET /v1.0/me/drive/items/disk!root/children?$skiptoken=page2"
    );
    assert_eq!(
        method_target(&requests[4]),
        "PATCH /v1.0/me/drive/items/disk!file"
    );
    assert_eq!(
        json_body(&requests[4]),
        value!({"name":"renamed (2).bin", "parentReference":{"id":"disk!root"}})
    );
    assert_eq!(header_value(&requests[4], "if-match"), Some(ETAG));
    for request in &requests {
        bearer(request);
    }
    assert_eq!(tokens.calls(), 5);
}

#[tokio::test]
async fn move_skip_on_occupied_conflict_returns_none_without_mutation() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let src = child(FILE_ID, PARENT, &format!("old/{NAME}"));
    let dst = child(PENDING, "disk!root", "renamed.bin");
    let server = graph.serve(vec![
        json(&file(FILE_ID, PARENT, NAME, 3).to_string()),
        reply("409 Conflict", "", ""),
    ]);
    assert!(adapter
        .move_with_identity(
            &src,
            &dst,
            ExactMoveOptions {
                name: Some("renamed.bin"),
                on_conflict: ConflictResolution::Skip,
                expected_name: Some(NAME),
            },
        )
        .await
        .unwrap()
        .is_none());
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        method_target(&requests[0]).starts_with("GET /v1.0/me/drive/items/disk!file?%24select=")
    );
    assert_eq!(
        method_target(&requests[1]),
        "PATCH /v1.0/me/drive/items/disk!file"
    );
    assert_eq!(
        json_body(&requests[1]),
        value!({"name":"renamed.bin", "parentReference":{"id":"disk!root"}})
    );
    for request in &requests {
        bearer(request);
    }
    assert_eq!(tokens.calls(), 2);
}

#[tokio::test]
async fn move_rename_race_after_preflight_stays_conflict() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let src = child(FILE_ID, PARENT, &format!("old/{NAME}"));
    let dst = child(PENDING, "disk!root", "renamed.bin");
    let page =
        json(&value!({"value": [{"id": "other1", "name": "renamed.bin", "file": {}}]}).to_string());
    let server = graph.serve(vec![
        json(&file(FILE_ID, PARENT, NAME, 3).to_string()),
        reply("409 Conflict", "", ""),
        page,
        reply("409 Conflict", "", ""),
    ]);
    assert!(matches!(
        adapter
            .move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    name: Some("renamed.bin"),
                    on_conflict: ConflictResolution::Rename,
                    expected_name: Some(NAME),
                },
            )
            .await,
        Err(BackendError::Conflict { .. })
    ));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        method_target(&requests[3]),
        "PATCH /v1.0/me/drive/items/disk!file"
    );
    assert_eq!(
        json_body(&requests[3]),
        value!({"name":"renamed (1).bin", "parentReference":{"id":"disk!root"}})
    );
    assert_eq!(header_value(&requests[3], "if-match"), Some(ETAG));
    for request in &requests {
        bearer(request);
    }
    assert_eq!(tokens.calls(), 4);
}

#[tokio::test]
async fn move_overwrite_on_occupied_destination_is_unsupported_without_listing() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let src = child(FILE_ID, PARENT, &format!("old/{NAME}"));
    let dst = child(PENDING, "disk!root", "renamed.bin");
    let server = graph.serve(vec![
        json(&file(FILE_ID, PARENT, NAME, 3).to_string()),
        reply("409 Conflict", "", ""),
    ]);
    assert!(matches!(
        adapter
            .move_with_identity(
                &src,
                &dst,
                ExactMoveOptions {
                    name: Some("renamed.bin"),
                    on_conflict: ConflictResolution::Overwrite,
                    expected_name: Some(NAME),
                },
            )
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        bearer(request);
    }
    assert_eq!(tokens.calls(), 2);
}

#[tokio::test]
async fn delete_modes_are_distinct_and_neither_can_delete_root_or_use_an_unverified_drive() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(FILE_ID, PARENT, NAME);
    let item = json(&file(FILE_ID, PARENT, NAME, 1).to_string());
    let server = graph.serve(vec![
        item.clone(),
        no_content(),
        item.clone(),
        json(&value!({"id":DRIVE}).to_string()),
        no_content(),
        item,
        json(r#"{"id":"wrong-drive"}"#),
        json(ROOT),
        json(ROOT),
    ]);
    for mode in [DeleteMode::Trash, DeleteMode::Permanent] {
        assert!(matches!(
            adapter.delete(&dst, mode).await.unwrap().kind,
            OperationKind::Delete
        ));
    }
    graph_error(
        adapter.delete(&dst, DeleteMode::Permanent).await,
        GraphError::InvalidItem,
    );
    for mode in [DeleteMode::Trash, DeleteMode::Permanent] {
        for root in [
            object("disk!root"),
            child("disk!root", PARENT, "forged root parent"),
        ] {
            let result = adapter.delete(&root, mode.clone()).await;
            if root.parent_stable_id.is_none() {
                assert!(matches!(result, Err(BackendError::Unsupported { .. })));
            } else {
                assert!(matches!(result, Err(BackendError::Conflict { .. })));
            }
        }
    }
    let requests = server.await.unwrap();
    assert_eq!(
        method_target(&requests[1]),
        "DELETE /v1.0/me/drive/items/disk!file"
    );
    assert_eq!(header_value(&requests[1], "if-match"), Some(ETAG));
    assert_eq!(
        method_target(&requests[3]),
        "GET /v1.0/me/drive?%24select=id"
    );
    assert_eq!(
        method_target(&requests[4]),
        "POST /v1.0/drives/drive!verified/items/disk!file/permanentDelete"
    );
    assert_eq!(body(&requests[4]), "");
    assert!(requests[7..]
        .iter()
        .all(|request| method_target(request).starts_with("GET ")));
    requests.iter().for_each(|request| bearer(request));
    assert_eq!(requests.len(), tokens.calls());
}

#[tokio::test]
async fn selected_library_routes_named_upload_and_permanent_delete() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = OneDriveAdapter::for_library(
        &graph.client(&tokens, 4096),
        BackendId("test-drive".into()),
        &DocumentLibrary {
            id: DRIVE.into(),
            name: "Documents".into(),
        },
    )
    .unwrap();
    let item = file(FILE_ID, PARENT, NAME, 4);
    let mut wrong_drive = item.clone();
    wrong_drive["parentReference"]["driveId"] = value!("other-drive");
    let server = graph.serve(vec![
        created(&item),
        json(&wrong_drive.to_string()),
        json(&item.to_string()),
        no_content(),
    ]);

    let new = write(
        &adapter,
        &child(PENDING, PARENT, NAME),
        b"data".to_vec(),
        ConflictResolution::Fail,
    )
    .await
    .unwrap();
    assert_eq!(new.stable_id, Some(StableId(FILE_ID.into())));
    let dst = child(FILE_ID, PARENT, NAME);
    graph_error(
        adapter.delete(&dst, DeleteMode::Permanent).await,
        GraphError::InvalidItem,
    );
    adapter.delete(&dst, DeleteMode::Permanent).await.unwrap();

    let requests = server.await.unwrap();
    assert_eq!(method_target(&requests[0]),
        "PUT /v1.0/drives/drive!verified/items/disk!parent:/my%20file.bin:/content?%40microsoft.graph.conflictBehavior=fail");
    assert_eq!(body(&requests[0]), "data");
    for request in &requests[1..3] {
        assert!(
            method_target(request).starts_with("GET /v1.0/drives/drive!verified/items/disk!file?")
        );
    }
    assert_eq!(
        method_target(&requests[3]),
        "POST /v1.0/drives/drive!verified/items/disk!file/permanentDelete"
    );
    requests.iter().for_each(|request| bearer(request));
    assert_eq!(tokens.calls(), requests.len());
}

#[tokio::test]
async fn conditional_trash_uses_only_the_copied_revision_and_propagates_graph_conflict() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    assert!(adapter.capabilities().can_conditional_trash);
    let object = child(FILE_ID, PARENT, NAME);
    let mut item = file(FILE_ID, PARENT, NAME, 1);
    let matching = json(&item.to_string());
    item["eTag"] = r#""newer""#.into();
    let newer = json(&item.to_string());
    item.as_object_mut().unwrap().remove("eTag");
    let missing = json(&item.to_string());
    let server = graph.serve(vec![
        newer,
        missing,
        matching.clone(),
        reply("412 Precondition Failed", "", ""),
        matching,
        no_content(),
    ]);
    for _ in 0..3 {
        assert!(matches!(
            adapter.trash_if_match(&object, ETAG).await,
            Err(BackendError::Conflict { .. })
        ));
    }
    assert!(matches!(
        adapter.trash_if_match(&object, ETAG).await.unwrap().kind,
        OperationKind::Delete
    ));
    let requests = server.await.unwrap();
    for (index, request) in requests.iter().enumerate() {
        if [3, 5].contains(&index) {
            assert_eq!(
                method_target(request),
                "DELETE /v1.0/me/drive/items/disk!file"
            );
            assert_eq!(header_value(request, "if-match"), Some(ETAG));
        } else {
            assert!(method_target(request).starts_with("GET /v1.0/me/drive/items/disk!file?"));
        }
    }
}
