use super::*;
use crate::runtime::drive_transfer_move::DriveTransferMove;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const DESTINATION: &str = "google-drive:fedcba9876543210fedcba9876543210";

struct Endpoint {
    listener: TcpListener,
    backend: &'static str,
    id: &'static str,
    folder: &'static str,
    root: String,
}

impl Endpoint {
    async fn new(
        runtime: &AppRuntime,
        backend: &'static str,
        id: &'static str,
        folder: &'static str,
    ) -> Self {
        let (listener, root) = register_loopback_drive(runtime, backend).await;
        Self {
            listener,
            backend,
            id,
            folder,
            root,
        }
    }

    fn path(&self) -> String {
        Path::new(&self.root)
            .join("file.bin")
            .to_string_lossy()
            .into_owned()
    }

    fn route(&self) -> String {
        format!("{DRIVE_FILES}/{}", self.id)
    }

    fn file(&self, version: u64, trashed: bool) -> Value {
        json!({
            "id": self.id, "name": "file.bin", "mimeType": "application/octet-stream",
            "parents": [self.folder], "trashed": trashed, "explicitlyTrashed": trashed,
            "size": DRIVE_PAYLOAD.len().to_string(), "version": version.to_string(),
            "headRevisionId": "binary-revision",
        })
    }

    async fn get(&self, route: &str, response: Value) {
        drive_exchange(
            &self.listener,
            "GET",
            route,
            "",
            response.to_string().as_bytes(),
        )
        .await;
    }

    async fn metadata(&self, version: u64, trashed: bool) {
        self.get(&self.route(), self.file(version, trashed)).await;
    }

    async fn listing(&self, files: &[Value]) {
        self.get(DRIVE_FILES, json!({"files": files})).await;
    }

    async fn folder(&self, id: &str) {
        self.get(&format!("{DRIVE_FILES}/{id}"), json!({
            "id": self.folder, "name": "My Drive", "mimeType": "application/vnd.google-apps.folder",
        })).await;
    }

    async fn media(&self, bytes: &[u8]) {
        drive_exchange(
            &self.listener,
            "GET",
            &format!("{}?alt=media&supportsAllDrives=true", self.route()),
            "",
            bytes,
        )
        .await;
    }

    async fn capture(&self) {
        self.metadata(1, false).await;
        self.listing(&[self.file(1, false)]).await;
    }

    async fn check(&self, version: u64, head: &str) {
        self.media(DRIVE_PAYLOAD).await;
        self.listing(&[self.file(version, false)]).await;
        let mut file = self.file(version, false);
        file["headRevisionId"] = json!(head);
        self.get(&self.route(), file).await;
    }

    async fn patch(&self, trashed: bool, response: Option<Value>) {
        let fields = "id%2Cname%2CmimeType%2Cparents%2Csize%2CdriveId%2Ctrashed%2CexplicitlyTrashed%2CheadRevisionId%2Cversion%2CresourceKey";
        let route = format!("{}?fields={fields}&supportsAllDrives=true", self.route());
        let (socket, body) = drive_request(&self.listener, "PATCH", &route).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"trashed":trashed})
        );
        if let Some(response) = response {
            drive_reply(socket, "200 OK", "", response.to_string().as_bytes()).await;
        } // Otherwise the mutation took effect but its response was lost.
    }

    async fn restore(&self, version: u64) {
        self.metadata(version, true).await;
        self.folder(self.folder).await;
        self.listing(&[]).await;
        self.metadata(version, true).await;
        self.patch(false, Some(self.file(version + 1, false))).await;
    }

    async fn assert_no_request(&self) {
        assert!(
            tokio::time::timeout(StdDuration::from_millis(15), self.listener.accept())
                .await
                .is_err()
        );
    }
}

struct Pair {
    _temp: tempfile::TempDir,
    runtime: Arc<AppRuntime>,
    src: Endpoint,
    dst: Endpoint,
}

impl Pair {
    async fn new() -> Self {
        let (_temp, runtime, _) = test_runtime();
        let src = Endpoint::new(&runtime, ID, "source-id", "source-root").await;
        let dst = Endpoint::new(&runtime, DESTINATION, "destination-id", "destination-root").await;
        Self {
            _temp,
            runtime,
            src,
            dst,
        }
    }

    fn item(&self) -> PendingFileItem {
        PendingFileItem {
            replay_source: None,
            source: ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId(self.src.backend.into()),
                    stable_id: StableId(self.src.id.into()),
                },
                parent_stable_id: Some(StableId(self.src.folder.into())),
                display_path: self.src.path(),
                context: None,
                local_path_is_lossy: false,
            },
            destination_path: self.dst.path(),
            installed_path: None,
            undoable: true,
        }
    }

    async fn seed_move(
        &self,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        crate::runtime::transfer_driver::tests::seed_legacy_drive_move(&self.runtime, self.item())
            .await
    }

    async fn run(
        &self,
        policy: ConflictResolution,
        retry: Option<DriveTransferMove>,
    ) -> (
        Result<TransferItemOutcome, TransferFailure>,
        Vec<crate::undo::UndoItem>,
    ) {
        self.runtime
            .clone()
            .apply_pending_item_recording(
                JobId(7790),
                0,
                (self.item(), None, retry),
                true,
                false,
                policy,
                0,
            )
            .await
    }

    async fn replay(&self, receipt: &DriveTransferMove, undo: bool) -> Result<(), String> {
        self.runtime
            .replay_drive_transfer_move(receipt, undo, &self.runtime.backend_error_guidance())
            .await
    }

    async fn serve_upload(&self, final_response: Value) {
        self.src.capture().await;
        self.dst.folder("root").await;
        self.dst.listing(&[]).await;
        self.src.media(DRIVE_PAYLOAD).await;
        self.dst.folder(self.dst.folder).await;
        self.dst.listing(&[]).await;
        let session = format!("{DRIVE_UPLOAD}?upload_id=cross-drive");
        let location = format!(
            "Location: http://{}{session}\r\n",
            self.dst.listener.local_addr().unwrap()
        );
        let body = drive_exchange(&self.dst.listener, "POST", DRIVE_UPLOAD, &location, b"").await;
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"name":"file.bin","parents":[self.dst.folder]})
        );
        let body = drive_exchange(
            &self.dst.listener,
            "PUT",
            &session,
            "",
            final_response.to_string().as_bytes(),
        )
        .await;
        assert_eq!(body, DRIVE_PAYLOAD);
    }

    async fn serve_copy(&self) {
        self.serve_upload(self.dst.file(1, false)).await;
        self.src.media(DRIVE_PAYLOAD).await;
        self.dst.media(DRIVE_PAYLOAD).await;
        self.dst.capture().await;
        self.dst.check(1, "binary-revision").await;
    }

    async fn no_more_requests(&self) {
        tokio::join!(self.src.assert_no_request(), self.dst.assert_no_request());
    }
}

#[tokio::test]
async fn cross_drive_move_round_trips_exact_ids_with_reconciled_trash_responses() {
    for response in ["exact", "lost", "uncertain", "mismatched"] {
        bounded_download(async {
            let f = Pair::new().await;
            let ((result, mut receipts), ()) = tokio::join!(f.seed_move(), async {
                f.serve_copy().await;
                f.src.metadata(1, false).await;
                let mut trash = f.src.file(2, true);
                if response == "mismatched" {
                    trash["id"] = json!(f.dst.id);
                }
                f.src
                    .patch(
                        true,
                        matches!(response, "exact" | "mismatched").then_some(trash),
                    )
                    .await;
                if response == "uncertain" {
                    f.src.metadata(1, false).await;
                } else if response != "exact" {
                    f.src.metadata(2, true).await;
                }
                f.dst.check(1, "binary-revision").await;
            });
            let item = receipts.pop().expect("receipt retained before Trash");
            assert!(receipts.is_empty());
            assert_eq!(item.source_path, PathBuf::from(f.src.path()));
            let receipt = item.drive_transfer_move.unwrap();
            let result = if matches!(response, "mismatched" | "uncertain") {
                assert!(result.is_err());
                if response == "uncertain" {
                    let ((retry, receipts), ()) = tokio::join!(
                        f.run(ConflictResolution::Fail, Some(receipt.clone())),
                        async {
                            f.dst.check(1, "binary-revision").await;
                            // No PATCH while the old request may still take effect.
                            f.src.metadata(1, false).await;
                            f.dst.check(1, "binary-revision").await;
                        }
                    );
                    assert!(retry.is_err());
                    assert!(receipts.is_empty());
                }
                let ((retry, receipts), ()) = tokio::join!(
                    f.run(ConflictResolution::Fail, Some(receipt.clone())),
                    async {
                        f.dst.check(1, "binary-revision").await;
                        f.src.metadata(2, true).await;
                        f.dst.check(1, "binary-revision").await;
                    }
                );
                assert!(receipts.is_empty());
                retry
            } else {
                result
            };
            assert_eq!(
                result.unwrap().installed_path.as_deref(),
                Some(f.dst.path().as_str())
            );

            let (undo, ()) = tokio::join!(f.replay(&receipt, true), async {
                f.src.restore(2).await;
                f.src.check(3, "binary-revision").await;
                f.dst.metadata(1, false).await;
                f.dst.patch(true, None).await;
                f.dst.metadata(2, true).await;
                f.src.check(3, "binary-revision").await;
            });
            undo.unwrap();

            // An occupied restore name must not trash the source or touch the occupant.
            let (conflict, ()) = tokio::join!(f.replay(&receipt, false), async {
                f.dst.metadata(2, true).await;
                f.dst.folder(f.dst.folder).await;
                let mut occupant = f.dst.file(1, false);
                occupant["id"] = json!("other-file");
                f.dst.listing(&[occupant]).await;
            });
            assert!(conflict.is_err());
            let (redo, ()) = tokio::join!(f.replay(&receipt, false), async {
                f.dst.restore(2).await;
                f.dst.check(3, "binary-revision").await;
                f.src.metadata(3, false).await;
                f.src.patch(true, Some(f.src.file(4, true))).await;
                f.dst.check(3, "binary-revision").await;
            });
            redo.unwrap();
            f.no_more_requests().await;
        })
        .await;
    }
}

#[tokio::test]
async fn new_cross_drive_move_refuses_without_copy_or_trash_but_can_skip() {
    bounded_download(async {
        let f = Pair::new().await;
        let unsupported = &f
            .runtime
            .backend_error_guidance()
            .drive_source_move_unsupported;
        for policy in [ConflictResolution::Fail, ConflictResolution::Overwrite] {
            let (result, receipts) = f.run(policy, None).await;
            assert_eq!(result.unwrap_err().message(), unsupported);
            assert!(receipts.is_empty());
        }
        f.no_more_requests().await;

        for occupied in [false, true] {
            // Each destination lookup starts with an empty path cache.
            let f = Pair::new().await;
            let files = if occupied {
                vec![f.dst.file(1, false)]
            } else {
                vec![]
            };
            let ((result, receipts), ()) =
                tokio::join!(f.run(ConflictResolution::Skip, None), async {
                    f.dst.listing(&files).await;
                    if occupied {
                        f.dst.metadata(1, false).await;
                    }
                });
            if occupied {
                assert!(!result.unwrap().applied);
            } else {
                assert_eq!(result.unwrap_err().message(), unsupported);
            }
            assert!(receipts.is_empty());
            f.no_more_requests().await;
        }
    })
    .await;
}

#[tokio::test]
async fn legacy_cross_drive_move_does_not_guess_a_destination_id() {
    bounded_download(async {
        let f = Pair::new().await;
        let mut wrong_upload = f.dst.file(1, false);
        wrong_upload["parents"] = json!([f.src.folder]);
        let ((result, receipts), ()) = tokio::join!(f.seed_move(), f.serve_upload(wrong_upload));
        assert!(result.is_err());
        assert!(receipts.is_empty());
        let ((result, receipts), ()) = tokio::join!(f.seed_move(), async {
            f.serve_upload(f.dst.file(1, false)).await;
            f.src.media(DRIVE_PAYLOAD).await;
            let mut corrupted = DRIVE_PAYLOAD.to_vec();
            corrupted[0] ^= 1;
            f.dst.media(&corrupted).await;
        });
        assert!(result.is_err());
        assert!(receipts.is_empty());
        f.no_more_requests().await;
    })
    .await;
}

#[tokio::test]
async fn cross_drive_move_refuses_stale_source_or_restores_it_if_destination_changes() {
    for stale_source in [true, false] {
        bounded_download(async {
            let f = Pair::new().await;
            let ((result, receipts), ()) = tokio::join!(f.seed_move(), async {
                f.serve_copy().await;
                if stale_source {
                    let mut source = f.src.file(2, false);
                    source["headRevisionId"] = json!("changed-source-revision");
                    f.src.get(&f.src.route(), source).await;
                    f.dst.check(1, "binary-revision").await;
                } else {
                    f.src.metadata(1, false).await;
                    f.src.patch(true, Some(f.src.file(2, true))).await;
                    // Even identical bytes don't authorize continuing after a new head revision.
                    f.dst.check(2, "changed-destination-revision").await;
                    f.src.restore(2).await;
                }
            });
            assert!(result.is_err());
            assert_eq!(receipts.len(), 1);
            f.no_more_requests().await;
        })
        .await;
    }
}

#[tokio::test]
async fn cross_drive_move_rejects_non_binary_sources() {
    bounded_download(async {
        let f = Pair::new().await;
        for kind in ["folder", "shortcut", "document"] {
            let mut file = f.src.file(1, false);
            file["mimeType"] = json!(format!("application/vnd.google-apps.{kind}"));
            let ((result, receipts), ()) = tokio::join!(f.seed_move(), async {
                f.src.get(&f.src.route(), file).await
            });
            assert!(result.is_err());
            assert!(receipts.is_empty());
        }
        f.no_more_requests().await;
    })
    .await;
}
