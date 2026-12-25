//! Exact-ID receipts for cross-backend Drive Moves. No transition uses permanent deletion.
use super::drive_local_move::DriveLocalMove;
use super::transfer_driver::TransferExecutionContext;
use super::*;
use crate::undo::UndoItem;
use iris_backends::google_drive::{DriveMoveSource, GoogleDriveAdapter};
use iris_transfer::{executor::client_relay_copy_from_handle, verify::read_sha256};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DriveTransferMove {
    Local(DriveLocalMove),
    BetweenDrives(DriveToDriveMove),
}

#[derive(Clone, Debug)]
pub(crate) struct DriveToDriveMove(Arc<Change>);
impl PartialEq for DriveToDriveMove {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for DriveToDriveMove {}

#[derive(Debug)]
struct Change {
    source_backend: BackendId,
    destination_backend: BackendId,
    installed_path: String,
    bytes: u64,
    hash: [u8; 32],
    replay: tokio::sync::Mutex<Replay>,
}

#[derive(Debug)]
struct Replay {
    source: DriveMoveSource,
    destination: DriveMoveSource,
    initial_pending: bool,
}

pub(super) fn drive_adapter(adapter: &dyn BackendAdapter) -> Result<&GoogleDriveAdapter, String> {
    (adapter as &dyn std::any::Any)
        .downcast_ref::<GoogleDriveAdapter>()
        .ok_or_else(|| "Google Drive Move backend is unavailable".into())
}

impl TransferExecutionContext<'_> {
    pub(super) fn record_drive_transfer_move(
        &self,
        source: PathBuf,
        destination: PathBuf,
        receipt: DriveTransferMove,
    ) {
        let mut item = UndoItem::installed(source, destination, None);
        item.drive_transfer_move = Some(receipt);
        self.overwrites
            .lock()
            .expect("Drive transfer receipts")
            .push(item);
    }
}

impl AppRuntime {
    pub(super) fn drive_move_backend(
        &self,
        backend: &BackendId,
    ) -> Result<Arc<dyn BackendAdapter>, String> {
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(backend)
            .ok_or_else(|| "Google Drive Move backend is disconnected".into())
    }

    pub(super) async fn transfer_file_between_drives(
        &self,
        context: &TransferExecutionContext<'_>,
        source: &ObjectRef,
        requested: &Path,
        (src, dst): (&GoogleDriveAdapter, &GoogleDriveAdapter),
        policy: ConflictResolution,
    ) -> Result<TransferItemOutcome, String> {
        let guidance = context.guidance;
        let control = context.control;
        let backend_error = |error| guidance.format_backend(error);
        let source_receipt = src
            .capture_move_source(source)
            .await
            .map_err(backend_error)?;
        let parent_path = requested
            .parent()
            .ok_or("Google Drive Move requires a destination parent")?;
        let component = requested
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Google Drive Move requires a destination name")?;
        let mut parent = self
            .resolve_remote_directory_path(&parent_path.to_string_lossy(), guidance, true)
            .await?;
        if parent.key.backend_id == source.key.backend_id {
            return Err("Cross-Drive Move requires two distinct backend IDs".into());
        }
        let (_, relative_parent) = self
            .parse_virtual_display_path(&parent.display_path)
            .ok_or("Google Drive Move requires an exact destination folder")?;
        parent.display_path = relative_parent;
        let pending = match dst
            .prepare_move_destination(&parent, component, policy.clone())
            .await
        {
            Ok(pending) => pending,
            Err(BackendError::Conflict { .. }) if matches!(policy, ConflictResolution::Skip) => {
                return Ok(TransferItemOutcome {
                    bytes_completed: 0,
                    applied: false,
                    installed_path: None,
                    undoable: false,
                    exact_move: None,
                    copy_undo_guard: None,
                });
            }
            Err(error) => return Err(backend_error(error)),
        };
        let installed_path =
            self.absolute_display_path(&pending.key.backend_id, &pending.display_path);
        wait_if_paused_or_canceled(control).await?;
        let media = src.read_move_file(source).await.map_err(backend_error)?;
        context.evidence.may_have_written();
        let result = client_relay_copy_from_handle(
            media,
            None,
            dst,
            &pending,
            context.progress_tx,
            ConflictResolution::Fail,
            Some(control),
        )
        .await
        .map_err(|error| relay_transfer_error(error, guidance))?;
        let created = result
            .destination
            .filter(|object| {
                object.key.stable_id != source.key.stable_id
                    && object.key.stable_id != pending.key.stable_id
            })
            .ok_or("Google Drive Move upload did not return a distinct exact file ID")?;
        context.evidence.applied(Some(installed_path.clone()));
        let hash = verify_before_move_delete(control, async {
            let hash = hash_file(src, source, guidance).await?;
            if hash != hash_file(dst, &created, guidance).await? {
                return Err("Google Drive Move copy failed SHA-256 verification".into());
            }
            Ok(hash)
        })
        .await?;
        let destination_receipt = dst
            .capture_move_source(&created)
            .await
            .map_err(backend_error)?;
        let change = DriveToDriveMove(Arc::new(Change {
            source_backend: source.key.backend_id.clone(),
            destination_backend: created.key.backend_id,
            installed_path: installed_path.clone(),
            bytes: result.bytes_transferred,
            hash,
            replay: tokio::sync::Mutex::new(Replay {
                source: source_receipt,
                destination: destination_receipt,
                initial_pending: true,
            }),
        }));
        // Keep the exact pair for Retry and Undo even if the Trash reply is lost.
        context.record_drive_transfer_move(
            self.absolute_display_path(&source.key.backend_id, &source.display_path)
                .into(),
            installed_path.into(),
            DriveTransferMove::BetweenDrives(change.clone()),
        );
        self.finish_cross_drive_move(context, &change.0).await
    }

    pub(super) async fn resume_drive_transfer_move(
        &self,
        context: &TransferExecutionContext<'_>,
        receipt: &DriveTransferMove,
    ) -> Result<TransferItemOutcome, String> {
        match receipt {
            DriveTransferMove::Local(receipt) => {
                self.resume_drive_file_to_local(context, receipt).await
            }
            DriveTransferMove::BetweenDrives(receipt) => {
                self.finish_cross_drive_move(context, &receipt.0).await
            }
        }
    }

    async fn finish_cross_drive_move(
        &self,
        context: &TransferExecutionContext<'_>,
        change: &Change,
    ) -> Result<TransferItemOutcome, String> {
        let source = self.drive_move_backend(&change.source_backend)?;
        let destination = self.drive_move_backend(&change.destination_backend)?;
        let mut replay = change.replay.lock().await;
        if !replay.initial_pending {
            return Err("Google Drive Move was already completed or replayed through Undo".into());
        }
        let installed_path = Some(change.installed_path.clone());
        context.evidence.applied(installed_path.clone());
        wait_if_paused_or_canceled(context.control).await?;
        let Replay {
            source: source_receipt,
            destination: destination_receipt,
            ..
        } = &mut *replay;
        let src = (drive_adapter(source.as_ref())?, source_receipt);
        let dst = (drive_adapter(destination.as_ref())?, destination_receipt);
        trash_preserving(
            src,
            dst,
            change.hash,
            context.guidance,
            Some(context.control),
        )
        .await?;
        replay.initial_pending = false;
        Ok(TransferItemOutcome {
            bytes_completed: change.bytes,
            applied: true,
            installed_path,
            undoable: false,
            exact_move: None,
            copy_undo_guard: None,
        })
    }

    pub(crate) async fn replay_drive_transfer_move(
        &self,
        receipt: &DriveTransferMove,
        undo: bool,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let receipt = match receipt {
            DriveTransferMove::Local(local) => {
                return self.replay_drive_local_move(local, undo, guidance).await
            }
            DriveTransferMove::BetweenDrives(receipt) => receipt,
        };
        let change = &receipt.0;
        let source = self.drive_move_backend(&change.source_backend)?;
        let destination = self.drive_move_backend(&change.destination_backend)?;
        let mut replay = change.replay.lock().await;
        if !undo && replay.initial_pending {
            return Err("Google Drive Move has not been undone".into());
        }
        // Replay owns any subsequent recovery, including a restore with an uncertain reply.
        replay.initial_pending = false;
        let Replay {
            source: source_receipt,
            destination: destination_receipt,
            ..
        } = &mut *replay;
        let src = (drive_adapter(source.as_ref())?, source_receipt);
        let dst = (drive_adapter(destination.as_ref())?, destination_receipt);
        let (removed, kept) = if undo { (dst, src) } else { (src, dst) };
        kept.0
            .set_cross_drive_move_trashed(kept.1, false)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        trash_preserving(removed, kept, change.hash, guidance, None).await
    }
}

type Endpoint<'a> = (&'a GoogleDriveAdapter, &'a mut DriveMoveSource);

async fn hash_file(
    drive: &GoogleDriveAdapter,
    object: &ObjectRef,
    guidance: &BackendErrorGuidance,
) -> Result<[u8; 32], String> {
    let mut media = drive
        .read_move_file(object)
        .await
        .map_err(|error| guidance.format_backend(error))?;
    read_sha256(&mut media.stream)
        .await
        .map_err(|error| error.to_string())
}

async fn check_kept(
    (drive, receipt): Endpoint<'_>,
    hash: [u8; 32],
    guidance: &BackendErrorGuidance,
) -> Result<(), String> {
    if hash_file(drive, receipt.object(), guidance).await? != hash {
        return Err("Google Drive Move file content changed".into());
    }
    drive
        .check_active_move_source(receipt)
        .await
        .map_err(|error| guidance.format_backend(error))
}

async fn trash_preserving(
    (remove_drive, remove): Endpoint<'_>,
    (keep_drive, keep): Endpoint<'_>,
    hash: [u8; 32],
    guidance: &BackendErrorGuidance,
    control: Option<&TransferControl>,
) -> Result<(), String> {
    let check = check_kept((keep_drive, keep), hash, guidance);
    let before = match control {
        Some(control) => verify_before_move_delete(control, check).await,
        None => check.await,
    };
    let conflict = match before {
        Ok(()) => {
            let trash = remove_drive
                .set_cross_drive_move_trashed(remove, true)
                .await;
            match check_kept((keep_drive, keep), hash, guidance).await {
                Ok(()) => return trash.map_err(|error| guidance.format_backend(error)),
                Err(conflict) => conflict,
            }
        }
        Err(conflict) if conflict != "transfer canceled" && remove.may_need_restore() => conflict,
        Err(conflict) => return Err(conflict),
    };
    // The kept copy changed, possibly while our Trash request was in flight. Reconcile that
    // exact request before compensating; never untrash a different ID or repeat an uncertain PATCH.
    let restore = remove_drive
        .set_cross_drive_move_trashed(remove, false)
        .await;
    Err(match restore {
        Ok(()) => format!("{conflict}; Google Drive file restored"),
        Err(error) => format!(
            "{conflict}; Google Drive restore not confirmed: {}",
            guidance.format_backend(error)
        ),
    })
}
