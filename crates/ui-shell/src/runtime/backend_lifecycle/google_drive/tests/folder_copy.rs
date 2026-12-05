use super::*;
use serde_json::{json, Value};

const FOLDER: &str = "application/vnd.google-apps.folder";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";
const SOURCE: &str = "0BxA";
const CHILD: &str = "0BxB";
const LEAF: &str = "0BxC";
const ALIAS: &str = "0BxD";
const ROOT: &str = "canonical-root";

fn folder(id: &str, name: &str, parent: &str) -> Value {
    json!({"id": id, "name": name, "mimeType": FOLDER, "parents": [parent]})
}

fn alias(target: Option<&str>) -> Value {
    let mut file = json!({"id": ALIAS, "name": "Alias", "mimeType": SHORTCUT, "parents": [ROOT]});
    if let Some(target) = target {
        file["shortcutDetails"] = json!({"targetId": target, "targetMimeType": FOLDER});
    }
    file
}

/// The only successful replies describe the synthetic tree. No HTTP mutation or alias
/// media lookup is accepted, including when an unsafe destination is being resolved.
async fn serve_tree(drive: &DriveRelayFixture, root_alias: Value, children: &[Value], media: bool) {
    let root = folder(ROOT, "My Drive", "");
    let source = folder(SOURCE, "Source", ROOT);
    let child = folder(CHILD, "Nested", SOURCE);
    let leaf = json!({"id": LEAF, "name": "photo.bin", "mimeType": "application/octet-stream",
        "parents": [CHILD], "size": DRIVE_PAYLOAD.len().to_string()});
    loop {
        let (socket, method, target, body) = read_drive_request(&drive.listener).await;
        assert_eq!(method, "GET", "unsafe Drive request to {target}");
        assert!(body.is_empty());
        let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
        let query: HashMap<_, _> = url.query_pairs().collect();
        let id = url.path().strip_prefix(DRIVE_FILES).unwrap();
        let response = if id.is_empty() {
            match query["q"].as_ref() {
                "'root' in parents and trashed = false" => json!({"files": [&source, &root_alias]}),
                "'0BxA' in parents and trashed = false" => json!({"files": children}),
                "'0BxB' in parents and trashed = false" => {
                    json!({"files": if media { vec![&leaf] } else { vec![] }})
                }
                query => panic!("unexpected Drive listing: {query}"),
            }
        } else {
            if query.get("alt").is_some_and(|value| value == "media") {
                assert!(
                    media && id == format!("/{LEAF}"),
                    "unexpected Drive download: {id}"
                );
                drive_reply(socket, "200 OK", "", DRIVE_PAYLOAD).await;
                continue;
            }
            match &id[1..] {
                "root" | ROOT => root.clone(),
                SOURCE => source.clone(),
                CHILD => child.clone(),
                LEAF if media => leaf.clone(),
                ALIAS => root_alias.clone(),
                _ => panic!("unexpected Drive metadata request: {id}"),
            }
        };
        drive_reply(socket, "200 OK", "", response.to_string().as_bytes()).await;
    }
}

async fn register_second_loopback_drive(drive: &DriveRelayFixture, id: &str) -> String {
    let backend_id = BackendId(id.into());
    let client = DriveClient::with_loopback(
        ACCESS,
        DriveLimits::default(),
        drive.listener.local_addr().unwrap(),
    )
    .unwrap();
    drive
        .runtime
        .register_remote_backend(
            backend_id.clone(),
            "Second loopback Drive".into(),
            StableId("root".into()),
            VolumeKind::OtherNetwork,
            Arc::new(GoogleDriveAdapter::new(client, backend_id)),
        )
        .path
}

async fn listed(drive: &DriveRelayFixture, id: &str) -> ObjectRef {
    drive
        .runtime
        .read_directory_entries(
            &drive.root,
            true,
            None,
            &drive.runtime.backend_error_guidance(),
        )
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.object_ref.key.stable_id.0 == id)
        .unwrap()
        .object_ref
}

async fn transfer(
    drive: &DriveRelayFixture,
    source: ObjectRef,
    destination: &Path,
    is_move: bool,
    resolution: ConflictResolution,
) -> Result<TransferItemOutcome, TransferFailure> {
    drive
        .runtime
        .clone()
        .apply_pending_item(
            JobId(42),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_str().unwrap().into(),
                installed_path: None,
                undoable: true,
            },
            is_move,
            resolution,
            0,
        )
        .await
}

async fn with_tree<T>(
    drive: &DriveRelayFixture,
    root_alias: Value,
    children: &[Value],
    media: bool,
    test: impl std::future::Future<Output = T>,
) -> T {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        tokio::select! {
            biased;
            () = serve_tree(drive, root_alias, children, media) => unreachable!(),
            result = test => result,
        }
    })
    .await
    .expect("loopback folder transfer completed")
}

#[tokio::test]
async fn opaque_folder_copy_traverses_nested_exact_ids() {
    let drive = DriveRelayFixture::new().await;
    let destination = drive._temp.path().join("copy");
    with_tree(
        &drive,
        alias(Some(CHILD)),
        &[folder(CHILD, "Nested", SOURCE)],
        true,
        async {
            let source = listed(&drive, SOURCE).await;
            // The listed folder is classified from its exact completed parent snapshot.
            let result = transfer(
                &drive,
                source.clone(),
                &destination,
                false,
                ConflictResolution::Fail,
            )
            .await
            .unwrap();
            assert!(result.applied);
            assert_eq!(result.bytes_completed, DRIVE_PAYLOAD.len() as u64);

            // A restored reference without parent metadata re-establishes type from Drive.
            let mut restored = source;
            restored.parent_stable_id = None;
            let fallback = drive._temp.path().join("copy-fallback");
            let result = transfer(&drive, restored, &fallback, false, ConflictResolution::Fail)
                .await
                .unwrap();
            assert!(result.applied);
            assert_eq!(result.bytes_completed, DRIVE_PAYLOAD.len() as u64);
            assert_eq!(
                std::fs::read(fallback.join("Nested/photo.bin")).unwrap(),
                DRIVE_PAYLOAD
            );
        },
    )
    .await;
    assert_eq!(
        std::fs::read(destination.join("Nested/photo.bin")).unwrap(),
        DRIVE_PAYLOAD
    );
}

#[tokio::test]
async fn folder_copy_rejects_a_selected_shortcut_and_a_nested_cycle_before_writing() {
    let drive = DriveRelayFixture::new().await;
    let destination = drive._temp.path().join("copy");
    let mut cycle = alias(Some(SOURCE));
    cycle["id"] = json!("0BxE");
    cycle["parents"] = json!([SOURCE]);
    with_tree(&drive, alias(Some(SOURCE)), &[cycle], false, async {
        for id in [ALIAS, SOURCE] {
            let source = listed(&drive, id).await;
            let error = transfer(&drive, source, &destination, false, ConflictResolution::Fail).await.unwrap_err();
            assert!(matches!(error, TransferFailure::Error(message) if message.contains("folder shortcut")));
            assert!(!destination.exists());
        }
    }).await;
}

#[tokio::test]
async fn folder_copy_fails_closed_when_uncached_shortcut_target_is_unknown() {
    let drive = DriveRelayFixture::new().await;
    let destination = drive._temp.path().join("copy");
    with_tree(&drive, alias(None), &[], false, async {
        let mut source = listed(&drive, ALIAS).await;
        source.parent_stable_id = None;
        let error = transfer(&drive, source, &destination, false, ConflictResolution::Fail).await.unwrap_err();
        assert!(matches!(error, TransferFailure::Error(message) if message.contains("no valid target ID")));
        assert!(!destination.exists());
    }).await;
}

#[tokio::test]
async fn folder_copy_and_move_reject_physical_descendants_through_aliases_without_writes() {
    let drive = DriveRelayFixture::new().await;
    let destination = Path::new(&drive.root).join("Alias");
    with_tree(&drive, alias(Some(CHILD)), &[folder(CHILD, "Nested", SOURCE)], false, async {
        let source = listed(&drive, SOURCE).await;
        for (path, is_move, resolution) in [
            (destination.join("Copy"), false, ConflictResolution::Fail),
            (destination.clone(), false, ConflictResolution::Overwrite),
            (destination.join("Move"), true, ConflictResolution::Fail),
        ] {
            let error = transfer(&drive, source.clone(), &path, is_move, resolution).await.unwrap_err();
            assert!(matches!(&error, TransferFailure::Error(message) if message.contains("into itself or one of its descendants")), "{path:?} (move={is_move}): {error:?}");
        }
    }).await;
}

#[tokio::test]
async fn folder_copy_rejects_a_physical_descendant_through_another_connection_alias() {
    let drive = DriveRelayFixture::new().await;
    let second_root =
        register_second_loopback_drive(&drive, "google-drive:abcdef0123456789abcdef0123456789")
            .await;
    let destination = Path::new(&second_root).join("Alias/Copy");
    with_tree(
        &drive,
        alias(Some(CHILD)),
        &[folder(CHILD, "Nested", SOURCE)],
        false,
        async {
            let source = listed(&drive, SOURCE).await;
            let error = transfer(
                &drive,
                source,
                &destination,
                false,
                ConflictResolution::Fail,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                error,
                TransferFailure::Error(message)
                    if message.contains("into itself or one of its descendants")
            ));
        },
    )
    .await;
}

#[tokio::test]
async fn cross_drive_folder_move_refuses_before_copy_or_trash() {
    let drive = DriveRelayFixture::new().await;
    let second_root =
        register_second_loopback_drive(&drive, "google-drive:abcdef0123456789abcdef0123456789")
            .await;
    let source = with_tree(&drive, alias(None), &[], false, listed(&drive, SOURCE)).await;
    let destination = Path::new(&second_root).join("Source");
    let error = bounded_download(async {
        tokio::select! {
            biased;
            request = drive.listener.accept() => panic!("unexpected Drive request: {request:?}"),
            result = transfer(&drive, source, &destination, true, ConflictResolution::Fail) => result.unwrap_err(),
        }
    })
    .await;
    assert_eq!(
        error.message(),
        drive
            .runtime
            .backend_error_guidance()
            .drive_source_move_unsupported
    );
}
