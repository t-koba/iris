use super::*;

const DRIVE_LOCAL_SOURCE: &str = "/drive/v3/files/download-id";

impl DriveRelayFixture {
    fn download_source(&self) -> PendingFileItem {
        PendingFileItem {
            replay_source: None,
            source: ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId(ID.into()),
                    stable_id: StableId("download-id".into()),
                },
                parent_stable_id: Some(StableId("canonical-root".into())),
                display_path: Path::new(&self.root)
                    .join("source.bin")
                    .to_string_lossy()
                    .into_owned(),
                context: None,
                local_path_is_lossy: false,
            },
            destination_path: self.download_path().to_string_lossy().into_owned(),
            undoable: true,
            installed_path: None,
        }
    }

    fn download_path(&self) -> PathBuf {
        self.source.with_file_name("download.bin")
    }

    async fn seed_download_move(
        &self,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        crate::runtime::transfer_driver::tests::seed_legacy_drive_move(
            &self.runtime,
            self.download_source(),
        )
        .await
    }

    async fn download_metadata(&self, version: u64, trashed: bool) {
        self.get(
            DRIVE_LOCAL_SOURCE,
            &download_metadata(version, trashed).to_string(),
        )
        .await;
    }

    async fn serve_download_copy(&self) {
        self.download_metadata(1, false).await;
        self.get(
            DRIVE_FILES,
            &serde_json::json!({"files":[download_metadata(1, false)]}).to_string(),
        )
        .await;
        for metadata_reads in [1, 2] {
            for _ in 0..metadata_reads {
                self.download_metadata(1, false).await;
            }
            let (socket, _) = drive_request(
                &self.listener,
                "GET",
                &format!("{DRIVE_LOCAL_SOURCE}?alt=media&supportsAllDrives=true"),
            )
            .await;
            drive_reply(socket, "200 OK", "", DRIVE_PAYLOAD).await;
        }
    }

    async fn download_patch(&self, version: u64, trashed: bool) {
        self.download_patch_response(trashed, &download_metadata(version, trashed))
            .await;
    }

    async fn download_patch_response(&self, trashed: bool, response: &serde_json::Value) {
        // Pin the whole query: compensation must never add or remove a parent.
        let fields = "id,name,mimeType,parents,size,driveId,trashed,explicitlyTrashed,headRevisionId,version,resourceKey";
        let route = format!(
            "{DRIVE_LOCAL_SOURCE}?fields={}&supportsAllDrives=true",
            fields.replace(',', "%2C")
        );
        let body = drive_exchange(
            &self.listener,
            "PATCH",
            &route,
            "",
            response.to_string().as_bytes(),
        )
        .await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"trashed":trashed})
        );
    }
}

fn download_metadata(version: u64, trashed: bool) -> serde_json::Value {
    serde_json::json!({
        "id":"download-id", "name":"source.bin", "mimeType":"application/octet-stream",
        "parents":["canonical-root"], "version":version.to_string(), "headRevisionId":"revision-a",
        "size":DRIVE_PAYLOAD.len().to_string(), "trashed":trashed, "explicitlyTrashed":trashed,
    })
}

#[tokio::test]
async fn drive_to_local_move_preserves_destination_on_racing_drive_trash() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            // Another client trashed it first. No PATCH or DELETE is authorized.
            f.download_metadata(2, true).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(receipts.len(), 1);
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_compensates_trash_of_newer_revision() {
    let f = DriveRelayFixture::new().await;
    let mut newer = download_metadata(3, true);
    newer["headRevisionId"] = serde_json::json!("revision-b");
    newer["size"] = serde_json::json!((DRIVE_PAYLOAD.len() + 1).to_string());
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch_response(true, &newer).await;
            f.get(DRIVE_LOCAL_SOURCE, &newer.to_string()).await;
            newer["version"] = serde_json::json!("4");
            newer["trashed"] = serde_json::json!(false);
            newer["explicitlyTrashed"] = serde_json::json!(false);
            f.download_patch_response(false, &newer).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
    assert_eq!(receipts.len(), 1);
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    // There is no server response scripted for Redo: it must not even try Drive.
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, false, &guidance)
    )
    .await
    .is_err());
}

#[tokio::test]
async fn drive_to_local_move_does_not_reattach_newer_trashed_revision() {
    let f = DriveRelayFixture::new().await;
    let mut newer = download_metadata(3, true);
    newer["headRevisionId"] = serde_json::json!("revision-b");
    newer["size"] = serde_json::json!((DRIVE_PAYLOAD.len() + 1).to_string());
    newer["parents"] = serde_json::json!([]);
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch_response(true, &newer).await;
            f.get(DRIVE_LOCAL_SOURCE, &newer.to_string()).await;
        })
    })
    .await;
    assert!(result.is_err());
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let newer = newer.to_string();
    let (undo, ()) = bounded_download(async {
        tokio::join!(
            f.runtime
                .replay_drive_transfer_move(receipt, true, &guidance),
            f.get(DRIVE_LOCAL_SOURCE, &newer),
        )
    })
    .await;
    assert!(undo.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_checks_destination_identity_and_content_before_undo() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(result.unwrap().applied);
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let path = f.download_path();
    let guidance = f.runtime.backend_error_guidance();
    let edited = vec![b'x'; DRIVE_PAYLOAD.len()];
    std::fs::write(&path, &edited).unwrap();
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, true, &guidance)
    )
    .await
    .unwrap_err()
    .contains("content changed"));
    assert_eq!(std::fs::read(&path).unwrap(), edited);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, DRIVE_PAYLOAD).unwrap();
    assert!(bounded_download(
        f.runtime
            .replay_drive_transfer_move(receipt, true, &guidance)
    )
    .await
    .unwrap_err()
    .contains("identity changed"));
    assert_eq!(std::fs::read(path).unwrap(), DRIVE_PAYLOAD);
}

#[tokio::test]
async fn drive_to_local_move_retries_exact_fake_trash_receipt_after_conflicts() {
    use iris_backends::common::rename_no_replace;
    use iris_platform_integration::trash::TrashReceipt;
    use std::cell::{Cell, RefCell};

    let f = DriveRelayFixture::new().await;
    let ((outcome, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(outcome.unwrap().applied);
    let Some(crate::runtime::drive_transfer_move::DriveTransferMove::Local(receipt)) =
        &receipts[0].drive_transfer_move
    else {
        panic!("expected a Drive-to-local receipt");
    };
    let destination = f.download_path();
    let id = get_local_stable_id(&destination).unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let fake_trash = tempfile::tempdir_in(destination.parent().unwrap()).unwrap();
    let trashed_path = fake_trash.path().join("entry");
    let issued = RefCell::new(None);
    let restores = Cell::new(0);
    let replay = |undo| {
        f.runtime.replay_drive_local_move_with_trash(
            receipt,
            undo,
            &guidance,
            async |original_path: PathBuf| {
                rename_no_replace(&original_path, &trashed_path).unwrap();
                let exact = TrashReceipt {
                    original_path,
                    trashed_path: Some(trashed_path.clone()),
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: Some("synthetic-deletion".into()),
                };
                assert!(issued.replace(Some(exact.clone())).is_none());
                Ok(exact)
            },
            async |exact: TrashReceipt| {
                assert_eq!(Some(&exact), issued.borrow().as_ref());
                restores.set(restores.get() + 1);
                if restores.get() == 1 {
                    return Err("synthetic restore failure".into());
                }
                rename_no_replace(exact.trashed_path.as_deref().unwrap(), &exact.original_path)
                    .unwrap();
                Ok(())
            },
        )
    };

    let (undo, ()) = bounded_download(async {
        tokio::join!(replay(true), async {
            f.download_metadata(2, true).await;
            f.download_patch(3, false).await;
        })
    })
    .await;
    undo.unwrap();
    assert!(!destination.exists());
    assert_eq!(get_local_stable_id(&trashed_path).unwrap(), id);
    let staged = issued.borrow().as_ref().unwrap().original_path.clone();
    assert!(!staged.exists());

    std::fs::write(&destination, b"occupied").unwrap();
    // No Drive response is scripted: a destination conflict must stop replay first.
    assert!(bounded_download(replay(false))
        .await
        .unwrap_err()
        .contains("occupied"));
    assert_eq!(std::fs::read(&destination).unwrap(), b"occupied");
    std::fs::remove_file(&destination).unwrap();

    // Even identical bytes at the staging path are not the trashed file.
    std::fs::write(&staged, DRIVE_PAYLOAD).unwrap();
    let conflict_id = get_local_stable_id(&staged).unwrap();
    let (redo, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert!(redo.unwrap_err().contains("identity changed"));
    assert_eq!(get_local_stable_id(&staged).unwrap(), conflict_id);
    assert_eq!(std::fs::read(&staged).unwrap(), DRIVE_PAYLOAD);
    assert!(!destination.exists());
    assert_eq!(restores.get(), 0);
    std::fs::remove_file(&staged).unwrap();

    let (redo, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert_eq!(redo.unwrap_err(), "synthetic restore failure");
    assert_eq!(get_local_stable_id(&trashed_path).unwrap(), id);
    assert!(!destination.exists());

    let (redo, ()) = bounded_download(async {
        tokio::join!(replay(false), async {
            f.download_metadata(3, false).await;
            f.download_metadata(3, false).await;
            f.download_patch(4, true).await;
        })
    })
    .await;
    redo.unwrap();
    assert_eq!(restores.get(), 2);
    assert!(!trashed_path.exists());
    assert_eq!(get_local_stable_id(&destination).unwrap(), id);
    assert_eq!(std::fs::read(destination).unwrap(), DRIVE_PAYLOAD);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn drive_to_local_move_undo_redo_reuses_exact_os_trash_receipt() {
    // Use an isolated Trash in a child process; avoid changing process-global env
    // or placing synthetic files in a user's actual Trash during a test run.
    const CHILD: &str = "IRIS_DRIVE_LOCAL_MOVE_TRASH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let data = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["drive_to_local_move_undo_redo_reuses_exact_os_trash_receipt"])
            .env(CHILD, "1")
            .env("XDG_DATA_HOME", data.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let f = DriveRelayFixture::new().await;
    let ((outcome, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            f.download_patch(2, true).await;
        })
    })
    .await;
    assert!(!outcome.unwrap().undoable); // No path-based fallback.
    let receipt = receipts[0].drive_transfer_move.as_ref().unwrap();
    let guidance = f.runtime.backend_error_guidance();
    let replay = |undo| {
        f.runtime
            .replay_drive_transfer_move(receipt, undo, &guidance)
    };
    for version in [2, 3] {
        let (result, ()) = bounded_download(async {
            tokio::join!(replay(true), async {
                f.download_metadata(version, version == 2).await;
                if version == 2 {
                    f.download_patch(3, false).await;
                }
            })
        })
        .await;
        result.unwrap();
        assert!(!f.download_path().exists());
    }
    let destination = f.download_path();
    let parent = destination.parent().unwrap();
    let stage = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".iris-drive-move-"))
        })
        .expect("retained Drive Move staging directory");
    let staged = stage.join("file");
    std::fs::write(&staged, b"conflicting staging entry").unwrap();
    let (result, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(3, false)) })
            .await;
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(&staged).unwrap(),
        b"conflicting staging entry"
    );
    std::fs::remove_file(&staged).unwrap();

    std::fs::write(f.download_path(), b"occupied").unwrap();
    assert!(bounded_download(replay(false))
        .await
        .unwrap_err()
        .contains("occupied"));
    assert_eq!(std::fs::read(f.download_path()).unwrap(), b"occupied");
    std::fs::remove_file(f.download_path()).unwrap();
    let (result, ()) = bounded_download(async {
        tokio::join!(replay(false), async {
            f.download_metadata(3, false).await;
            f.download_metadata(3, false).await;
            let (socket, _) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            drop(socket); // Lost PATCH response. First reconciliation still sees old state.
            f.download_metadata(3, false).await;
        })
    })
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(f.download_path()).unwrap(), DRIVE_PAYLOAD);
    let (result, ()) =
        bounded_download(async { tokio::join!(replay(false), f.download_metadata(4, true)) }).await;
    result.unwrap(); // Retry observes the settled PATCH; does not restore/trash a second time.
}

#[tokio::test]
async fn drive_to_local_move_retry_reconciles_without_second_install_or_journal_entry() {
    let f = DriveRelayFixture::new().await;
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            let (socket, _) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            drop(socket);
            f.download_metadata(1, false).await;
        })
    })
    .await;
    assert!(result.is_err());
    let id = get_local_stable_id(&f.download_path()).unwrap();
    let receipt = receipts[0].drive_transfer_move.clone().unwrap();
    let ((result, receipts), ()) = bounded_download(async {
        tokio::join!(
            f.runtime.clone().apply_pending_item_recording(
                JobId(7801),
                0,
                (f.download_source(), None, Some(receipt)),
                true,
                false,
                ConflictResolution::Fail,
                0,
            ),
            f.download_metadata(2, true)
        )
    })
    .await;
    let outcome = result.unwrap();
    assert!(outcome.applied);
    assert_eq!(outcome.bytes_completed, 0); // Retry only reconciles Drive Trash.
    assert!(receipts.is_empty());
    assert_eq!(get_local_stable_id(&f.download_path()).unwrap(), id);
}

#[tokio::test]
async fn drive_to_local_move_restores_source_when_destination_is_replaced_during_trash() {
    let f = DriveRelayFixture::new().await;
    let ((result, _), ()) = bounded_download(async {
        tokio::join!(f.seed_download_move(), async {
            f.serve_download_copy().await;
            f.download_metadata(1, false).await;
            let (socket, body) = drive_request(&f.listener, "PATCH", DRIVE_LOCAL_SOURCE).await;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"trashed":true})
            );
            std::fs::rename(f.download_path(), f.download_path().with_extension("saved")).unwrap();
            std::fs::write(f.download_path(), b"unrelated").unwrap();
            drive_reply(
                socket,
                "200 OK",
                "",
                download_metadata(2, true).to_string().as_bytes(),
            )
            .await;
            f.download_metadata(2, true).await;
            f.download_patch(3, false).await;
        })
    })
    .await;
    assert!(result
        .unwrap_err()
        .message()
        .contains("Google Drive source restored"));
    assert_eq!(std::fs::read(f.download_path()).unwrap(), b"unrelated");
    assert_eq!(
        std::fs::read(f.download_path().with_extension("saved")).unwrap(),
        DRIVE_PAYLOAD
    );
}

#[tokio::test]
async fn new_drive_to_local_move_refuses_without_copy_or_trash_but_can_skip() {
    let f = DriveRelayFixture::new().await;
    let path = f.download_path();
    let unsupported = &f
        .runtime
        .backend_error_guidance()
        .drive_source_move_unsupported;
    for (policy, occupied) in [
        (ConflictResolution::Fail, false),
        (ConflictResolution::Skip, false),
        (ConflictResolution::Skip, true),
        (ConflictResolution::Overwrite, true),
    ] {
        if occupied {
            std::fs::write(&path, b"existing").unwrap();
        }
        let skip = matches!(policy, ConflictResolution::Skip) && occupied;
        let (result, receipts) = bounded_download(async {
            tokio::select! {
                biased;
                request = f.listener.accept() => panic!("unexpected Drive request: {request:?}"),
                result = f.runtime.clone().apply_pending_item_recording(
                    JobId(7801),
                    0,
                    (f.download_source(), None, None),
                    true,
                    false,
                    policy,
                    0,
                ) => result,
            }
        })
        .await;
        assert!(receipts.is_empty());
        if skip {
            assert!(!result.unwrap().applied);
        } else {
            assert_eq!(result.unwrap_err().message(), unsupported);
        }
        if occupied {
            assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        } else {
            assert!(!path.exists());
        }
    }
}
