use super::*;

const DRIVE_FILE: &str = "/drive/v3/files/uploaded-id";
const DRIVE_PATCH: &str = "/upload/drive/v3/files/uploaded-id";

impl DriveRelayFixture {
    fn file_metadata(size: usize) -> serde_json::Value {
        serde_json::json!({
            "id": "uploaded-id", "name": "target.bin", "mimeType": "application/octet-stream",
            "parents": ["canonical-root"], "trashed": false, "size": size.to_string(),
        })
    }
    async fn seed_listing(&self, existing_size: Option<usize>) {
        let files = existing_size
            .into_iter()
            .map(Self::file_metadata)
            .collect::<Vec<_>>();
        let listing = serde_json::json!({"files": files}).to_string();
        let guidance = self.runtime.backend_error_guidance();
        let (entries, ()) = tokio::join!(
            self.runtime
                .read_directory_entries(&self.root, true, None, &guidance),
            self.get(DRIVE_FILES, &listing),
        );
        assert_eq!(entries.unwrap().len(), usize::from(existing_size.is_some()));
        assert!(self
            .runtime
            .has_recent_complete_directory_snapshot(&ObjectKey {
                backend_id: BackendId(ID.into()),
                stable_id: StableId("root".into()),
            }));
    }
    async fn get_folder_shortcut(&self, shortcut: &serde_json::Value, target: &serde_json::Value) {
        let mut shortcut = shortcut.clone();
        let mut target = target.clone();
        let my_drive = shortcut["driveId"].is_null() && target["driveId"].is_null();
        if my_drive {
            if shortcut.get("parents").is_none() {
                shortcut["parents"] = serde_json::json!(["canonical-root"]);
            }
            if target.get("parents").is_none() {
                target["parents"] = serde_json::json!(["canonical-root"]);
            }
        }
        let needs_ancestry = my_drive
            && shortcut["mimeType"] == "application/vnd.google-apps.shortcut"
            && target["mimeType"] == "application/vnd.google-apps.folder"
            && shortcut["shortcutDetails"]["targetId"] == target["id"]
            && !shortcut["trashed"].as_bool().unwrap_or(false)
            && !target["trashed"].as_bool().unwrap_or(false);
        let reads = 1;
        for _ in 0..reads {
            for file in [&shortcut, &target] {
                let id = file["id"].as_str().unwrap();
                self.get(&format!("{DRIVE_FILES}/{id}"), &file.to_string())
                    .await;
            }
        }
        if needs_ancestry {
            self.get(
                &format!("{DRIVE_FILES}/root"),
                &serde_json::json!({
                    "id": "canonical-root", "name": "My Drive",
                    "mimeType": "application/vnd.google-apps.folder"
                })
                .to_string(),
            )
            .await;
        }
    }
    async fn transfer_recording(
        &self,
        job: u64,
        is_move: bool,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        let mut source = self.runtime.object_ref_for_drop_path(&self.source).unwrap();
        source.display_path = self.source.to_string_lossy().into_owned();
        Arc::clone(&self.runtime)
            .apply_pending_item_recording(
                JobId(job),
                0,
                (
                    PendingFileItem {
                        source,
                        destination_path: self.destination.clone(),
                        installed_path: None,
                        undoable: true,
                    },
                    None,
                    None,
                ),
                is_move,
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await
    }
    async fn serve_copy_overwrite(&self, before: &[u8]) {
        let metadata = Self::file_metadata(before.len()).to_string();
        self.get(DRIVE_FILE, &metadata).await; // destination path resolution
        for _ in 0..2 {
            self.get(DRIVE_FILE, &metadata).await;
            self.get(DRIVE_FILE, &metadata).await;
            assert!(drive_exchange(
                &self.listener,
                "GET",
                "/drive/v3/files/uploaded-id?alt=media&supportsAllDrives=true",
                "Content-Type: application/octet-stream\r\n",
                before,
            )
            .await
            .is_empty());
        }
        self.get(
            "/drive/v3/files/root",
            r#"{"id":"canonical-root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#,
        )
        .await;
        self.get(DRIVE_FILE, &metadata).await;
        let session = format!("{DRIVE_PATCH}?upload_id=synthetic");
        let location = format!(
            "Location: http://{}{session}\r\n",
            self.listener.local_addr().unwrap()
        );
        assert_eq!(
            drive_exchange(&self.listener, "PATCH", DRIVE_PATCH, &location, b"").await,
            b"{}"
        );
        let (socket, stored) = drive_request(&self.listener, "PUT", &session).await;
        assert_eq!(stored, DRIVE_PAYLOAD);
        let metadata = Self::file_metadata(stored.len()).to_string();
        drive_reply(socket, "200 OK", "", metadata.as_bytes()).await;
    }
}

#[tokio::test]
async fn workspace_export_copy_uses_the_paste_filename_and_exact_drive_id() {
    copy_drive_export(false).await;
}

#[tokio::test]
async fn shortcut_export_copy_uses_the_alias_filename_and_target_export() {
    copy_drive_export(true).await;
}

async fn copy_drive_export(is_shortcut: bool) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        const FILE: &str = "/drive/v3/files/drawing-id";
        const ALIAS: &str = "/drive/v3/files/shortcut-id";
        const EXPORT: &str = "/drive/v3/files/drawing-id/export?mimeType=image%2Fsvg%2Bxml";
        const PAYLOAD: &[u8] = b"<svg/>";
        let drive = DriveRelayFixture::new().await;
        let target = serde_json::json!({
            "id": "drawing-id", "name": "Floor plan", "mimeType": "application/vnd.google-apps.drawing",
            "size": "123456789", "capabilities": {"canDownload": true},
        });
        let mut shortcut = serde_json::json!({
            "id": "shortcut-id", "name": "Site%Plan/Map", "mimeType": "application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetMimeType": "application/vnd.google-apps.drawing"},
        });
        let listing = serde_json::json!({"files": [if is_shortcut { &shortcut } else { &target }]}).to_string();
        shortcut["shortcutDetails"] = serde_json::json!({"targetId": "drawing-id"});
        let target = target.to_string();
        let shortcut = shortcut.to_string();
        let guidance = drive.runtime.backend_error_guidance();
        let (entries, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let [entry] = entries.unwrap().try_into().expect("one Workspace entry");
        let (name, basename, id) = if is_shortcut {
            ("Site%Plan/Map.svg", "Site%25Plan%2FMap.svg", "shortcut-id")
        } else {
            ("Floor plan.svg", "Floor plan.svg", "drawing-id")
        };
        assert_eq!(entry.name, name);
        assert_eq!(entry.is_symlink, is_shortcut);
        assert!(!entry.is_dir);
        let source = entry.object_ref;
        assert_eq!(source.key.stable_id.0, id);
        assert!(source.display_path.ends_with(basename));
        // Use the same destination basename as the Paste handler, from the listed ObjectRef.
        let destination = drive.runtime.transfer_destination_for_source(drive._temp.path(), &source).unwrap();
        assert_eq!(destination, drive._temp.path().join(basename));
        let item = PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: true,
        };
        let (result, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(
                JobId(1), 0, item, false, ConflictResolution::Fail, 0,
            ),
            async {
                // Source stat for the plan, then current metadata for the read.
                for _ in 0..2 {
                    if is_shortcut {
                        drive.get(ALIAS, &shortcut).await;
                    }
                    drive.get(FILE, &target).await;
                }
                let body = drive_exchange(&drive.listener, "GET", EXPORT, "", PAYLOAD).await;
                assert!(body.is_empty());
            },
        );
        let result = result.unwrap();
        assert!(result.applied);
        assert_eq!(result.bytes_completed, PAYLOAD.len() as u64);
        assert_eq!(std::fs::read(destination).unwrap(), PAYLOAD);
    })
    .await
    .expect("loopback Workspace copy completed");
}

#[tokio::test]
async fn directory_copy_into_a_folder_shortcut_preserves_escaped_child_names() {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let drive = DriveRelayFixture::new().await;
        let source_dir = drive._temp.path().join("Folder");
        std::fs::create_dir(&source_dir).unwrap();
        let local_file = source_dir.join("Sales%2FEMEA");
        std::fs::write(&local_file, DRIVE_PAYLOAD).unwrap();

        let directory = Path::new(&drive.root).join("Folder");
        let slash_path = directory.join("Sales%2FEMEA");
        let percent_path = directory.join("Sales%252FEMEA");
        let folder = serde_json::json!({
            "id": "folder-id", "name": "Folder", "mimeType": "application/vnd.google-apps.folder",
        });
        let shortcut = serde_json::json!({
            "id": "folder-alias", "name": "Folder", "mimeType": "application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetId": "folder-id", "targetMimeType": "application/vnd.google-apps.folder"}
        });
        let slash = serde_json::json!({
            "id": "slash-id", "name": "Sales/EMEA", "mimeType": "application/octet-stream",
            "parents": ["folder-id"], "size": "1",
        });
        let mut percent = DriveRelayFixture::file_metadata(DRIVE_PAYLOAD.len());
        percent["name"] = serde_json::json!("Sales%2FEMEA");
        percent["parents"] = serde_json::json!(["folder-id"]);
        let guidance = drive.runtime.backend_error_guidance();
        let list = |path: String, files: serde_json::Value| {
            let drive = &drive;
            let guidance = &guidance;
            let shortcut = &shortcut;
            let folder = &folder;
            async move {
                let listing = serde_json::json!({"files": files}).to_string();
                let (entries, ()) = tokio::join!(
                    drive
                        .runtime
                        .read_directory_entries(&path, true, None, guidance),
                    async {
                        if path != drive.root {
                            drive.get_folder_shortcut(shortcut, folder).await;
                        }
                        drive.get(DRIVE_FILES, &listing).await;
                    },
                );
                entries.unwrap()
            }
        };
        list(drive.root.clone(), serde_json::json!([&shortcut])).await;
        let directory_string = directory.to_string_lossy().into_owned();
        let [slash_entry] = list(directory_string.clone(), serde_json::json!([&slash]))
            .await
            .try_into()
            .expect("one Drive child");

        let runtime = &drive.runtime;
        let file = runtime.object_ref_for_drop_path(&local_file).unwrap();
        assert_eq!(
            runtime
                .transfer_destination_for_source(&directory, &file)
                .unwrap(),
            percent_path
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(&directory, &slash_entry.object_ref)
                .unwrap(),
            slash_path
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(drive._temp.path(), &file)
                .unwrap(),
            drive._temp.path().join("Sales%2FEMEA"),
        );
        assert_eq!(
            runtime
                .transfer_destination_for_source(drive._temp.path(), &slash_entry.object_ref)
                .unwrap(),
            drive._temp.path().join("Sales%2FEMEA"),
        );
        let lookup = |path: &Path| runtime.object_ref_for_display_path(path, false).unwrap();
        assert_eq!(lookup(&slash_path).key.stable_id.0, "slash-id");
        assert!(lookup(&percent_path)
            .key
            .stable_id
            .0
            .starts_with("pending:"));

        let mut source = runtime.object_ref_for_drop_path(&source_dir).unwrap();
        source.display_path = source_dir.to_string_lossy().into_owned();
        let item = PendingFileItem {
            source,
            destination_path: directory_string.clone(),
            installed_path: None,
            undoable: true,
        };
        let (result, ()) = tokio::join!(
            Arc::clone(runtime).apply_pending_item(
                JobId(9_001_004),
                0,
                item,
                false,
                ConflictResolution::Overwrite,
                0
            ),
            async {
                for _ in 0..3 {
                    drive.get_folder_shortcut(&shortcut, &folder).await;
                }
                drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
                let session = format!("{DRIVE_UPLOAD}?upload_id=synthetic");
                let location = format!(
                    "Location: http://{}{session}\r\n",
                    drive.listener.local_addr().unwrap()
                );
                let body =
                    drive_exchange(&drive.listener, "POST", DRIVE_UPLOAD, &location, b"").await;
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"name": "Sales%2FEMEA", "parents": ["folder-id"]})
                );
                let (socket, bytes) = drive_request(&drive.listener, "PUT", &session).await;
                assert_eq!(bytes, DRIVE_PAYLOAD);
                drive_reply(socket, "200 OK", "", percent.to_string().as_bytes()).await;
            },
        );
        assert!(result.unwrap().applied);
        list(directory_string, serde_json::json!([slash, percent])).await;
        assert_eq!(lookup(&slash_path).key.stable_id.0, "slash-id");
        assert_eq!(lookup(&percent_path).key.stable_id.0, "uploaded-id");
    })
    .await
    .expect("loopback folder copy completed");
}

#[tokio::test]
async fn local_relay_overwrites_the_exact_listed_drive_file() {
    tokio::time::timeout(StdDuration::from_secs(10), async {
        let drive = DriveRelayFixture::new().await;
        let before = b"x";
        drive.seed_listing(Some(before.len())).await;
        let ((result, overwrites), ()) = tokio::join!(
            drive.transfer_recording(9_001_001, false),
            drive.serve_copy_overwrite(before),
        );
        let result = result.unwrap();
        assert!(!result.undoable, "this must not enter path-based Copy Undo");
        assert_eq!(overwrites.len(), 1);
        assert!(overwrites[0].drive_overwrite.is_some());
        assert_eq!(result.bytes_completed, DRIVE_PAYLOAD.len() as u64);
        assert_eq!(
            result.installed_path.as_deref(),
            Some(drive.destination.as_str())
        );
        assert_eq!(std::fs::read(&drive.source).unwrap(), DRIVE_PAYLOAD);
        let known = drive.runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&BackendId(ID.into())];
        assert_eq!(
            paths.parent("target.bin", &StableId("uploaded-id".into())),
            Some(&StableId("root".into()))
        );
    })
    .await
    .expect("loopback Drive overwrite completed");
}

#[tokio::test]
async fn local_relay_move_refuses_before_drive_transfer() {
    for existing_size in [None, Some(1)] {
        tokio::time::timeout(StdDuration::from_secs(5), async {
            let drive = DriveRelayFixture::new().await;
            drive.seed_listing(existing_size).await;
            let (result, overwrites) = tokio::select! {
                biased;
                request = async {
                    // Preflight stats a listed target by ID; a complete empty listing needs no stat.
                    if let Some(size) = existing_size {
                        drive.get(DRIVE_FILE, &DriveRelayFixture::file_metadata(size).to_string()).await;
                    }
                    drive.listener.accept().await
                } => panic!("unexpected Drive request after destination preflight: {request:?}"),
                result = drive.transfer_recording(9_001_002, true) => result,
            };
            let guidance = drive.runtime.backend_error_guidance();
            let expected = if existing_size.is_some() {
                &guidance.drive_existing_target_move_unsupported
            } else {
                &guidance.cross_backend_move_unsupported
            };
            assert_eq!(result.unwrap_err().message(), expected);
            assert!(overwrites.is_empty());
            assert_eq!(std::fs::read(&drive.source).unwrap(), DRIVE_PAYLOAD);
        })
        .await
        .expect("loopback Drive Move refusal completed");
    }
}

#[tokio::test]
async fn create_folder_with_slash_keeps_identity_and_undo_preserves_folder() {
    use serde_json::json;

    tokio::time::timeout(StdDuration::from_secs(10), async {
        let drive = DriveRelayFixture::new().await;
        let runtime = &drive.runtime;
        let guidance = runtime.backend_error_guidance();
        let name = "Sales/EMEA%";
        let path = format!("{}/Sales%2FEMEA%25", drive.root);
        let parent = drive.source.parent().unwrap().to_str().unwrap();
        std::fs::create_dir(Path::new(parent).join("Sales")).unwrap();
        assert!(runtime.create_folder(parent, name, &guidance).await.is_err());
        assert!(!Path::new(parent).join(name).exists());
        for invalid in ["", "  ", ".", "..", "a\\b", "a/\0b"] {
            assert!(runtime.create_folder_name_error(&drive.root, invalid).is_some());
        }
        drive.seed_listing(None).await;
        let backend = BackendId(ID.into());
        let raw_path = format!("{}/{name}", drive.root);
        for candidate in [&path, &raw_path] {
            runtime.remember_negative_path(&backend, candidate, NegativeCacheKind::MissingPath);
        }

        let metadata = |id: &str, name: &str, trashed: bool| json!({
            "id": id, "name": name, "mimeType": "application/vnd.google-apps.folder",
            "parents": ["canonical-root"], "trashed": trashed,
        });
        let serve_create = async |id: &str| {
            drive.get("/drive/v3/files/root", r#"{"id":"canonical-root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#).await;
            drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
            let body = drive_exchange(&drive.listener, "POST", DRIVE_FILES, "", metadata(id, name, false).to_string().as_bytes()).await;
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), json!({
                "name": name, "mimeType": "application/vnd.google-apps.folder", "parents": ["canonical-root"],
            }));
        };
        let (created, ()) = tokio::join!(
            runtime.create_folder(&drive.root, name, &guidance),
            serve_create("slash-id"),
        );
        let CreatedFolder::Drive(created) = created.unwrap() else { panic!("missing Drive creation receipt") };
        assert_eq!(created.display_path, path);
        assert!(!runtime.negative_cache_contains(&backend, &path, NegativeCacheKind::MissingPath));
        assert!(runtime.negative_cache_contains(&backend, &raw_path, NegativeCacheKind::MissingPath));
        assert_eq!(created.key.stable_id.0, "slash-id");
        assert!(!runtime.has_recent_complete_directory_snapshot(&ObjectKey {
            backend_id: created.key.backend_id.clone(), stable_id: StableId("root".into()),
        }));
        // A concurrent Drive client can create a same-name sibling. A literal percent name is distinct, too.
        let listing = json!({"files": [
            metadata("slash-id", name, false),
            metadata("sibling-id", name, false),
            metadata("literal-id", "Sales%2FEMEA%", false),
        ]}).to_string();
        let (entries, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let entries = entries.unwrap();
        assert_eq!(entries.iter().filter(|entry| entry.name == name && entry.object_ref.display_path == path).count(), 2);
        let literal = entries.iter().find(|entry| entry.object_ref.key.stable_id.0 == "literal-id").unwrap();
        assert_eq!(literal.object_ref.display_path, format!("{}/Sales%252FEMEA%25", drive.root));

        let nonempty = json!({"files": [DriveRelayFixture::file_metadata(0)]}).to_string();
        let (undo, ()) = tokio::join!(
            runtime.undo_created_drive_folder(&created, &guidance),
            async {
                drive.get("/drive/v3/files/slash-id", &metadata("slash-id", name, false).to_string()).await;
                drive.get(DRIVE_FILES, &nonempty).await;
            },
        );
        assert!(undo.unwrap_err().contains("not empty"));
        let serve_trash = async |id: &str| {
            let body = drive_exchange(&drive.listener, "PATCH", &format!("/drive/v3/files/{id}"), "", metadata(id, name, true).to_string().as_bytes()).await;
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), json!({"trashed": true}));
        };
        let (undo, ()) = tokio::join!(runtime.undo_created_drive_folder(&created, &guidance), async {
            drive.get("/drive/v3/files/slash-id", &metadata("slash-id", name, false).to_string()).await;
            drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
        });
        assert!(undo.unwrap_err().contains("the folder was preserved"));
        let sibling = entries.into_iter().find(|entry| entry.object_ref.key.stable_id.0 == "sibling-id").unwrap();
        let sibling = [sibling.object_ref];
        let (deleted, ()) = tokio::join!(
            runtime.delete_objects(&sibling, false, &guidance),
            serve_trash("sibling-id"),
        );
        deleted.unwrap();

        let (redone, ()) = tokio::join!(
            runtime.recreate_drive_folder(&created, &guidance),
            serve_create("redone-id"),
        );
        let CreatedFolder::Drive(redone) = redone.unwrap() else { panic!("missing Drive redo receipt") };
        assert_eq!(redone.display_path, path);
        assert_eq!(redone.key.stable_id.0, "redone-id");
    }).await.expect("loopback folder operations completed");
}

#[tokio::test]
async fn undo_drive_folder_does_not_trash_a_child_added_after_the_empty_probe() {
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    let drive = DriveRelayFixture::new().await;
    let folder = ObjectRef {
        key: ObjectKey {
            backend_id: BackendId(ID.into()),
            stable_id: StableId("folder-id".into()),
        },
        parent_stable_id: Some(StableId("canonical-root".into())),
        display_path: format!("{}/folder", drive.root),
        context: None,
        local_path_is_lossy: false,
    };
    let metadata = json!({
        "id": "folder-id", "name": "folder", "mimeType": "application/vnd.google-apps.folder",
        "parents": ["canonical-root"], "trashed": false,
    });
    let runtime = Arc::clone(&drive.runtime);
    let guidance = runtime.backend_error_guidance();
    let mut undo =
        tokio::spawn(async move { runtime.undo_created_drive_folder(&folder, &guidance).await });

    let scenario = tokio::time::timeout(StdDuration::from_secs(2), async {
        drive
            .get("/drive/v3/files/folder-id", &metadata.to_string())
            .await;
        let (mut socket, body) = drive_request(&drive.listener, "GET", DRIVE_FILES).await;
        assert!(body.is_empty());
        let mut server_children = Vec::new();
        let empty_snapshot = json!({"files": server_children.clone()}).to_string();
        assert!(server_children.is_empty());
        let (partial, remainder) = empty_snapshot.as_bytes().split_at(br#"{"files":"#.len());
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            empty_snapshot.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(partial).await.unwrap();
        // The query snapshot is empty; a separate client adds this child before
        // the stale empty response lets Undo attempt its next operation.
        server_children.push(json!({
            "id": "late-child", "name": "late", "mimeType": "application/octet-stream"
        }));
        socket.write_all(remainder).await.unwrap();
        drop(socket);

        let (result, attempted_trash) = tokio::select! {
            result = &mut undo => (result.expect("undo task panicked"), false),
            (socket, request_body) = drive_request(
                &drive.listener,
                "PATCH",
                "/drive/v3/files/folder-id",
            ) => {
                assert_eq!(request_body, br#"{"trashed":true}"#);
                drop(socket);
                (Err("unexpected Trash request".to_owned()), true)
            }
        };
        (result, attempted_trash, server_children.len())
    })
    .await;
    let (result, attempted_trash, concurrent_child_count) = match scenario {
        Ok(result) => result,
        Err(_) => {
            undo.abort();
            panic!("Undo did not finish after the empty Drive listing");
        }
    };
    if attempted_trash {
        undo.abort();
    }
    assert_eq!(concurrent_child_count, 1);
    assert!(
        !attempted_trash,
        "Undo must not Trash a folder after its empty probe"
    );
    assert!(result.unwrap_err().contains("the folder was preserved"));
}

#[tokio::test]
async fn exact_drive_rename_move_and_replay_preserve_the_alias_id_and_encoded_name() {
    use serde_json::{json, Value};
    const ALIAS: &str = "/drive/v3/files/alias-id";
    const ROOT: &str = "/drive/v3/files/root";
    const FOLDER: &str = "application/vnd.google-apps.folder";
    let drive = DriveRelayFixture::new().await;
    let guidance = drive.runtime.backend_error_guidance();
    let root = json!({"id":"canonical-root", "name":"My Drive", "mimeType": FOLDER});
    let folder = json!({"id":"folder-id", "name":"Destination", "mimeType": FOLDER, "parents":["canonical-root"]});
    let destination_shortcut = json!({"id":"folder-alias", "name":"Destination", "mimeType":"application/vnd.google-apps.shortcut", "parents":["canonical-root"], "shortcutDetails":{"targetId":"folder-id", "targetMimeType":FOLDER}});
    let alias = |name: &str, parent: &str| {
        json!({
            "id":"alias-id", "name": name, "mimeType":"application/vnd.google-apps.shortcut",
            "parents":[parent], "shortcutDetails": {"targetId":"never-read", "targetMimeType":"application/vnd.google-apps.drawing"},
        })
    };
    let listener = &drive.listener;
    let patch = |body: Value, response: Value, old_parent: Option<&str>| {
        let mut url = reqwest::Url::parse(&format!("http://localhost{ALIAS}")).unwrap();
        url.query_pairs_mut()
            .append_pair(
                "fields",
                "id,name,mimeType,parents,driveId,trashed,resourceKey,shortcutDetails(targetMimeType,targetResourceKey)",
            )
            .append_pair("supportsAllDrives", "true");
        if let Some(old_parent) = old_parent {
            url.query_pairs_mut()
                .append_pair("addParents", response["parents"][0].as_str().unwrap())
                .append_pair("removeParents", old_parent);
        }
        async move {
            let route = format!("{ALIAS}?{}", url.query().unwrap());
            let got = drive_exchange(
                listener,
                "PATCH",
                &route,
                "",
                response.to_string().as_bytes(),
            )
            .await;
            assert_eq!(serde_json::from_slice::<Value>(&got).unwrap(), body);
        }
    };
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let (listed, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            async { drive.get(DRIVE_FILES, &json!({"files":[alias("Old/Name", "canonical-root"), destination_shortcut]}).to_string()).await },
        );
        let listed = listed.unwrap();
        let source = &listed.iter().find(|entry| entry.is_symlink).unwrap().object_ref;
        assert!(source.display_path.ends_with("Old%2FName.svg"));
        let (renamed, ()) = tokio::join!(drive.runtime.rename_object(source, "100% new", &guidance), async {
            drive.get(ALIAS, &alias("Old/Name", "canonical-root").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
            drive.get(DRIVE_FILES, &json!({"files":[alias("Old/Name", "canonical-root"), destination_shortcut]}).to_string()).await;
            patch(json!({"name":"100% new"}), alias("100% new", "canonical-root"), None).await;
        });
        let renamed = renamed.unwrap().unwrap();
        assert_eq!(renamed.after.object.key, source.key);
        assert!(renamed.after.object.display_path.ends_with("100%25 new.svg"));
        assert_eq!(renamed.before.name, "Old/Name");
        assert_eq!(renamed.after.name, "100% new");
        let (refreshed, ()) = tokio::join!(
            drive.runtime.read_directory_entries(&drive.root, true, None, &guidance),
            async { drive.get(DRIVE_FILES, &json!({"files":[alias("100% new", "canonical-root"), destination_shortcut]}).to_string()).await },
        );
        assert!(refreshed.unwrap().iter().any(|entry| {
            entry.object_ref.key == renamed.after.object.key
                && entry.object_ref.parent_stable_id == renamed.after.object.parent_stable_id
                && entry.object_ref.display_path == renamed.after.object.display_path
        }));
        let parent = Path::new(&drive.root).join("Destination");
        let destination = drive.runtime.transfer_destination_for_source(&parent, &renamed.after.object).unwrap();
        let item = PendingFileItem {
            source: renamed.after.object.clone(), destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None, undoable: true,
        };
        let (blocked, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(JobId(20), 0, item.clone(), true, ConflictResolution::Overwrite, 0),
            async {
                drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, &json!({"files":[{"id":"occupied", "name":"100% new.svg", "mimeType":"text/plain", "parents":["folder-id"]}]}).to_string()).await;
            }
        );
        assert!(blocked.is_err());
        let (outcome, ()) = tokio::join!(
            Arc::clone(&drive.runtime).apply_pending_item(JobId(21), 0, item, true, ConflictResolution::Fail, 0),
            async {
                drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, "{\"files\":[]}").await;
                patch(json!({}), alias("100% new", "folder-id"), Some("canonical-root")).await;
            }
        );
        let outcome = outcome.unwrap();
        assert!(outcome.applied && outcome.undoable);
        let receipt = outcome.exact_move.unwrap();
        assert_eq!(receipt.after.object.key, source.key);
        assert_eq!(receipt.after.object.parent_stable_id, Some(StableId("folder-alias".into())));
        assert_eq!(outcome.installed_path.as_deref(), destination.to_str());
        for (from, to, previous, next) in [
            (&receipt.after, &receipt.before, "folder-id", "canonical-root"),
            (&receipt.before, &receipt.after, "canonical-root", "folder-id"),
        ] {
            let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(from, to, &guidance), async {
                drive.get(ALIAS, &alias("100% new", previous).to_string()).await;
                drive.get(ROOT, &root.to_string()).await;
                drive.get_folder_shortcut(&destination_shortcut, &folder).await;
                drive.get(DRIVE_FILES, "{\"files\":[]}").await;
                patch(json!({}), alias("100% new", next), Some(previous)).await;
            });
            result.unwrap();
        }
        // The file is still in the moved-to folder: a stale rename Undo must stop before PATCH.
        let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(&renamed.after, &renamed.before, &guidance), async {
            drive.get(ALIAS, &alias("100% new", "folder-id").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
        });
        assert!(result.is_err());
        // After the file is back under its original parent, replay restores the raw
        // name, including the slash, not its encoded or export-suffixed display name.
        let (result, ()) = tokio::join!(drive.runtime.replay_exact_drive_move(&renamed.after, &renamed.before, &guidance), async {
            drive.get(ALIAS, &alias("100% new", "canonical-root").to_string()).await;
            drive.get(ROOT, &root.to_string()).await;
            drive.get(DRIVE_FILES, &json!({"files":[alias("100% new", "canonical-root"), destination_shortcut]}).to_string()).await;
            patch(json!({"name":"Old/Name"}), alias("Old/Name", "canonical-root"), None).await;
        });
        result.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn pane_opens_a_folder_shortcut_by_alias_and_revalidates_an_empty_listing() {
    use crate::messages::{Message, PaneMessage};
    use crate::state::{AppState, DirectoryTarget};
    use serde_json::json;
    tokio::time::timeout(StdDuration::from_secs(5), async {
        const FOLDER: &str = "application/vnd.google-apps.folder";
        let drive = DriveRelayFixture::new().await;
        let runtime = &drive.runtime;
        let guidance = runtime.backend_error_guidance();
        let mut alias = json!({
            "id":"shortcut-id", "name":"Team/Docs", "mimeType":"application/vnd.google-apps.shortcut",
            "shortcutDetails": {"targetMimeType": FOLDER},
        });
        let listing = json!({"files": [&alias]}).to_string();
        alias["shortcutDetails"] = json!({"targetId": "physical-id"});
        let mut folder = json!({"id":"physical-id", "name":"Different name", "mimeType": FOLDER});
        let (listed, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, &guidance),
            drive.get(DRIVE_FILES, &listing),
        );
        let [entry] = listed.unwrap().try_into().expect("one shortcut row");
        assert!(entry.is_dir && entry.is_symlink);
        let object = entry.object_ref.clone();
        assert_eq!(object.key.stable_id.0, "shortcut-id");
        assert_eq!(object.display_path, format!("{}/Team%2FDocs", drive.root));
        let mut state = AppState::default();
        state.pane_mut(0).replace_entries(vec![entry]);
        let _task = crate::update::update(&mut state, Message::Pane(0, PaneMessage::NavigateTo(0)));
        let DirectoryTarget::Object(target) = state.pane(0).directory_target() else {
            panic!("opening a Drive folder must use its exact object reference");
        };
        assert_eq!(target.key, object.key);
        assert_eq!(target.display_path, object.display_path);
        assert_eq!(target.parent_stable_id, object.parent_stable_id);
        let (children, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            async {
                drive.get_folder_shortcut(&alias, &folder).await;
                drive.get(DRIVE_FILES, r#"{"files": [{"id":"child-id","name":"Example.txt","mimeType":"text/plain"}]}"#).await;
            },
        );
        let [child] = children.unwrap().try_into().expect("one target child");
        assert_eq!(child.object_ref.key.stable_id.0, "child-id");
        assert_eq!(child.object_ref.parent_stable_id.as_ref(), Some(&target.key.stable_id));
        assert_eq!(child.object_ref.display_path, format!("{}/Example.txt", target.display_path));
        let (empty, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            async {
                drive.get_folder_shortcut(&alias, &folder).await;
                drive.get(DRIVE_FILES, r#"{"files":[]}"#).await;
            },
        );
        assert!(empty.unwrap().is_empty());
        // Reopening with a recent empty snapshot must still check the now-trashed target.
        folder["trashed"] = json!(true);
        let (stale, ()) = tokio::join!(
            runtime.read_directory_object(&target, true, None, &guidance),
            drive.get_folder_shortcut(&alias, &folder),
        );
        assert!(stale.is_err());
    }).await.unwrap();
}

#[tokio::test]
async fn drive_path_routing_keeps_live_resource_context_until_listing_replaces_it() {
    use serde_json::json;
    let drive = DriveRelayFixture::new().await;
    let runtime = &drive.runtime;
    let guidance = runtime.backend_error_guidance();
    let path = Path::new(&drive.destination);
    let resolved = runtime.resolve_backend(path);
    let mut file = DriveRelayFixture::file_metadata(1);
    file["resourceKey"] = json!("synthetic-ui-resource-key");
    let (drive, guidance) = (&drive, &guidance);
    let list = |file| async move {
        let body = json!({"files": [file]}).to_string();
        let (entries, ()) = tokio::join!(
            runtime.read_directory_entries(&drive.root, true, None, guidance),
            drive.get(DRIVE_FILES, &body),
        );
        entries.unwrap()
    };
    tokio::time::timeout(StdDuration::from_secs(5), async {
        let entries = list(file.clone()).await;
        let listed = &entries[0].object_ref;
        let routed = runtime.object_ref_for_path(path, &resolved).unwrap();
        assert_eq!(routed.key, listed.key);
        assert!(routed.context.is_some());
        assert!(!format!("{routed:?} {:?}", routed.context).contains("synthetic-ui-resource-key"));

        let renamed = resolved
            .adapter
            .rename_destination(&routed, "renamed.bin")
            .unwrap()
            .unwrap();
        assert!(renamed.context.is_some());

        file.as_object_mut().unwrap().remove("resourceKey");
        list(file).await;
        let routed = runtime.object_ref_for_path(path, &resolved).unwrap();
        assert_eq!(routed.key, listed.key);
        assert!(routed.context.is_none());
    })
    .await
    .unwrap();
}
