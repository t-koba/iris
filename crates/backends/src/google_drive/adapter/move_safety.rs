use super::super::{
    DriveError, FileAccess, MoveSourceMetadata, FOLDER_MIME_TYPE, MOVE_SOURCE_FIELDS,
};
use super::{
    access_for, actual_id, backend_error, basename, binary_mime, child_display_path,
    children_query, decimal, drive_context, drive_path_component, invalid_data, listed_name,
    map_drive_children, matches_child, media_handle, move_id, object_access, parent_access,
    parent_path, q_literal, single_parent, split_extension, validate_name, GoogleDriveAdapter,
    ROOT_ALIAS, SHARED_DRIVE_CATALOG_ROOT_ID,
};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::{ObjectRef, StableId};
use iris_core_domain::types::operation::{ExactMove, MoveEndpoint};
use iris_core_domain::types::options::{ConflictResolution, ExactMoveOptions};
use iris_core_domain::types::read_handle::ReadHandle;
use reqwest::StatusCode;
use std::collections::HashSet;

/// In-session proof for one direct binary source and its original parent. This client sends
/// unconditional Drive v3 writes; version reconciles responses and head revision binds copied bytes.
#[derive(Debug)]
pub struct DriveMoveSource {
    object: ObjectRef,
    parent: String,
    name: String,
    mime: String,
    drive: Option<String>,
    head: String,
    size: u64,
    version: u64,
    trashed: bool,
    pending: Option<MoveTrashIntent>,
    invalidated_at: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
enum MoveTrashIntent {
    Trash,
    // A reply naming another ID cannot justify compensating a changed revision.
    UnverifiedTrash,
    Restore,
    Recover(u64),
}

impl DriveMoveSource {
    pub fn check_revision_valid(&self) -> Result<(), BackendError> {
        if self.invalidated_at.is_some() {
            return Err(invalid_data("Google Drive Move source content changed"));
        }
        Ok(())
    }

    fn parent_access(&self) -> FileAccess<'_> {
        // Capture proved that the logical parent identifies this exact folder.
        FileAccess {
            id: &self.parent,
            key: parent_access(&self.object).and_then(|p| p.key),
        }
    }

    pub fn object(&self) -> &ObjectRef {
        &self.object
    }

    pub fn may_need_restore(&self) -> bool {
        self.trashed
            || matches!(
                self.pending,
                Some(
                    MoveTrashIntent::Trash
                        | MoveTrashIntent::UnverifiedTrash
                        | MoveTrashIntent::Recover(_)
                )
            )
    }

    fn same_id(&self, file: &MoveSourceMetadata) -> bool {
        file.id == self.object.key.stable_id.0
    }

    fn original_parent(&self, file: &MoveSourceMetadata) -> bool {
        file.parents
            .as_deref()
            .is_some_and(|p| p == [self.parent.as_str()])
    }

    fn observe(&mut self, file: &MoveSourceMetadata) -> Result<(), BackendError> {
        let version = decimal(&file.version);
        let parent = file.parents.as_deref();
        let same_id = self.same_id(file);
        if same_id
            && (file.head_revision_id.as_deref() != Some(&self.head)
                || file.size.as_deref().and_then(decimal) != Some(self.size))
        {
            let floor = self.invalidated_at.unwrap_or(self.version);
            self.invalidated_at = Some(floor.max(version.unwrap_or(floor)));
        }
        self.check_revision_valid()?;
        if !same_id
            || file.name != self.name
            || file.mime_type != self.mime
            || file.drive_id != self.drive
            || file.trashed != file.explicitly_trashed
            || !(self.original_parent(file) || file.trashed && parent == Some(&[]))
        {
            return Err(invalid_data(
                "Google Drive Move source identity, location, or content changed",
            ));
        }
        let expected_transition = matches!(
            (self.pending, file.trashed),
            (
                Some(MoveTrashIntent::Trash | MoveTrashIntent::UnverifiedTrash),
                true
            ) | (Some(MoveTrashIntent::Restore), false)
        );
        match version {
            Some(version) if version == self.version && file.trashed == self.trashed => Ok(()),
            Some(version)
                if version > self.version
                    && expected_transition
                    && file.trashed != self.trashed =>
            {
                self.version = version;
                self.trashed = file.trashed;
                self.pending = None;
                Ok(())
            }
            _ => Err(invalid_data(
                "Google Drive Move source changed outside this operation",
            )),
        }
    }
}

impl GoogleDriveAdapter {
    pub async fn capture_move_source(
        &self,
        object: &ObjectRef,
    ) -> Result<DriveMoveSource, BackendError> {
        let id = self.object_id(object)?;
        let unsupported = || BackendError::Unsupported {
            operation: "move anything but a directly listed Google Drive binary file",
        };
        if !move_id(id) {
            return Err(unsupported());
        }
        let file: MoveSourceMetadata = self
            .client
            .file_metadata(object_access(object), MOVE_SOURCE_FIELDS)
            .await
            .map_err(|error| backend_error(error, object, "move"))?;
        if file.id != id || file.trashed || file.explicitly_trashed || !binary_mime(&file.mime_type)
        {
            return Err(unsupported());
        }
        let Some([parent]) = file.parents.as_deref() else {
            return Err(unsupported());
        };
        if !move_id(parent) || parent == id {
            return Err(unsupported());
        }
        match object.parent_stable_id.as_ref().map(|id| id.0.as_str()) {
            Some(logical) if logical == parent => (),
            Some(ROOT_ALIAS) if self.file_metadata(ROOT_ALIAS, object).await?.id == *parent => (),
            _ => {
                return Err(invalid_data(
                    "Google Drive Move source is not in its listed parent",
                ))
            }
        }
        let path = parent_path(&object.display_path);
        let parent_key = parent_access(object).and_then(|p| p.key);
        let mut dir = self.object_ref(parent.clone(), None, path.to_owned());
        dir.context = drive_context(parent_key.map(str::to_owned), None);
        let query = format!(
            "{} and name = {}",
            children_query(parent),
            q_literal(&file.name)
        );
        let mut cursor = None;
        let mut tokens = HashSet::new();
        loop {
            let page = self
                .client
                .list_children(
                    &query,
                    cursor.as_deref(),
                    file.drive_id.as_deref(),
                    object_access(&dir),
                )
                .await
                .map_err(|error| backend_error(error, object, "move"))?;
            if page.incomplete_search {
                return Err(invalid_data(
                    "Google Drive returned an incomplete Move source listing",
                ));
            }
            // The fresh listing, not the selection cache or a followed stat, determines
            // whether this entry is a shortcut. Keep lookup keyed by ID even for duplicate names.
            let mut candidates = page.files.into_iter().filter(|listed| listed.id == id);
            if let Some(listed) = candidates.next() {
                let exact_mime = listed.mime_type == file.mime_type;
                let entries = map_drive_children(
                    self,
                    &dir,
                    vec![listed],
                    file.drive_id.as_deref(),
                    parent_key,
                )?;
                let entry = entries[0].name();
                if entry.is_symlink
                    || entry.is_dir
                    || !exact_mime
                    || entry.object_ref.display_path != object.display_path
                    || candidates.next().is_some()
                {
                    return Err(unsupported());
                }
                break;
            }
            cursor = page.next_page_token.filter(|token| !token.is_empty());
            match &cursor {
                None => return Err(invalid_data("Google Drive Move source no longer listed")),
                Some(token) if !tokens.insert(token.clone()) => {
                    return Err(invalid_data("Google Drive repeated a listing page token"));
                }
                Some(_) => (),
            }
        }
        let mut object = object.clone();
        if file.resource_key.is_some() {
            object.context = drive_context(file.resource_key, parent_key.map(str::to_owned));
        }
        Ok(DriveMoveSource {
            object,
            parent: parent.clone(),
            name: file.name,
            mime: file.mime_type,
            drive: file.drive_id,
            head: file
                .head_revision_id
                .filter(|id| !id.is_empty())
                .ok_or_else(unsupported)?,
            size: file
                .size
                .as_deref()
                .and_then(decimal)
                .ok_or_else(unsupported)?,
            version: decimal(&file.version).ok_or_else(unsupported)?,
            trashed: false,
            pending: None,
            invalidated_at: None,
        })
    }

    /// Resolve a direct folder and a vacant name. The relay must still use a create-only
    /// write so neither this observation nor a stale UI conflict can authorize replacement.
    pub async fn prepare_move_destination(
        &self,
        parent: &ObjectRef,
        component: &str,
        policy: ConflictResolution,
    ) -> Result<ObjectRef, BackendError> {
        let id = self.object_id(parent)?;
        let name = self.decode_path_component(component)?;
        validate_name(&name, false)?;
        let folder = self.file_metadata(id, parent).await?;
        self.check_folder(&folder)?;
        if !move_id(&folder.id) {
            return Err(invalid_data(
                "Google Drive Move requires a direct destination folder",
            ));
        }
        let (name, _) = self
            .upload_target(parent, &folder, &name, None, policy)
            .await?;
        let mut pending = self.object_ref(
            "pending:move".into(),
            Some(StableId(folder.id)),
            child_display_path(&parent.display_path, &drive_path_component(&name)),
        );
        pending.context = drive_context(None, folder.resource_key);
        Ok(pending)
    }

    /// Read stored bytes by exact ID, never following a shortcut or exporting a native file.
    pub async fn read_move_file(&self, object: &ObjectRef) -> Result<ReadHandle, BackendError> {
        let id = self.object_id(object)?;
        if !move_id(id) {
            return Err(invalid_data("Google Drive Move requires an exact file ID"));
        }
        let (body, length) = self
            .client
            .download_file(object_access(object))
            .await
            .map_err(|error| backend_error(error, object, "read"))?;
        Ok(media_handle(body, length, None))
    }

    /// Confirm the captured active revision and an unambiguous name in its exact parent.
    pub async fn check_active_move_source(
        &self,
        source: &mut DriveMoveSource,
    ) -> Result<(), BackendError> {
        self.check_backend(&source.object)?;
        let child = self
            .named_child(
                &source.object,
                source.parent_access(),
                &source.name,
                source.drive.as_deref(),
            )
            .await?;
        let file = self.move_source_metadata(source).await?;
        source.observe(&file)?;
        if source.trashed
            || source.pending.is_some()
            || child.as_ref().map(|child| &child.id) != Some(&file.id)
        {
            return Err(invalid_data(
                "Google Drive Move file is not the only active entry at its destination",
            ));
        }
        Ok(())
    }

    async fn move_source_metadata(
        &self,
        source: &DriveMoveSource,
    ) -> Result<MoveSourceMetadata, BackendError> {
        self.object_id(&source.object)?;
        self.client
            .file_metadata(object_access(&source.object), MOVE_SOURCE_FIELDS)
            .await
            .map_err(|error| backend_error(error, &source.object, "move"))
    }

    async fn restore_invalidated_move_source(
        &self,
        source: &mut DriveMoveSource,
        file: &MoveSourceMetadata,
        floor: u64,
        check_restore_name: bool,
    ) -> Result<(), BackendError> {
        let uncertain = || invalid_data("Google Drive Move source changed; restore not confirmed");
        let version = decimal(&file.version)
            .filter(|&v| v >= floor)
            .ok_or_else(uncertain)?;
        if !source.same_id(file)
            || file.trashed != file.explicitly_trashed
            || file.drive_id != source.drive
        {
            return Err(uncertain());
        }
        if !file.trashed {
            if matches!(source.pending, Some(MoveTrashIntent::Recover(at)) if version <= at) {
                return Err(uncertain());
            }
            // Undo can proceed once the exact ID is active, even if it was moved
            // or edited. The receipt remains invalid for any subsequent Trash.
            source.pending = None;
            return Ok(());
        }
        let can_recover = match source.pending {
            Some(MoveTrashIntent::Trash) => version > source.version,
            Some(MoveTrashIntent::Recover(at)) => version == at,
            _ => false,
        };
        if !can_recover || !source.original_parent(file) {
            return Err(uncertain());
        }
        if check_restore_name {
            let parent = self.file_metadata(&source.parent, &source.object).await?;
            self.check_folder(&parent)?;
            if parent.drive_id != source.drive {
                return Err(uncertain());
            }
            if self
                .named_child(
                    &source.object,
                    parent.access(),
                    &file.name,
                    source.drive.as_deref(),
                )
                .await?
                .is_some()
            {
                return Err(BackendError::Conflict {
                    object: Box::new(source.object.clone()),
                });
            }
            // The name check is not atomic with PATCH. Refuse if the exact trashed
            // revision or parent changed while checking the destination slot.
            let fresh = self.move_source_metadata(source).await?;
            if !source.same_id(&fresh)
                || fresh.name != file.name
                || fresh.mime_type != file.mime_type
                || fresh.drive_id != file.drive_id
                || fresh.parents != file.parents
                || fresh.size != file.size
                || fresh.head_revision_id != file.head_revision_id
                || fresh.version != file.version
                || fresh.trashed != file.trashed
                || fresh.explicitly_trashed != file.explicitly_trashed
            {
                return Err(uncertain());
            }
        }
        // No atomic revision precondition is available. Compensate only after
        // a fresh GET proves explicit Trash in the original parent, and never
        // send parent changes or content. Don't retry against a later Trash version.
        source.pending = Some(MoveTrashIntent::Recover(version));
        let restored = self
            .client
            .set_move_source_trash(
                FileAccess {
                    id: &file.id,
                    key: file
                        .resource_key
                        .as_deref()
                        .or(object_access(&source.object).key),
                },
                false,
                source.parent_access(),
                false,
            )
            .await
            .map_err(|error| backend_error(error, &source.object, "restore"))?;
        if !source.same_id(&restored)
            || restored.trashed
            || restored.explicitly_trashed
            || !decimal(&restored.version).is_some_and(|v| v > version)
        {
            return Err(uncertain());
        }
        source.pending = None;
        Ok(())
    }

    async fn reconcile_invalidated_move_source(
        &self,
        source: &mut DriveMoveSource,
        file: &MoveSourceMetadata,
        floor: u64,
        trashed: bool,
        check_restore_name: bool,
    ) -> Result<(), BackendError> {
        let restore = self
            .restore_invalidated_move_source(source, file, floor, check_restore_name)
            .await;
        if trashed {
            return Err(invalid_data(if restore.is_ok() {
                "Google Drive Move source content changed; source is active"
            } else {
                "Google Drive Move source content changed; restore not confirmed"
            }));
        }
        restore
    }

    /// Reversible exact-ID mutation, with compensation for a newer revision
    /// caught in the race between preflight and an unconditional Trash PATCH.
    pub async fn set_move_source_trashed(
        &self,
        source: &mut DriveMoveSource,
        trashed: bool,
    ) -> Result<(), BackendError> {
        self.set_move_trash(source, trashed, false).await
    }

    /// As for Drive-to-local, but never restore into a conflicting name or an unavailable folder.
    pub async fn set_cross_drive_move_trashed(
        &self,
        source: &mut DriveMoveSource,
        trashed: bool,
    ) -> Result<(), BackendError> {
        self.set_move_trash(source, trashed, true).await
    }

    async fn set_move_trash(
        &self,
        source: &mut DriveMoveSource,
        trashed: bool,
        check_restore_name: bool,
    ) -> Result<(), BackendError> {
        if trashed && source.pending.is_none() {
            source.check_revision_valid()?;
        }
        let before = self.move_source_metadata(source).await?;
        let observed = source.observe(&before);
        if let Some(floor) = source.invalidated_at {
            return self
                .reconcile_invalidated_move_source(
                    source,
                    &before,
                    floor,
                    trashed,
                    check_restore_name,
                )
                .await;
        }
        observed?;
        if source.pending.is_some() {
            return Err(invalid_data(
                "Previous Google Drive Move Trash change is still uncertain",
            ));
        }
        if source.trashed == trashed {
            return Ok(());
        }
        if !trashed && check_restore_name {
            let parent = self.file_metadata(&source.parent, &source.object).await?;
            self.check_folder(&parent)?;
            if parent.drive_id != source.drive {
                return Err(invalid_data("Google Drive Move original folder changed"));
            }
            if self
                .named_child(
                    &source.object,
                    parent.access(),
                    &source.name,
                    source.drive.as_deref(),
                )
                .await?
                .is_some()
            {
                return Err(BackendError::Conflict {
                    object: Box::new(source.object.clone()),
                });
            }
            // Recheck the trashed ID after the folder/name preflight, just before PATCH.
            let fresh = self.move_source_metadata(source).await?;
            source.observe(&fresh)?;
            if fresh.parents != before.parents {
                return Err(invalid_data(
                    "Google Drive Move parent changed before restore",
                ));
            }
        }
        // Only ordinary Undo of the verified revision may reattach a missing parent.
        let reattach = !trashed && before.parents.as_deref() == Some(&[]);
        source.pending = Some(if trashed {
            MoveTrashIntent::Trash
        } else {
            MoveTrashIntent::Restore
        });
        let patch = self
            .client
            .set_move_source_trash(
                FileAccess {
                    id: &before.id,
                    key: before
                        .resource_key
                        .as_deref()
                        .or(object_access(&source.object).key),
                },
                trashed,
                source.parent_access(),
                reattach,
            )
            .await;
        let error = match patch {
            Ok(file) => {
                if trashed && !source.same_id(&file) {
                    source.pending = Some(MoveTrashIntent::UnverifiedTrash);
                }
                if source.observe(&file).is_ok() && file.trashed == trashed {
                    return Ok(());
                }
                None
            }
            Err(error) => Some(error),
        };
        let rejected = error.as_ref().is_some_and(|error| {
            matches!(error, DriveError::Status(status) if status.is_client_error() && status.as_u16() != 408)
                || matches!(error, DriveError::TokenUnavailable | DriveError::InvalidToken | DriveError::InvalidResourceKey)
        });
        if rejected {
            // These definitive rejections didn't enqueue a mutation.
            source.pending = None;
        }
        if let Some(
            error @ (DriveError::Status(
                StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::GONE,
            )
            | DriveError::InvalidResourceKey),
        ) = error
        {
            return Err(backend_error(error, &source.object, "move"));
        }
        if let Ok(file) = self.move_source_metadata(source).await {
            let observed = source.observe(&file);
            if let Some(floor) = source.invalidated_at {
                return self
                    .reconcile_invalidated_move_source(
                        source,
                        &file,
                        floor,
                        trashed,
                        check_restore_name,
                    )
                    .await;
            }
            if error.is_some()
                && observed.is_ok()
                && source.trashed == trashed
                && source.pending.is_none()
            {
                return Ok(());
            }
        }
        if source.invalidated_at.is_some() {
            return Err(invalid_data(
                "Google Drive Move source content changed; restore not confirmed",
            ));
        }
        Err(match error {
            Some(error) => backend_error(error, &source.object, "move"),
            None => invalid_data("Google Drive returned mismatched Move Trash metadata"),
        })
    }

    pub(super) async fn move_with_identity_inner(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        ExactMoveOptions {
            expected_name,
            name,
            on_conflict,
        }: ExactMoveOptions<'_>,
    ) -> Result<Option<ExactMove>, BackendError> {
        let id = self.object_id(src)?;
        // The destination leaf ID never authorizes a write. Only its parent ID is used.
        self.check_backend(dst)?;
        let (Some(old), Some(new)) = (&src.parent_stable_id, &dst.parent_stable_id) else {
            return Err(invalid_data(
                "Google Drive move requires exact source and destination parents",
            ));
        };
        if !actual_id(id)
            || old.0 == SHARED_DRIVE_CATALOG_ROOT_ID
            || new.0 == SHARED_DRIVE_CATALOG_ROOT_ID
        {
            return Err(BackendError::Unsupported {
                operation: "move Google Drive roots",
            });
        }
        self.check_file_id(&old.0)?;
        self.check_file_id(&new.0)?;
        let source = self.move_metadata(id, src).await?;
        if basename(&src.display_path) != drive_path_component(&listed_name(&source, &source.name))
            || expected_name.is_some_and(|name| name != source.name)
        {
            return Err(invalid_data("Google Drive move source name has changed"));
        }
        let root_id = match (self.shared_drives, source.drive_id.as_deref()) {
            (false, None) => ROOT_ALIAS,
            (true, Some(drive)) if actual_id(drive) => drive,
            _ => {
                return Err(invalid_data(
                    "Google Drive move source belongs to another drive",
                ))
            }
        };
        let root_access = access_for(src, root_id);
        let root_access = if root_access.key.is_none() {
            access_for(dst, root_id)
        } else {
            root_access
        };
        let root = self.move_metadata_for(root_access, src, "move").await?;
        if root.mime_type != FOLDER_MIME_TYPE || root.drive_id != source.drive_id || root.id == id {
            return Err(invalid_data("Google Drive move has an invalid drive root"));
        }
        let is_root = |id: &StableId| id.0 == ROOT_ALIAS || id.0 == root.id;
        let old_folder;
        let (old_parent, old_key) = if is_root(old) {
            (&root, root.resource_key.as_deref())
        } else {
            let mut access = access_for(src, &old.0);
            if old == new && access.key.is_none() {
                access.key = access_for(dst, &new.0).key;
            }
            old_folder = self.move_parent(access, src).await?;
            (&old_folder.0, old_folder.1.as_deref())
        };
        if single_parent(&source)? != old_parent.id {
            return Err(invalid_data(
                "Google Drive move source is not under its expected parent",
            ));
        }
        let mut checked = HashSet::from([root.id.clone()]);
        self.check_folder_ancestry(
            old_parent,
            &source.id,
            source.drive_id.as_deref(),
            src,
            &mut checked,
            "move",
        )
        .await?;
        let new_folder;
        let (new_parent, new_key) = if old == new {
            (old_parent, old_key)
        } else if is_root(new) {
            (&root, root.resource_key.as_deref())
        } else {
            new_folder = self.move_parent(access_for(dst, &new.0), dst).await?;
            self.check_folder_ancestry(
                &new_folder.0,
                &source.id,
                source.drive_id.as_deref(),
                dst,
                &mut checked,
                "move",
            )
            .await?;
            (&new_folder.0, new_folder.1.as_deref())
        };
        let requested = name.unwrap_or(&source.name);
        // Keep existing Drive names, including slashes, when moving or replaying.
        if name.is_some() && expected_name.is_none() && requested != source.name {
            validate_name(requested, false)?;
        }
        let siblings = self
            .move_siblings(dst, new_parent.access(), &source)
            .await?;
        let display = listed_name(&source, requested);
        let conflicts = siblings
            .iter()
            .filter(|(shown, raw)| raw == requested || *shown == display)
            .take(2)
            .count();
        let conflict = || BackendError::Conflict {
            object: Box::new(dst.clone()),
        };
        let name = match conflicts {
            0 => requested.to_owned(),
            1 if matches!(on_conflict, ConflictResolution::Skip) => return Ok(None),
            1 if matches!(on_conflict, ConflictResolution::Rename) => {
                let names: HashSet<_> = siblings.iter().map(|(_, raw)| raw.as_str()).collect();
                let display_names: HashSet<_> =
                    siblings.iter().map(|(shown, _)| shown.as_str()).collect();
                let (base, ext) = split_extension(requested);
                let candidate = (1..=u32::MAX)
                    .map(|n| format!("{base} ({n}){ext}"))
                    .find(|name| {
                        !names.contains(name.as_str())
                            && !display_names.contains(listed_name(&source, name).as_ref())
                    })
                    .ok_or_else(conflict)?;
                // Conflict-driven renames are still new names; keep the same
                // component rules as explicit Drive renames.
                validate_name(&candidate, false)?;
                candidate
            }
            _ if matches!(on_conflict, ConflictResolution::Overwrite) => {
                return Err(BackendError::Unsupported {
                    operation: "overwrite during a Google Drive move",
                });
            }
            _ => return Err(conflict()),
        };
        if name == source.name && old_parent.id == new_parent.id {
            return Ok(None);
        }
        // A complete listing is not a lock: Drive does not enforce unique names.
        // Never delete, replace, or retry an unverified PATCH.
        let updated = self
            .client
            .update_location(
                source.access(),
                (name != source.name).then_some(name.as_str()),
                old_parent.access(),
                new_parent.access(),
            )
            .await
            .map_err(|err| backend_error(err, src, "move"))?;
        if !matches_child(&updated, &new_parent.id, &name)
            || updated.id != id
            || updated.drive_id != source.drive_id
            || updated.mime_type != source.mime_type
        {
            return Err(invalid_data(
                "Google Drive did not confirm the requested move",
            ));
        }
        let after = ObjectRef {
            display_path: child_display_path(
                parent_path(&dst.display_path),
                &drive_path_component(&listed_name(&updated, &name)),
            ),
            parent_stable_id: dst.parent_stable_id.clone(),
            context: drive_context(
                updated.resource_key.or(source.resource_key),
                new_key
                    .or_else(|| parent_access(dst).and_then(|p| p.key))
                    .map(str::to_owned),
            ),
            ..src.clone()
        };
        Ok(Some(ExactMove {
            before: MoveEndpoint {
                object: src.clone(),
                name: source.name,
            },
            after: MoveEndpoint {
                object: after,
                name,
            },
        }))
    }
}
