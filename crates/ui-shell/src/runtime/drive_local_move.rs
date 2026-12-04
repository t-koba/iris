//! Copy, verify, then reversible exact-ID Drive Trash; never a path-based Move.
use super::transfer_driver::TransferExecutionContext;
use super::transfer_verify::verify_object_copy;
use super::*;
use crate::undo::UndoItem;
use crate::update::undo_ops::{
    restore_trash_receipts, trash_paths_for_undo, trash_receipts_for_undo,
};
use iris_backends::common::rename_no_replace;
use iris_backends::google_drive::{DriveMoveSource, GoogleDriveAdapter};
use iris_backends::localfs::stable_id::get_stable_id_from_metadata;
use iris_platform_integration::trash::TrashReceipt;
use iris_transfer::executor::client_relay_copy_from_handle;
use iris_transfer::verify::read_sha256;

#[derive(Clone, Debug)]
pub(crate) struct DriveLocalMove(Arc<Change>);
impl PartialEq for DriveLocalMove {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for DriveLocalMove {}

#[derive(Debug)]
struct Change {
    backend: BackendId,
    destination: PathBuf,
    parent: StableId,
    stage: PathBuf,
    stage_id: StableId,
    id: StableId,
    hash: [u8; 32],
    // Pin the filesystem identity so a deleted destination cannot recycle its ID.
    _file: tokio::fs::File,
    state: tokio::sync::Mutex<Replay>,
}
impl Drop for Change {
    fn drop(&mut self) {
        // Never remove a file left here by failed/interrupted replay.
        if get_local_stable_id(&self.stage).is_ok_and(|id| id == self.stage_id) {
            let _ = std::fs::remove_dir(&self.stage);
        }
    }
}

#[derive(Debug)]
struct Replay {
    source: DriveMoveSource,
    local: Local,
    initial_pending: bool,
}
#[derive(Debug)]
enum Local {
    Installed,
    // A private same-filesystem path keeps path-only OS Trash operations
    // separate from conflicts at the public destination.
    Staged,
    Trashed(TrashReceipt),
}

fn adapter(adapter: &dyn BackendAdapter) -> Result<&GoogleDriveAdapter, String> {
    (adapter as &dyn std::any::Any)
        .downcast_ref::<GoogleDriveAdapter>()
        .ok_or_else(|| "Google Drive Move backend is unavailable".into())
}
fn fs_error(error: std::io::Error) -> String {
    error.to_string()
}

async fn absent(path: &Path) -> Result<bool, String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(fs_error(error)),
    }
}

async fn identity(path: &Path, directory: bool) -> Result<StableId, String> {
    let metadata = tokio::fs::symlink_metadata(path).await.map_err(fs_error)?;
    let kind = metadata.file_type();
    if (directory && !kind.is_dir()) || (!directory && !kind.is_file()) {
        return Err(format!(
            "Google Drive Move path changed type: {}",
            path.display()
        ));
    }
    get_stable_id_from_metadata(path, &metadata).map_err(|error| error.to_string())
}

fn changed(path: &Path) -> String {
    format!(
        "Google Drive Move destination identity changed: {}",
        path.display()
    )
}

async fn open_exact(
    path: &Path,
    id: &StableId,
) -> Result<(tokio::fs::File, std::fs::Metadata), String> {
    if identity(path, false).await? != *id {
        return Err(changed(path));
    }
    let file = tokio::fs::File::open(path).await.map_err(fs_error)?;
    let metadata = file.metadata().await.map_err(fs_error)?;
    #[cfg(windows)]
    let opened = {
        use std::os::windows::io::AsHandle;
        iris_backends::localfs::stable_id::get_stable_id_from_handle(file.as_handle())
    };
    #[cfg(not(windows))]
    let opened = get_stable_id_from_metadata(path, &metadata);
    if !metadata.is_file() || opened.map_err(|error| error.to_string())? != *id {
        return Err(changed(path));
    }
    Ok((file, metadata))
}

async fn hash_file(path: &Path, id: &StableId) -> Result<[u8; 32], String> {
    let (mut file, before) = open_exact(path, id).await?;
    let hash = read_sha256(&mut file).await.map_err(fs_error)?;
    let after = file.metadata().await.map_err(fs_error)?;
    if identity(path, false).await? != *id
        || before.len() != after.len()
        || before.modified().map_err(fs_error)? != after.modified().map_err(fs_error)?
    {
        return Err(changed(path));
    }
    Ok(hash)
}

async fn canonical_parent(path: &Path) -> Result<PathBuf, String> {
    let canonical = tokio::fs::canonicalize(path).await.map_err(fs_error)?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut parts = canonical.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err("Google Drive Move requires a local disk".into());
        };
        let Prefix::VerbatimDisk(letter) = prefix.kind() else {
            return Err("Google Drive Move requires a local disk".into());
        };
        let _root = parts.next();
        let dos = PathBuf::from(format!("{}:\\", char::from(letter))).join(parts.as_path());
        if tokio::fs::canonicalize(&dos).await.map_err(fs_error)? != canonical {
            return Err("Google Drive Move destination path cannot be routed exactly".into());
        }
        Ok(dos)
    }
    #[cfg(not(windows))]
    Ok(canonical)
}

impl AppRuntime {
    fn require_drive_move_local(&self, path: &Path) -> Result<ResolvedBackend, String> {
        let resolved = self.resolve_backend(path);
        if resolved.kind != VolumeKind::Local
            || self.is_virtual_display_path(path.to_string_lossy().as_ref())
            || !(resolved.adapter.as_ref() as &dyn std::any::Any).is::<LocalFsAdapter>()
        {
            return Err(
                "Cross-backend Google Drive Move requires a local filesystem destination".into(),
            );
        }
        Ok(resolved)
    }

    pub(super) async fn transfer_drive_file_to_local(
        &self,
        context: &TransferExecutionContext<'_>,
        source: &ObjectRef,
        resolved: &ResolvedBackend,
        requested: &Path,
        resolution: ConflictResolution,
    ) -> Result<TransferItemOutcome, String> {
        let guidance = context.guidance;
        let control = context.control;
        self.require_drive_move_local(requested)?;
        let parent = canonical_parent(
            requested
                .parent()
                .ok_or("Google Drive Move needs a destination parent")?,
        )
        .await?;
        let name = requested
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Google Drive Move needs a round-trippable destination name")?;
        #[cfg(windows)]
        if iris_path_service::file_name_problem(name).is_some() {
            return Err("Google Drive Move destination is not a regular Windows filename".into());
        }
        let target = parent.join(name);
        let dst = self.require_drive_move_local(&target)?;
        ensure_local_volume(&parent).await?;
        let parent_id = identity(&parent, true).await?;
        if matches!(resolution, ConflictResolution::Skip) && !absent(&target).await? {
            return Ok(TransferItemOutcome {
                bytes_completed: 0,
                applied: false,
                installed_path: None,
                undoable: false,
                exact_move: None,
            });
        }
        let destination = self
            .resolve_destination_path_async(&target, &resolution, guidance)
            .await?;
        if !absent(&destination).await? {
            return Err("Google Drive Move will not replace an existing local entry".into());
        }
        let src_backend = resolved.adapter.as_ref();
        let src = self.source_object_ref(source, resolved)?;
        let drive = adapter(src_backend)?;
        let source_receipt = drive
            .capture_move_source(&src)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".iris-drive-move-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let stage = builder.tempdir_in(&parent).map_err(fs_error)?;
        let stage_id = identity(stage.path(), true).await?;
        let staged_path = stage.path().join("file");
        let staging_ref = self.object_ref_for_path(&staged_path, &dst)?;
        wait_if_paused_or_canceled(control).await?;
        let media = src_backend
            .read(&src, None)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        let result = client_relay_copy_from_handle(
            media,
            None,
            dst.adapter.as_ref(),
            &staging_ref,
            context.progress_tx,
            ConflictResolution::Fail,
            Some(control),
        )
        .await
        .map_err(|error| guidance.format_backend(error))?;
        let installed = self.object_ref_for_path(&staged_path, &dst)?;
        let (file, _) = open_exact(&staged_path, &installed.key.stable_id).await?;
        let hash = verify_before_move_delete(
            control,
            verify_object_copy(src_backend, &src, dst.adapter.as_ref(), &installed, true),
        )
        .await?
        .ok_or("Google Drive Move requires a verified SHA-256 digest")?;
        wait_if_paused_or_canceled(control).await?;
        if identity(&parent, true).await? != parent_id
            || identity(stage.path(), true).await? != stage_id
        {
            return Err("Google Drive Move destination parent changed".into());
        }
        context.evidence.may_have_written();
        rename_no_replace(&staged_path, &destination).map_err(fs_error)?;
        context
            .evidence
            .applied(Some(destination.to_string_lossy().into_owned()));
        let receipt = DriveLocalMove(Arc::new(Change {
            backend: src.key.backend_id,
            destination: destination.clone(),
            parent: parent_id,
            stage: stage.keep(),
            stage_id,
            id: installed.key.stable_id,
            hash,
            _file: file,
            state: tokio::sync::Mutex::new(Replay {
                source: source_receipt,
                local: Local::Installed,
                initial_pending: true,
            }),
        }));
        // Record even on ambiguous Trash or a late job Cancel; never persist a path-based Undo.
        let mut item = UndoItem::installed(PathBuf::from(&source.display_path), destination, None);
        item.drive_local_move = Some(receipt.clone());
        context
            .overwrites
            .lock()
            .expect("Drive transfer receipts")
            .push(item);
        receipt
            .0
            .finish_initial(context, drive, result.bytes_transferred)
            .await
    }

    pub(super) async fn resume_drive_file_to_local(
        &self,
        context: &TransferExecutionContext<'_>,
        receipt: &DriveLocalMove,
    ) -> Result<TransferItemOutcome, String> {
        let change = &receipt.0;
        self.require_drive_move_local(&change.destination)?;
        let registered = self.drive_move_backend(&change.backend)?;
        change
            .finish_initial(context, adapter(registered.as_ref())?, 0)
            .await
    }

    fn drive_move_backend(&self, backend: &BackendId) -> Result<Arc<dyn BackendAdapter>, String> {
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(backend)
            .ok_or_else(|| "Google Drive Move source backend is disconnected".into())
    }

    pub(crate) async fn replay_drive_local_move(
        &self,
        receipt: &DriveLocalMove,
        undo: bool,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        self.replay_drive_local_move_with_trash(
            receipt,
            undo,
            guidance,
            trash_staged_file,
            async |receipt| restore_trash_receipts(vec![receipt]).await,
        )
        .await
    }

    pub(super) async fn replay_drive_local_move_with_trash(
        &self,
        receipt: &DriveLocalMove,
        undo: bool,
        guidance: &BackendErrorGuidance,
        trash: impl AsyncFnOnce(PathBuf) -> Result<TrashReceipt, String>,
        restore: impl AsyncFnOnce(TrashReceipt) -> Result<(), String>,
    ) -> Result<(), String> {
        let change = &receipt.0;
        self.require_drive_move_local(&change.destination)?;
        let registered = self.drive_move_backend(&change.backend)?;
        let drive = adapter(registered.as_ref())?;
        let mut state = change.state.lock().await;
        change.check_parent().await?;
        if undo {
            change.undo(drive, &mut state, guidance, trash).await
        } else {
            change.redo(drive, &mut state, guidance, restore).await
        }
    }
}

async fn trash_staged_file(staged: PathBuf) -> Result<TrashReceipt, String> {
    let items = trash_paths_for_undo(vec![staged.clone()])
        .await
        .map_err(|error| {
            format!(
                "Google Drive source restored; cannot confirm local Trash for {}: {error}",
                staged.display()
            )
        })?;
    let [receipt] = trash_receipts_for_undo(&items)
        .try_into()
        .map_err(|_| "Missing local Trash receipt")?;
    Ok(receipt)
}

async fn ensure_local_volume(parent: &Path) -> Result<(), String> {
    let parent = parent.to_owned();
    if !tokio::task::spawn_blocking(move || {
        iris_platform_integration::mount::is_local_filesystem(&parent)
    })
    .await
    .map_err(|e| e.to_string())?
    {
        return Err("Google Drive Move destination is not on a known local volume".into());
    }
    Ok(())
}

impl Change {
    async fn finish_initial(
        &self,
        context: &TransferExecutionContext<'_>,
        drive: &GoogleDriveAdapter,
        bytes_completed: u64,
    ) -> Result<TransferItemOutcome, String> {
        let mut state = self.state.lock().await;
        if !state.initial_pending {
            return Err("Google Drive Move was already completed or replayed through Undo".into());
        }
        let installed_path = Some(self.destination.to_string_lossy().into_owned());
        context.evidence.applied(installed_path.clone());
        wait_if_paused_or_canceled(context.control).await?;
        self.trash_drive(context.guidance, drive, &mut state.source)
            .await?;
        state.initial_pending = false;
        Ok(TransferItemOutcome {
            bytes_completed,
            applied: true,
            installed_path,
            undoable: false,
            exact_move: None,
        })
    }

    async fn check_parent(&self) -> Result<(), String> {
        if identity(self.destination.parent().expect("captured parent"), true).await? != self.parent
            || identity(&self.stage, true).await? != self.stage_id
        {
            return Err("Google Drive Move destination or staging parent changed".into());
        }
        Ok(())
    }
    async fn check_file(&self, path: &Path) -> Result<(), String> {
        self.check_parent().await?;
        if hash_file(path, &self.id).await? != self.hash {
            return Err(format!(
                "Google Drive Move destination content changed: {}",
                path.display()
            ));
        }
        Ok(())
    }
    async fn check_vacant(&self) -> Result<(), String> {
        if !absent(&self.destination).await? {
            return Err(format!(
                "Google Drive Move destination is occupied: {}",
                self.destination.display()
            ));
        }
        Ok(())
    }
    async fn trash_drive(
        &self,
        guidance: &BackendErrorGuidance,
        drive: &GoogleDriveAdapter,
        source: &mut DriveMoveSource,
    ) -> Result<(), String> {
        self.check_file(&self.destination).await?;
        let trash = drive.set_move_source_trashed(source, true).await;
        if let Err(conflict) = self.check_file(&self.destination).await {
            let restore = drive.set_move_source_trashed(source, false).await;
            return Err(match restore {
                Ok(()) => format!("{conflict}; Google Drive source restored"),
                Err(error) => format!(
                    "{conflict}; Google Drive restore not confirmed: {}",
                    guidance.format_backend(error)
                ),
            });
        }
        trash.map_err(|error| guidance.format_backend(error))
    }

    async fn undo(
        &self,
        drive: &GoogleDriveAdapter,
        state: &mut Replay,
        guidance: &BackendErrorGuidance,
        trash: impl AsyncFnOnce(PathBuf) -> Result<TrashReceipt, String>,
    ) -> Result<(), String> {
        let staged = self.stage.join("file");
        match state.local {
            Local::Installed => self.check_file(&self.destination).await?,
            Local::Staged => {
                self.check_vacant().await?;
                self.check_file(&staged).await?;
            }
            Local::Trashed(_) => self.check_vacant().await?,
        }
        drive
            .set_move_source_trashed(&mut state.source, false)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        state.initial_pending = false;
        if matches!(state.local, Local::Trashed(_)) {
            return Ok(());
        }
        if matches!(state.local, Local::Installed) {
            self.check_file(&self.destination).await?;
            rename_no_replace(&self.destination, &staged).map_err(fs_error)?;
            state.local = Local::Staged;
            if let Err(conflict) = self.check_file(&staged).await {
                // An external replacement won the race with the rename; don't Trash it.
                return Err(match rename_no_replace(&staged, &self.destination) {
                    Ok(()) => {
                        state.local = Local::Installed;
                        conflict
                    }
                    Err(error) => format!(
                        "{conflict}; entry preserved at {}: {error}",
                        staged.display()
                    ),
                });
            }
        }
        self.check_vacant().await?;
        let receipt = trash(staged).await?;
        state.local = Local::Trashed(receipt);
        Ok(())
    }

    async fn redo(
        &self,
        drive: &GoogleDriveAdapter,
        state: &mut Replay,
        guidance: &BackendErrorGuidance,
        restore: impl AsyncFnOnce(TrashReceipt) -> Result<(), String>,
    ) -> Result<(), String> {
        state
            .source
            .check_revision_valid()
            .map_err(|error| guidance.format_backend(error))?;
        let staged = self.stage.join("file");
        if !matches!(state.local, Local::Installed) {
            self.check_vacant().await?;
            // Validate the exact still-active source before moving anything back
            // from local Trash. The final Drive transition checks it again.
            drive
                .set_move_source_trashed(&mut state.source, false)
                .await
                .map_err(|error| guidance.format_backend(error))?;
            state
                .source
                .check_revision_valid()
                .map_err(|error| guidance.format_backend(error))?;
            if let Local::Trashed(receipt) = &state.local {
                if absent(&staged).await? {
                    // macOS receipts are path-based: reject a reused Trash slot
                    // before asking the OS to move the entry out of Trash.
                    if let Some(path) = &receipt.trashed_path {
                        self.check_file(path).await?;
                    }
                    let result = restore(receipt.clone()).await;
                    if result.is_err() {
                        self.check_file(&staged).await.or(result)?;
                    }
                }
                // Keep the exact Trash receipt until the restored file is proved. A
                // conflicting staging entry must not turn a retry into a path guess.
                self.check_file(&staged).await?;
                state.local = Local::Staged;
            }
            if matches!(state.local, Local::Staged) {
                self.check_file(&staged).await?;
            }
            rename_no_replace(&staged, &self.destination).map_err(fs_error)?;
            state.local = Local::Installed;
        }
        self.trash_drive(guidance, drive, &mut state.source).await
    }
}
