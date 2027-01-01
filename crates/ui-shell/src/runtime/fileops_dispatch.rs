use super::drive_transfer_move::drive_adapter;
use super::*;
use crate::undo::InstallReceipt;
use iris_backends::google_drive::GoogleDriveAdapter;
use iris_backends::localfs::adapter::metadata_result;
use iris_backends::localfs::stable_id::get_stable_id_from_metadata;
use iris_core_domain::types::list::ListEntry;
use tokio::io::AsyncWriteExt;

pub(super) fn drive_directory_transfer_error(
    guidance: &BackendErrorGuidance,
    error: BackendError,
) -> String {
    match error {
        BackendError::Unsupported {
            operation: GoogleDriveAdapter::DIRECTORY_CONTAINMENT_OPERATION,
        } => {
            format!(
                "Cannot {}",
                GoogleDriveAdapter::DIRECTORY_CONTAINMENT_OPERATION
            )
        }
        error => guidance.format_backend(error),
    }
}

#[derive(Clone, Debug)]
pub enum CreatedFolder {
    Path(PathBuf),
    Drive(ObjectRef),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeleteModes {
    pub can_trash: bool,
    pub can_permanently_delete: bool,
}

impl ResolvedBackend {
    pub(super) fn transfer_destination_path(
        &self,
        directory: &Path,
        name: &str,
    ) -> Result<PathBuf, String> {
        let component = self.adapter.encode_path_component(name);
        // Drive virtual components are not native paths (e.g. a colon is just data).
        if is_google_drive_backend_id(&self.backend_id) {
            return Ok(PathBuf::from(join_display_path(
                &directory.to_string_lossy(),
                &component,
            )));
        }
        if Path::new(&component).file_name() != Some(std::ffi::OsStr::new(&component)) {
            return Err(format!(
                "Name cannot be used as a destination component: {name:?}"
            ));
        }
        Ok(directory.join(component))
    }
}

async fn await_directory_io<T>(
    control: Option<&TransferControl>,
    future: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    let Some(control) = control else {
        return Ok(future.await);
    };
    let cancel = control.cancel_token();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("transfer canceled".into()),
        result = future => Ok(result),
    }
}

impl AppRuntime {
    pub(crate) fn transfer_destination_for_source(
        &self,
        directory: &Path,
        source: &ObjectRef,
    ) -> Result<PathBuf, String> {
        let resolved = self.resolve_backend(directory);
        let drive_source = is_google_drive_backend_id(&source.key.backend_id);
        let component = Path::new(&source.display_path)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                format!(
                    "Transfer source has no valid final component: {}",
                    source.display_path
                )
            })?;
        if drive_source && !is_google_drive_backend_id(&resolved.backend_id) {
            // Keep the listed safe basename when downloading to a native path.
            return resolved.transfer_destination_path(directory, component);
        }
        let source_name = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&source.key.backend_id)
            .map(|adapter| adapter.decode_path_component(component));
        let name = match source_name {
            Some(name) => name.map_err(|error| error.to_string())?,
            None if drive_source => return Err("Google Drive source is no longer connected".into()),
            None => component.to_owned(),
        };
        resolved.transfer_destination_path(directory, &name)
    }

    pub async fn open_object(&self, object: &ObjectRef) -> Result<(), String> {
        let local_path = self.materialize_object_for_open(object).await?;
        default_app::open_with_default_app(&local_path).map_err(|error| error.to_string())
    }

    pub(crate) fn create_folder_name_error(
        &self,
        directory_path: &str,
        name: &str,
    ) -> Option<String> {
        let allow_slash = self
            .parse_virtual_display_path(directory_path)
            .is_some_and(|(id, _)| {
                is_google_drive_backend_id(&id)
                    && self.resolve_backend(Path::new(directory_path)).backend_id == id
            });
        crate::format::folder_name_error(name, allow_slash)
    }

    pub(crate) async fn create_folder(
        &self,
        directory_path: &str,
        name: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<CreatedFolder, String> {
        let parent_path = Path::new(directory_path);
        let resolved = self.resolve_backend(parent_path);
        let virtual_backend = self
            .parse_virtual_display_path(directory_path)
            .map(|(id, _)| id);
        let allow_slash = virtual_backend.as_ref() == Some(&resolved.backend_id)
            && is_google_drive_backend_id(&resolved.backend_id);
        if let Some(error) = crate::format::folder_name_error(name, allow_slash) {
            return Err(error);
        }
        let virtual_path = virtual_backend.is_some();
        if virtual_path && virtual_backend.as_ref() != Some(&resolved.backend_id) {
            return Err("Folder backend is no longer connected".into());
        }
        if resolved.kind == VolumeKind::Local && !virtual_path {
            let path = parent_path.join(name);
            tokio::fs::create_dir(&path)
                .await
                .map_err(|error| error.to_string())?;
            self.clear_negative_path(&resolved.backend_id, &path.to_string_lossy());
            self.clear_negative_path(&resolved.backend_id, directory_path);
            return Ok(CreatedFolder::Path(path));
        }

        let parent = self.object_ref_for_path(parent_path, &resolved)?;
        self.create_backend_folder(&resolved, &parent, directory_path, name, guidance)
            .await
    }

    async fn create_backend_folder(
        &self,
        resolved: &ResolvedBackend,
        parent: &ObjectRef,
        directory_path: &str,
        name: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<CreatedFolder, String> {
        let mut created = resolved
            .adapter
            .mkdir(parent, name)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        let virtual_path = self.is_virtual_display_path(directory_path);
        let path = if virtual_path {
            self.absolute_display_path(&resolved.backend_id, &created.display_path)
                .into()
        } else {
            resolved.root_path.join(&created.display_path)
        };
        self.clear_negative_path(&resolved.backend_id, &path.to_string_lossy());
        self.clear_negative_path(&resolved.backend_id, directory_path);
        if virtual_path && is_google_drive_backend_id(&resolved.backend_id) {
            self.remember_remote_destination_if_known(resolved, &created);
            let _ = self
                .catalog()
                .invalidate_snapshots(&resolved.backend_id.0, [parent.key.stable_id.0.as_str()]);
            created.display_path = path.to_string_lossy().into_owned();
            return Ok(CreatedFolder::Drive(created));
        }
        Ok(CreatedFolder::Path(path))
    }

    pub(crate) async fn recreate_drive_folder(
        &self,
        previous: &ObjectRef,
        guidance: &BackendErrorGuidance,
    ) -> Result<CreatedFolder, String> {
        let path = Path::new(&previous.display_path);
        let parent_path = path.parent().ok_or("Missing Drive folder parent path")?;
        let resolved = self.resolve_backend(parent_path);
        let component = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Missing Drive folder path component")?;
        if resolved.backend_id != previous.key.backend_id
            || !is_google_drive_backend_id(&resolved.backend_id)
        {
            return Err("Google Drive folder is no longer connected".into());
        }
        let parent = self.object_ref_for_path(parent_path, &resolved)?;
        if previous.parent_stable_id.as_ref() != Some(&parent.key.stable_id) {
            return Err("Google Drive folder parent has changed".into());
        }
        let name = resolved
            .adapter
            .decode_path_component(component)
            .map_err(|error| guidance.format_backend(error))?;
        if let Some(error) = crate::format::folder_name_error(&name, true) {
            return Err(error);
        }
        self.create_backend_folder(
            &resolved,
            &parent,
            &parent_path.to_string_lossy(),
            &name,
            guidance,
        )
        .await
    }

    pub(crate) async fn undo_created_drive_folder(
        &self,
        folder: &ObjectRef,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        if !is_google_drive_backend_id(&folder.key.backend_id) {
            return Err("Not a Google Drive folder".into());
        }
        if !self
            .list_directory_object(
                folder,
                true,
                Some(1),
                guidance,
                remote_paths::EmptyListingCache::Bypass,
            )
            .await?
            .is_empty()
        {
            return Err(format!("{} is not empty", folder.display_path));
        }
        // Iris's Drive Trash request is not conditional on this listing. A child
        // can arrive after it, so never turn an empty probe into a parent Trash.
        Err(format!(
            "{} was empty in the latest listing, but Iris cannot safely Trash it because the request is not conditional on that listing; the folder was preserved",
            folder.display_path
        ))
    }

    pub(crate) async fn rename_object(
        &self,
        target: &ObjectRef,
        new_name: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<Option<Box<ExactMove>>, String> {
        target
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let old_path = PathBuf::from(&target.display_path);
        let new_path = old_path
            .parent()
            .map(|parent| parent.join(new_name))
            .ok_or_else(|| format!("{} has no parent", target.display_path))?;
        let resolved = self.resolve_backend(&old_path);
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&target.display_path)
        {
            let (src, dst) = (old_path.clone(), new_path.clone());
            let renamed = tokio::task::spawn_blocking(move || {
                iris_backends::common::rename_no_replace(&src, &dst)
            })
            .await
            .map_err(|error| error.to_string())?;
            if let Err(error) = renamed {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "destination already exists: {}",
                        new_path.to_string_lossy()
                    ));
                }
                return Err(error.to_string());
            }
            self.rebind_local_display_path_prefix(
                &resolved.backend_id,
                &target.display_path,
                &new_path.to_string_lossy(),
            );
            return Ok(None);
        }

        if !resolved.adapter.capabilities().can_rename {
            return Err("this backend does not allow rename without verify support".to_string());
        }

        let src = self.source_object_ref(target, &resolved)?;
        let (dst, path_addressed) = match resolved
            .adapter
            .rename_destination(&src, new_name)
            .map_err(|error| guidance.format_backend(error))?
        {
            Some(dst) => (dst, true),
            None => (self.object_ref_for_display_path(&new_path, false)?, false),
        };
        if is_google_drive_backend_id(&resolved.backend_id) {
            return self
                .apply_exact_drive_move(
                    &resolved,
                    &src,
                    &dst,
                    ExactMoveOptions {
                        name: Some(new_name),
                        ..ExactMoveOptions::default()
                    },
                    guidance,
                )
                .await?
                .map(Some)
                .ok_or_else(|| "Google Drive name is unchanged".into());
        }
        resolved
            .adapter
            .move_object(
                &src,
                &dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            )
            .await
            .map_err(|error| guidance.format_backend(error))?;
        let new_display_path = new_path.to_string_lossy().to_string();
        if self.is_virtual_display_path(&target.display_path) {
            // Remote paths are backend-relative in src/dst; the source is an exact key.
            // Rebind only stable-ID-preserving moves with proven parent chains;
            // otherwise retire the exact old subtree and remember the new root only
            // when its parent chain is established. Never touch same-path siblings.
            if resolved.adapter.move_preserves_stable_ids()
                && !(path_addressed && src.key != dst.key)
            {
                self.reconcile_remote_mutation(&resolved, &src, Some(&dst), true);
            } else if path_addressed && src.key != dst.key {
                self.retire_remote_source_and_remember_destination(&resolved, &src, &dst);
            } else {
                self.reconcile_remote_mutation(&resolved, &src, Some(&dst), false);
                self.remember_remote_destination_if_known(&resolved, &dst);
            }
        } else if path_addressed && src.key != dst.key {
            self.purge_local_display_path_prefix(&resolved.backend_id, &target.display_path);
            self.purge_local_display_path_prefix(&resolved.backend_id, &new_display_path);
        } else {
            self.rebind_local_display_path_prefix(
                &resolved.backend_id,
                &target.display_path,
                &new_display_path,
            );
        }
        Ok(None)
    }

    pub(super) async fn apply_exact_drive_move(
        &self,
        resolved: &ResolvedBackend,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: ExactMoveOptions<'_>,
        guidance: &BackendErrorGuidance,
    ) -> Result<Option<Box<ExactMove>>, String> {
        let result = resolved.adapter.move_with_identity(src, dst, options).await;
        let Some(mut receipt) =
            result.map_err(|error| drive_directory_transfer_error(guidance, error))?
        else {
            return Ok(None);
        };
        self.reconcile_remote_mutation(
            resolved,
            &receipt.before.object,
            Some(&receipt.after.object),
            true,
        );
        for endpoint in [&mut receipt.before, &mut receipt.after] {
            endpoint.object.display_path =
                self.absolute_display_path(&resolved.backend_id, &endpoint.object.display_path);
        }
        Ok(Some(Box::new(receipt)))
    }

    pub(crate) async fn replay_exact_drive_move(
        &self,
        from: &MoveEndpoint,
        to: &MoveEndpoint,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let resolved = self.resolve_backend(Path::new(&from.object.display_path));
        if !is_google_drive_backend_id(&resolved.backend_id) || from.object.key != to.object.key {
            return Err("Google Drive move no longer has a connected, exact identity".into());
        }
        let src = self.source_object_ref(&from.object, &resolved)?;
        let dst = self.source_object_ref(&to.object, &resolved)?;
        self.apply_exact_drive_move(
            &resolved,
            &src,
            &dst,
            ExactMoveOptions {
                expected_name: Some(&from.name),
                name: Some(&to.name),
                on_conflict: ConflictResolution::Fail,
            },
            guidance,
        )
        .await?
        .ok_or("Google Drive move did not change the object")?;
        Ok(())
    }

    pub(crate) fn delete_modes(&self, targets: &[ObjectRef]) -> Result<DeleteModes, String> {
        let mut modes = DeleteModes::default();
        let mut checked_backends = HashSet::new();
        for target in targets {
            target
                .ensure_operable()
                .map_err(|error| error.to_string())?;
            let resolved = self.resolve_backend(Path::new(&target.display_path));
            self.source_object_ref(target, &resolved)?;
            if checked_backends.insert(resolved.backend_id.clone()) {
                let capabilities = resolved.adapter.capabilities();
                if checked_backends.len() == 1 {
                    modes.can_trash = capabilities.can_trash;
                    modes.can_permanently_delete = capabilities.can_permanently_delete;
                } else {
                    modes.can_trash &= capabilities.can_trash;
                    modes.can_permanently_delete &= capabilities.can_permanently_delete;
                }
            }
        }
        if !modes.can_trash && !modes.can_permanently_delete {
            return Err(crate::i18n::tr("delete-mode-unavailable"));
        }
        Ok(modes)
    }

    pub(crate) async fn delete_objects(
        &self,
        targets: &[ObjectRef],
        use_trash: bool,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        for target in targets {
            self.delete_object(target, use_trash, guidance).await?;
        }
        Ok(())
    }

    pub(crate) async fn conflict_metadata(
        &self,
        source: &ObjectRef,
        destination_path: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<Option<ConflictMetadata>, String> {
        let (destination, destination_ref) = match self
            .stat_path_with_listing(destination_path, guidance, true)
            .await?
        {
            Some(metadata) => metadata,
            None => return Ok(None),
        };
        let source_meta = self.stat_object(source, guidance).await?;
        // A directory entry's byte length is not the size of its contents.
        let file_size =
            |meta: &MetadataResult| meta.size.filter(|_| meta.is_type_known && !meta.is_dir);
        Ok(Some(ConflictMetadata {
            source: source.clone(),
            destination_path: destination_path.to_string(),
            drive_target: destination_ref
                .filter(|object| is_google_drive_backend_id(&object.key.backend_id)),
            source_size: file_size(&source_meta),
            destination_size: file_size(&destination),
            source_mtime: source_meta.mtime,
            destination_mtime: destination.mtime,
        }))
    }

    pub(super) async fn stat_path(
        &self,
        path: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<Option<MetadataResult>, String> {
        self.stat_path_with_listing(path, guidance, false)
            .await
            .map(|result| result.map(|(meta, _)| meta))
    }

    async fn stat_path_with_listing(
        &self,
        path: &str,
        guidance: &BackendErrorGuidance,
        refresh_transfer_parent: bool,
    ) -> Result<Option<(MetadataResult, Option<ObjectRef>)>, String> {
        let path = Path::new(path);
        let resolved = self.resolve_backend(path);
        let display_path = path.to_string_lossy();
        // A transfer decision needs a fresh lookup: another process may have
        // created the destination since a previous check (including before Pause).
        if !refresh_transfer_parent
            && self.negative_cache_contains(
                &resolved.backend_id,
                &display_path,
                NegativeCacheKind::MissingPath,
            )
        {
            return Ok(None);
        }
        if resolved.kind == VolumeKind::Local
            && !self.is_virtual_display_path(display_path.as_ref())
        {
            return match tokio::fs::metadata(path).await {
                Ok(metadata) => {
                    self.clear_negative_path(&resolved.backend_id, &display_path);
                    Ok(Some((
                        metadata_result(path, &metadata, MetadataLevel::L1),
                        None,
                    )))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.remember_negative_path(
                        &resolved.backend_id,
                        &display_path,
                        NegativeCacheKind::MissingPath,
                    );
                    Ok(None)
                }
                Err(error) => Err(error.to_string()),
            };
        }

        let object = match self.object_ref_for_path(path, &resolved) {
            Err(error) if refresh_transfer_parent => {
                let parent = path
                    .parent()
                    .filter(|p| self.parse_virtual_path(p).is_some())
                    .ok_or(error)?;
                self.ensure_transfer_destination_listing(&parent.to_string_lossy(), guidance)
                    .await?;
                self.object_ref_for_path(path, &resolved)?
            }
            result => result?,
        };
        if object.key.stable_id.0.starts_with("pending:") {
            self.remember_negative_path(
                &resolved.backend_id,
                &display_path,
                NegativeCacheKind::MissingPath,
            );
            return Ok(None);
        }
        match resolved.adapter.stat(&object).await {
            Ok(metadata) => {
                self.clear_negative_path(&resolved.backend_id, &display_path);
                Ok(Some((metadata, Some(object))))
            }
            Err(BackendError::NotFound { .. }) => {
                self.remember_negative_path(
                    &resolved.backend_id,
                    &display_path,
                    NegativeCacheKind::MissingPath,
                );
                Ok(None)
            }
            Err(error) => Err(guidance.format_backend(error)),
        }
    }

    pub(super) async fn delete_object(
        &self,
        object: &ObjectRef,
        use_trash: bool,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        let object_ref = self.source_object_ref(object, &resolved)?;
        let capabilities = resolved.adapter.capabilities();
        let mode = match use_trash {
            true if capabilities.can_trash => DeleteMode::Trash,
            false if capabilities.can_permanently_delete => DeleteMode::Permanent,
            _ => return Err(crate::i18n::tr("delete-mode-unavailable")),
        };
        // Trash the exact folder as one backend operation so its contents remain recoverable.
        if !use_trash
            && self.is_directory_object(object).await?
            && resolved.kind != VolumeKind::Local
        {
            let mut cursor = None;
            loop {
                let page = resolved
                    .adapter
                    .list_names(&object_ref, cursor.clone())
                    .await
                    .map_err(|error| guidance.format_backend(error))?;
                for child in page.entries {
                    let child = child.name();
                    let child_object = ObjectRef {
                        display_path: self.absolute_display_path(
                            &resolved.backend_id,
                            &child.object_ref.display_path,
                        ),
                        ..child.object_ref.clone()
                    };
                    Box::pin(self.delete_object(&child_object, false, guidance)).await?;
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        resolved
            .adapter
            .delete(&object_ref, mode)
            .await
            .map_err(|error| guidance.format_backend(error))?;
        if self.is_virtual_display_path(&object.display_path) {
            self.reconcile_remote_deletion(&resolved, &object_ref);
        } else {
            self.record_local_deletion(&resolved, &object.display_path);
        }
        Ok(())
    }

    fn record_local_deletion(&self, resolved: &ResolvedBackend, path: &str) {
        self.purge_local_display_path_prefix(&resolved.backend_id, path);
        self.remember_negative_path(&resolved.backend_id, path, NegativeCacheKind::MissingPath);
    }

    pub(crate) fn can_undo_local_copy(&self, path: &Path) -> bool {
        self.local_copy_trash_backend(path).is_some()
    }

    // SSH changes the byte stream, not the Unix mount's Trash semantics.
    // A Windows mapped drive, however, can reconnect with different IDs.
    fn local_copy_trash_backend(&self, path: &Path) -> Option<ResolvedBackend> {
        if self.is_virtual_display_path(path.to_str()?)
            || (cfg!(windows) && self.has_mapped_parent(path))
        {
            return None;
        }
        let resolved = self.resolve_backend(path);
        (resolved.kind == VolumeKind::Local && resolved.adapter.capabilities().can_trash)
            .then_some(resolved)
    }

    pub(crate) async fn delete_copy_revision(
        &self,
        display_path: &Path,
        receipt: &InstallReceipt,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let display_path_text = display_path.to_string_lossy();
        let InstallReceipt::Remote(guard) = receipt else {
            let resolved = self
                .local_copy_trash_backend(display_path)
                .ok_or("the copy no longer resolves to local Trash")?;
            let path = display_path.to_owned();
            let receipt = receipt.clone();
            tokio::task::spawn_blocking(move || {
                // Batch preflight can be minutes old. Bind the receipt again
                // on the worker, immediately before moving the entry to Trash.
                #[cfg(target_os = "linux")]
                {
                    let source = iris_platform_integration::trash::TrashSource::open(&path)
                        .map_err(|e| e.to_string())?;
                    if InstallReceipt::from_metadata(&path, source.metadata()).as_ref()
                        != Some(&receipt)
                    {
                        return Err(format!("{} changed since the operation", path.display()));
                    }
                    source.trash().map_err(|e| e.to_string())
                }
                #[cfg(not(target_os = "linux"))]
                {
                    receipt.validate_local(&path)?;
                    iris_platform_integration::trash::trash_file(&path)
                        .map_err(|error| error.to_string())
                }
            })
            .await
            .map_err(|error| error.to_string())??;
            self.record_local_deletion(&resolved, &display_path_text);
            return Ok(());
        };
        let resolved = self.resolve_backend(display_path);
        if resolved.kind == VolumeKind::Local || resolved.backend_id != guard.object.backend_id {
            return Err(
                "the copied revision no longer resolves to its original remote backend".into(),
            );
        }
        resolved
            .adapter
            .delete_copy_revision(guard)
            .await
            .map_err(|error| guidance.format_backend(error))?;

        let object = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: guard.object.clone(),
            parent_stable_id: None,
            display_path: display_path_text.to_string(),
        };
        if self.is_virtual_display_path(&display_path_text) {
            self.reconcile_remote_deletion(&resolved, &object);
        } else {
            self.record_local_deletion(&resolved, &display_path_text);
        }
        Ok(())
    }

    pub(super) async fn is_directory_object(&self, object: &ObjectRef) -> Result<bool, String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            return tokio::fs::metadata(path)
                .await
                .map(|metadata| metadata.is_dir())
                .map_err(|error| error.to_string());
        }
        let object_ref = self.source_object_ref(object, &resolved)?;
        let is_drive = is_google_drive_backend_id(&resolved.backend_id);
        if resolved.backend_id.0.starts_with("s3:") {
            // S3 common prefixes are virtual directories; HEAD on their marker key is not
            // authoritative and may fail even when the prefix contains objects.
            return Ok(object_ref.key.stable_id == resolved.root_stable_id
                || object_ref.key.stable_id.0.ends_with('/')
                || object_ref.display_path.ends_with('/'));
        }
        if let Some((is_dir, is_symlink)) = self.snapshot_entry_kind(object) {
            if is_drive && is_dir && is_symlink {
                return Err(GoogleDriveAdapter::FOLDER_SHORTCUT_COPY_ERROR.into());
            }
            // A complete parent listing is the exact type for SMB entries, whose IDs and
            // paths carry no directory marker. Never recurse through a remote directory link.
            return Ok(is_dir && (is_drive || !is_symlink));
        }
        if is_drive {
            return drive_adapter(resolved.adapter.as_ref())?
                .is_directory_copy_source(&object_ref)
                .await
                .map_err(|error| error.to_string());
        }
        if object_ref.key.stable_id == resolved.root_stable_id {
            return Ok(true);
        }
        // SFTP `stat` follows links, so it cannot safely recover a missing or
        // unknown parent-listing type for transfer classification.
        if resolved.backend_id.0.starts_with("sftp:") {
            return Err("object type is unknown; refusing to copy or recurse".into());
        }
        // pCloud encodes folders in the stable ID. Other backends (including SMB) must
        // establish type from metadata when no exact parent snapshot is available.
        if object_ref.key.stable_id.0.starts_with("folder:") {
            return Ok(true);
        }
        let metadata = resolved
            .adapter
            .stat(&object_ref)
            .await
            .map_err(|error| error.to_string())?;
        if !metadata.is_type_known {
            return Err("object type is unknown; refusing to copy or recurse".into());
        }
        Ok(metadata.is_dir)
    }

    pub(super) async fn materialize_object_for_open(
        &self,
        object: &ObjectRef,
    ) -> Result<PathBuf, String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            return Ok(path.to_path_buf());
        }

        let open_dir = self
            .cache_dir("open-cache")
            .ok_or("Opening remote files requires local cache storage")?;
        let source = self.source_object_ref(object, &resolved)?;
        let mut handle = resolved
            .adapter
            .read(&source, None)
            .await
            .map_err(|error| error.to_string())?;

        let base_path = open_dir.join(sanitize_file_name(
            Path::new(&object.display_path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("download"),
        ));
        if let Some(parent) = base_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| error.to_string())?;
        }
        // Stream into the cache file: a remote video or archive must not be
        // held in memory whole before it can be opened.
        let (local_path, mut cached) = reserve_open_cache_file(&base_path)
            .await
            .map_err(|error| error.to_string())?;
        let copied = tokio::io::copy(&mut handle.stream, &mut cached).await;
        // A tokio file hands its writes to a blocking worker: flush awaits the
        // last one and reports its error, which dropping the file would lose.
        let flushed = cached.flush().await;
        drop(cached);
        if let Err(error) = copied.and(flushed) {
            let _ = tokio::fs::remove_file(&local_path).await;
            return Err(error.to_string());
        }
        Ok(local_path)
    }

    pub(super) async fn path_exists(
        &self,
        path: &Path,
        guidance: &BackendErrorGuidance,
    ) -> Result<bool, String> {
        Ok(self
            .stat_path(path.to_string_lossy().as_ref(), guidance)
            .await?
            .is_some())
    }

    /// Destination occupancy is about the entry, not its target. Local probes bypass
    /// metadata/negative caches so a dangling link (including one just created) is occupied.
    pub(super) async fn destination_entry_exists(
        &self,
        path: &Path,
        guidance: &BackendErrorGuidance,
    ) -> Result<bool, String> {
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local
            && !self.is_virtual_display_path(path.to_string_lossy().as_ref())
        {
            return directory_entry_exists(tokio::fs::symlink_metadata(path).await);
        }
        Ok(self
            .stat_path_with_listing(path.to_string_lossy().as_ref(), guidance, true)
            .await?
            .is_some())
    }

    pub(super) async fn choose_destination(
        &self,
        requested_dst: &Path,
        resolution: &ConflictResolution,
        guidance: &BackendErrorGuidance,
    ) -> Result<DestinationChoice, String> {
        if !self
            .destination_entry_exists(requested_dst, guidance)
            .await?
        {
            return Ok(DestinationChoice::Vacant(requested_dst.to_path_buf()));
        }
        match resolution {
            ConflictResolution::Overwrite => Ok(DestinationChoice::Overwrite),
            ConflictResolution::Skip => Ok(DestinationChoice::Skip),
            ConflictResolution::Fail => Err(format!(
                "destination already exists: {}",
                requested_dst.display()
            )),
            ConflictResolution::Rename => {
                let resolved = self.resolve_backend(requested_dst);
                let drive_name = if is_google_drive_backend_id(&resolved.backend_id) {
                    let component = requested_dst
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or("Google Drive destination has no final component")?;
                    Some(
                        resolved
                            .adapter
                            .decode_path_component(component)
                            .map_err(|error| error.to_string())?,
                    )
                } else {
                    None
                };
                let mut index = 1u64;
                loop {
                    let candidate = if let Some(name) = &drive_name {
                        let (stem, extension) = name
                            .rsplit_once('.')
                            .filter(|(stem, _)| !stem.is_empty())
                            .map_or((name.as_str(), ""), |(stem, _)| (stem, &name[stem.len()..]));
                        resolved.transfer_destination_path(
                            requested_dst
                                .parent()
                                .ok_or("Google Drive destination has no parent")?,
                            &format!("{stem} ({index}){extension}"),
                        )?
                    } else {
                        numbered_sibling_path(requested_dst, index)
                    };
                    if !self.destination_entry_exists(&candidate, guidance).await? {
                        return Ok(DestinationChoice::Vacant(candidate));
                    }
                    index += 1;
                }
            }
        }
    }

    pub(super) async fn list_directory_children(
        &self,
        dir: &ObjectRef,
        resolved: &ResolvedBackend,
        control: Option<&TransferControl>,
    ) -> Result<Vec<ListEntry>, String> {
        dir.ensure_operable().map_err(|error| error.to_string())?;
        if self.negative_cache_contains(
            &resolved.backend_id,
            &dir.display_path,
            NegativeCacheKind::EmptyDirectory(dir.key.stable_id.clone()),
        ) {
            return Ok(Vec::new());
        }
        let entries = if resolved.kind == VolumeKind::Local
            && !self.is_virtual_display_path(&dir.display_path)
        {
            // Objects created by LocalFsAdapter::mkdir have root-relative display paths;
            // native listings carry absolute paths. Resolve either form before reading.
            let display_path = Path::new(&dir.display_path);
            let directory_path = if display_path.is_absolute() {
                display_path.to_path_buf()
            } else {
                resolved.root_path.join(display_path)
            };
            if let Some(control) = control {
                wait_if_paused_or_canceled(control).await?;
            }
            let mut read_dir = await_directory_io(control, tokio::fs::read_dir(&directory_path))
                .await?
                .map_err(|error| error.to_string())?;
            let mut entries = Vec::new();
            loop {
                if let Some(control) = control {
                    wait_if_paused_or_canceled(control).await?;
                }
                let Some(entry) = await_directory_io(control, read_dir.next_entry())
                    .await?
                    .map_err(|error| error.to_string())?
                else {
                    break;
                };
                if let Some(control) = control {
                    wait_if_paused_or_canceled(control).await?;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                entries.push(
                    await_directory_io(
                        control,
                        local_list_entry(
                            entry.path(),
                            name,
                            &resolved.backend_id,
                            &dir.key.stable_id,
                        ),
                    )
                    .await?,
                );
            }
            entries
        } else {
            let source_dir = self.source_object_ref(dir, resolved)?;
            let mut entries = Vec::new();
            let mut cursor = None;
            loop {
                if let Some(control) = control {
                    wait_if_paused_or_canceled(control).await?;
                }
                let page = await_directory_io(
                    control,
                    resolved.adapter.list_names(&source_dir, cursor.clone()),
                )
                .await?
                .map_err(|error| error.to_string())?;
                for listed_entry in page.entries {
                    let mut entry = ListEntry::from_listed_entry(listed_entry);
                    self.remember_listed_remote_object(
                        &entry.object_ref,
                        &entry.object_ref.display_path,
                    );
                    entry.object_ref.display_path = self.absolute_display_path(
                        &resolved.backend_id,
                        &entry.object_ref.display_path,
                    );
                    entries.push(entry);
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            entries
        };
        if entries.is_empty() {
            self.remember_negative_path(
                &resolved.backend_id,
                &dir.display_path,
                NegativeCacheKind::EmptyDirectory(dir.key.stable_id.clone()),
            );
        } else {
            self.clear_negative_path(&resolved.backend_id, &dir.display_path);
        }
        self.record_directory_snapshot(
            &resolved.backend_id,
            &dir.key.stable_id,
            entries.len(),
            true,
        );
        Ok(entries)
    }
}

/// Reserves a fresh name in the open cache and opens it for writing.
///
/// Creation is atomic (`create_new`), so a concurrent open of the same object
/// can never truncate or interleave into this stream, and an existing entry of
/// any kind - a regular file, a directory, or a dangling link - is skipped
/// instead of being followed.
async fn reserve_open_cache_file(base: &Path) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    let mut index = 0u64;
    loop {
        let candidate = if index == 0 {
            base.to_path_buf()
        } else {
            numbered_sibling_path(base, index)
        };
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => index += 1,
            Err(error) => return Err(error),
        }
    }
}

/// An L1 entry for a local path; when metadata cannot be read it is marked `is_inaccessible`.
pub(crate) async fn local_list_entry(
    full_path: PathBuf,
    name: String,
    backend_id: &BackendId,
    parent_stable_id: &StableId,
) -> ListEntry {
    let display_path = full_path.to_string_lossy().to_string();

    // symlink_metadata describes the link itself and usually succeeds even without permission.
    let link_meta = tokio::fs::symlink_metadata(&full_path).await;

    match link_meta {
        Ok(lm) => {
            let is_symlink = lm.is_symlink();
            let symlink_target = if is_symlink {
                tokio::fs::read_link(&full_path)
                    .await
                    .ok()
                    .map(|t| t.to_string_lossy().to_string())
            } else {
                None
            };
            // Use the link itself for broken links or unreadable targets.
            let metadata = if is_symlink {
                tokio::fs::metadata(&full_path).await.unwrap_or(lm)
            } else {
                lm
            };

            let is_dir = metadata.is_dir();
            let size = if is_dir { None } else { Some(metadata.len()) };
            let mtime = metadata.modified().ok();
            let ctime = metadata.created().ok();
            // Key by name like L0, including hard links. A regular file's
            // native identity is a separate precondition for Move.
            let stable_id = StableId(iris_platform_integration::staging::encode_path(&full_path));
            let context = if !is_symlink && metadata.is_file() {
                get_stable_id_from_metadata(&full_path, &metadata)
                    .ok()
                    .map(iris_backends::localfs::move_pin::native_file_context)
            } else {
                None
            };
            let object_ref = ObjectRef {
                context,
                local_path_is_lossy: full_path.to_str().is_none(),
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id,
                },
                parent_stable_id: Some(parent_stable_id.clone()),
                display_path,
            };
            ListEntry {
                metadata_level: MetadataLevel::L1,
                size,
                mtime,
                ctime,
                is_symlink,
                symlink_target,
                ..ListEntry::new(object_ref, name, is_dir)
            }
        }
        Err(_) => {
            // Metadata could not be read (e.g. permission denied).
            let stable_id = StableId(iris_platform_integration::staging::encode_path(&full_path));
            ListEntry {
                is_inaccessible: true,
                ..ListEntry::new(
                    ObjectRef {
                        context: None,
                        local_path_is_lossy: full_path.to_str().is_none(),
                        key: ObjectKey {
                            backend_id: backend_id.clone(),
                            stable_id,
                        },
                        parent_stable_id: Some(parent_stable_id.clone()),
                        display_path,
                    },
                    name,
                    false,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
