mod move_safety;
pub use move_safety::DriveMoveSource;

use super::oauth::DriveScope;
use super::{
    decimal, native_mime, validate_file_id, DriveClient, DriveError, DriveFile, FileAccess,
    FILE_FIELDS, FOLDER_MIME_TYPE, MOVE_FIELDS, MOVE_METADATA_FIELDS, SHORTCUT_MIME_TYPE,
    WRITE_FIELDS,
};
use async_trait::async_trait;
use chrono::DateTime;
use futures_util::TryStreamExt;
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::{AuthErrorDetail, BackendError, NetworkErrorDetail};
use iris_core_domain::types::list::{
    EntryNameOnly, EntryWithMeta, ListCursor, ListPage, ListedEntry,
};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::{BackendId, ObjectContext, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{
    ExactMove, OperationKind, OperationTicket, TicketId, WriteOutcome,
};
use iris_core_domain::types::options::{
    ConflictResolution, CopyOptions, DeleteMode, ExactMoveOptions, MoveOptions,
};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tokio::io::AsyncRead;
use tokio_util::io::StreamReader;

const ROOT_ALIAS: &str = "root";
const SHARED_DRIVES_NAME: &str = "Shared Drives";

/// Stable ID of the virtual Shared Drives catalog, not a Google Drive file ID.
pub const SHARED_DRIVE_CATALOG_ROOT_ID: &str = "virtual:shared-drives";

// A logical shortcut parent carries the alias key, not the physical folder's key.
struct DriveObjectContext {
    key: Option<String>,
    parent_key: Option<String>,
}

fn drive_context(key: Option<String>, parent_key: Option<String>) -> Option<ObjectContext> {
    (key.is_some() || parent_key.is_some())
        .then(|| ObjectContext::new(DriveObjectContext { key, parent_key }))
}

fn object_context(object: &ObjectRef) -> Option<&DriveObjectContext> {
    object.context.as_ref()?.downcast_ref()
}

fn object_access(object: &ObjectRef) -> FileAccess<'_> {
    FileAccess {
        id: &object.key.stable_id.0,
        key: object_context(object).and_then(|c| c.key.as_deref()),
    }
}

fn parent_access(object: &ObjectRef) -> Option<FileAccess<'_>> {
    Some(FileAccess {
        id: &object.parent_stable_id.as_ref()?.0,
        key: object_context(object).and_then(|c| c.parent_key.as_deref()),
    })
}

fn access_for<'a>(object: &'a ObjectRef, id: &'a str) -> FileAccess<'a> {
    let current = object_access(object);
    if current.id == id {
        current
    } else {
        parent_access(object)
            .filter(|parent| parent.id == id)
            .unwrap_or_else(|| FileAccess::unkeyed(id))
    }
}

// A response may omit a key supplied for this same, verified ID. Keep it for
// subsequent requests in this operation, not as a substitute for a fresh listing.
fn retain_key(file: &mut DriveFile, access: FileAccess<'_>) {
    if file.resource_key.is_none() {
        file.resource_key = access.key.map(str::to_owned);
    }
}

/// Browsing, L1 metadata, binary transfers, Workspace exports, and folder creation for Drive.
/// Object references use Drive file IDs; `root` also addresses My Drive's root.
pub struct GoogleDriveAdapter {
    client: Arc<DriveClient>,
    shared_drives: bool,
    backend_id: BackendId,
    ticket_counter: AtomicU64,
}

impl GoogleDriveAdapter {
    pub const DIRECTORY_CONTAINMENT_OPERATION: &str =
        "copy or move a directory into itself or one of its descendants";
    pub const FOLDER_SHORTCUT_COPY_ERROR: &str = "Cannot copy a Google Drive folder shortcut";

    /// Unlike browsing stat, never report a shortcut target as a traversable source folder.
    pub async fn is_directory_copy_source(&self, object: &ObjectRef) -> Result<bool, BackendError> {
        let id = self.object_id(object)?;
        if id == SHARED_DRIVE_CATALOG_ROOT_ID {
            return Ok(true);
        }
        let file = self.file_metadata(id, object).await?;
        if shortcut_mime(&file.mime_type) {
            let target = self.shortcut_target(&file, object).await?;
            if target.mime_type == FOLDER_MIME_TYPE || shortcut_mime(&target.mime_type) {
                return Err(invalid_data(Self::FOLDER_SHORTCUT_COPY_ERROR));
            }
            return Ok(false);
        }
        Ok(file.mime_type == FOLDER_MIME_TYPE)
    }

    /// Resolve the physical destination(s) before recursive copy (native Move checks
    /// ancestry in `move_with_identity`). An overwrite may merge into an existing alias.
    pub async fn ensure_directory_copy_outside_source(
        &self,
        source_id: &str,
        parent: &ObjectRef,
        merge_into: Option<&ObjectRef>,
    ) -> Result<(), BackendError> {
        if source_id == SHARED_DRIVE_CATALOG_ROOT_ID {
            return Err(BackendError::Unsupported {
                operation: "copy the Shared drives catalog root into a Drive folder",
            });
        }
        self.check_file_id(source_id)?;
        for destination in std::iter::once(parent).chain(merge_into) {
            let (folder, _) = self
                .exact_folder(self.object_id(destination)?, destination, "copy")
                .await?;
            let root_id = folder.drive_id.as_deref().unwrap_or(ROOT_ALIAS);
            let root = self.file_metadata(root_id, destination).await?;
            self.check_folder(&root)?;
            if root.drive_id != folder.drive_id {
                return Err(invalid_data("Google Drive returned a different drive root"));
            }
            let expected_drive_id = folder.drive_id.clone();
            let mut checked = HashSet::from([root.id]);
            self.check_folder_ancestry(
                &folder,
                source_id,
                expected_drive_id.as_deref(),
                destination,
                &mut checked,
                "copy",
            )
            .await?;
        }
        Ok(())
    }

    pub fn new(client: DriveClient, backend_id: BackendId) -> Self {
        Self {
            client: Arc::new(client),
            shared_drives: false,
            backend_id,
            ticket_counter: AtomicU64::new(1),
        }
    }

    /// Creates a separate catalog view using this adapter's client and token provider.
    /// The caller supplies a separate backend ID and the scope actually granted to the provider.
    pub fn shared_drive_catalog(
        &self,
        backend_id: BackendId,
        granted_scope: DriveScope,
    ) -> Result<Self, BackendError> {
        if granted_scope != DriveScope::FullDrive {
            return Err(BackendError::Unsupported {
                operation: "browse Shared Drives without full Drive scope",
            });
        }
        if backend_id == self.backend_id {
            return Err(invalid_data(
                "Shared Drive view requires a distinct backend ID",
            ));
        }
        Ok(Self {
            client: Arc::clone(&self.client),
            shared_drives: true,
            backend_id,
            ticket_counter: AtomicU64::new(1),
        })
    }

    fn object_ref(
        &self,
        id: String,
        parent_stable_id: Option<StableId>,
        display_path: String,
    ) -> ObjectRef {
        ObjectRef {
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(id),
            },
            parent_stable_id,
            display_path,
            context: None,
            local_path_is_lossy: false,
        }
    }

    fn child_ref(
        &self,
        parent: &ObjectRef,
        id: String,
        display_path: String,
        key: Option<String>,
        parent_key: Option<&str>,
    ) -> ObjectRef {
        let mut child = self.object_ref(id, Some(parent.key.stable_id.clone()), display_path);
        child.context = drive_context(key, parent_key.map(str::to_owned));
        child
    }

    fn check_backend(&self, object: &ObjectRef) -> Result<(), BackendError> {
        if object.key.backend_id != self.backend_id {
            return Err(BackendError::Internal(Box::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "object belongs to a different backend",
            ))));
        }
        Ok(())
    }

    fn object_id<'a>(&self, object: &'a ObjectRef) -> Result<&'a str, BackendError> {
        self.check_backend(object)?;
        let id = &object.key.stable_id.0;
        if id != SHARED_DRIVE_CATALOG_ROOT_ID || !self.shared_drives {
            self.check_file_id(id)?;
        }
        Ok(id)
    }

    fn check_file_id(&self, id: &str) -> Result<(), BackendError> {
        if id == SHARED_DRIVE_CATALOG_ROOT_ID || (self.shared_drives && id == ROOT_ALIAS) {
            return Err(invalid_data("invalid file ID for this Google Drive view"));
        }
        validate_file_id(id).map_err(|err| BackendError::Internal(Box::new(err)))
    }

    async fn file_metadata(
        &self,
        id: &str,
        context: &ObjectRef,
    ) -> Result<DriveFile, BackendError> {
        self.file_metadata_with(access_for(context, id), context)
            .await
    }

    async fn file_metadata_with(
        &self,
        access: FileAccess<'_>,
        context: &ObjectRef,
    ) -> Result<DriveFile, BackendError> {
        let id = access.id;
        self.check_file_id(id)?;
        let mut file: DriveFile = self
            .client
            .file_metadata(access, FILE_FIELDS)
            .await
            .map_err(|err| backend_error(err, context, "metadata"))?;
        if id == ROOT_ALIAS {
            if file.mime_type != FOLDER_MIME_TYPE || !actual_id(&file.id) {
                return Err(invalid_data(
                    "Google Drive root is not a folder with a file ID",
                ));
            }
        } else if file.id != id {
            return Err(invalid_data(
                "Google Drive returned metadata for a different file",
            ));
        }
        retain_key(&mut file, access);
        Ok(file)
    }

    // Resolve exactly one hop. Callers retain the alias ObjectRef.
    async fn shortcut_target(
        &self,
        shortcut: &DriveFile,
        alias: &ObjectRef,
    ) -> Result<DriveFile, BackendError> {
        let target = self
            .file_metadata_with(shortcut_target_access(shortcut)?, alias)
            .await?;
        if target.trashed {
            return Err(invalid_data("Google Drive shortcut target is trashed"));
        }
        Ok(target)
    }

    async fn folder_target(
        &self,
        shortcut: &DriveFile,
        target: &DriveFile,
        context: &ObjectRef,
        operation: &'static str,
    ) -> Result<(), BackendError> {
        if shortcut.drive_id != target.drive_id {
            return Err(invalid_data("Google Drive folder shortcut crosses drives"));
        }
        self.check_folder(target)?;
        if shortcut_target_access(shortcut)?.id != target.id {
            return Err(invalid_data("Google Drive folder shortcut target changed"));
        }
        if shortcut.drive_id.is_some() {
            return Ok(());
        }

        // My Drive files have no driveId. Prove both logical routes reach the same
        // canonical root; absence of a driveId alone also describes shared folders.
        let root = self
            .move_metadata_for(access_for(context, ROOT_ALIAS), context, operation)
            .await?;
        self.check_folder(&root)?;
        let mut checked = HashSet::from([root.id.clone()]);
        self.check_folder_ancestry(
            target,
            &shortcut.id,
            shortcut.drive_id.as_deref(),
            context,
            &mut checked,
            operation,
        )
        .await?;
        let parent_id = single_parent(shortcut)?;
        let parent = if parent_id == root.id {
            root
        } else {
            self.move_metadata_for(access_for(context, parent_id), context, operation)
                .await?
        };
        self.check_folder_ancestry(
            &parent,
            &shortcut.id,
            shortcut.drive_id.as_deref(),
            context,
            &mut checked,
            operation,
        )
        .await?;
        Ok(())
    }

    fn check_folder(&self, folder: &DriveFile) -> Result<(), BackendError> {
        if folder.trashed || folder.mime_type != FOLDER_MIME_TYPE {
            return Err(invalid_data("Google Drive object is not an active folder"));
        }
        match (self.shared_drives, folder.drive_id.as_deref()) {
            (false, None) => Ok(()),
            (true, Some(id)) if actual_id(id) => Ok(()),
            _ => Err(invalid_data(
                "Google Drive folder belongs to another drive view",
            )),
        }
    }

    fn check_shortcut_content(
        &self,
        target: &DriveFile,
        alias: &ObjectRef,
    ) -> Result<(), BackendError> {
        let is_export = workspace_export(&target.mime_type).is_some();
        if !is_export {
            if !binary_mime(&target.mime_type) {
                return Err(BackendError::Unsupported {
                    operation: "read Google Drive shortcuts to targets other than files or supported Workspace documents",
                });
            }
            if target
                .size
                .as_deref()
                .is_some_and(|size| decimal(size).is_none())
            {
                return Err(invalid_data(
                    "Google Drive shortcut target has an invalid size",
                ));
            }
        }
        let can_download = target
            .capabilities
            .as_ref()
            .and_then(|caps| caps.can_download);
        if can_download == Some(false) || (is_export && can_download.is_none()) {
            return Err(BackendError::PermissionDenied {
                object: Box::new(alias.clone()),
                operation: "read",
            });
        }
        Ok(())
    }

    // A logical parent may be a shortcut. Never send its ID as a Drive parent.
    async fn exact_folder(
        &self,
        id: &str,
        context: &ObjectRef,
        operation: &'static str,
    ) -> Result<(DriveFile, Option<String>), BackendError> {
        let file = self.file_metadata(id, context).await?;
        if shortcut_mime(&file.mime_type) {
            let target = self.shortcut_target(&file, context).await?;
            self.folder_target(&file, &target, context, operation)
                .await?;
            Ok((target, file.resource_key))
        } else {
            self.check_folder(&file)?;
            let key = file.resource_key.clone();
            Ok((file, key))
        }
    }

    async fn list_catalog(
        &self,
        root: &ObjectRef,
        cursor: Option<&str>,
    ) -> Result<ListPage, BackendError> {
        let page = self
            .client
            .list_drives(cursor)
            .await
            .map_err(|err| backend_error(err, root, "list_names"))?;
        let entries = page
            .drives
            .into_iter()
            .map(|drive| {
                if !actual_id(&drive.id) {
                    return Err(invalid_data(
                        "Google Drive catalog contains an invalid drive ID",
                    ));
                }
                let path_component = drive_path_component(&drive.name);
                Ok(ListedEntry::NameOnly(EntryNameOnly {
                    object_ref: self.child_ref(
                        root,
                        drive.id,
                        child_display_path(&root.display_path, &path_component),
                        None,
                        None,
                    ),
                    name: drive.name,
                    is_dir: true,
                    is_type_known: true,
                    is_symlink: false,
                    is_inaccessible: false,
                }))
            })
            .collect::<Result<_, _>>()?;
        Ok(ListPage {
            entries,
            next_cursor: list_cursor(page.next_page_token),
        })
    }

    // Drive permits duplicate names and does not offer a conditional create by name.
    // Only a complete, unambiguous observation can inform conflict policy; it is not a lock.
    async fn named_child(
        &self,
        context: &ObjectRef,
        parent: FileAccess<'_>,
        name: &str,
        drive_id: Option<&str>,
    ) -> Result<Option<DriveFile>, BackendError> {
        let query = format!(
            "{} and name = {}",
            children_query(parent.id),
            q_literal(name)
        );
        let mut tokens = HashSet::new();
        let mut token = None::<String>;
        let mut found = None;
        loop {
            let page = self
                .client
                .list_children(&query, token.as_deref(), drive_id, parent)
                .await
                .map_err(|err| backend_error(err, context, "list_names"))?;
            if page.incomplete_search {
                return Err(invalid_data("Google Drive returned an incomplete listing"));
            }
            for file in page.files {
                if !actual_id(&file.id)
                    || file.id == parent.id
                    || file.name != name
                    || drive_id.is_some_and(|id| file.drive_id.as_deref() != Some(id))
                {
                    return Err(invalid_data(
                        "Google Drive returned an invalid child listing",
                    ));
                }
                if found.replace(file).is_some() {
                    return Err(invalid_data(
                        "Google Drive returned an ambiguous child listing",
                    ));
                }
            }
            let Some(next) = page.next_page_token.filter(|next| !next.is_empty()) else {
                return Ok(found);
            };
            if !tokens.insert(next.clone()) {
                return Err(invalid_data("Google Drive repeated a listing page token"));
            }
            token = Some(next);
        }
    }

    async fn move_metadata(
        &self,
        id: &str,
        context: &ObjectRef,
    ) -> Result<DriveFile, BackendError> {
        self.move_metadata_for(access_for(context, id), context, "move")
            .await
    }

    async fn move_metadata_for(
        &self,
        access: FileAccess<'_>,
        context: &ObjectRef,
        operation: &'static str,
    ) -> Result<DriveFile, BackendError> {
        let id = access.id;
        self.check_file_id(id)?;
        let mut file: DriveFile = self
            .client
            .file_metadata(access, MOVE_METADATA_FIELDS)
            .await
            .map_err(|err| backend_error(err, context, operation))?;
        if !move_id(&file.id) || (id != ROOT_ALIAS && file.id != id) || file.trashed {
            return Err(invalid_data("Google Drive returned invalid move metadata"));
        }
        retain_key(&mut file, access);
        Ok(file)
    }

    async fn move_parent(
        &self,
        access: FileAccess<'_>,
        context: &ObjectRef,
    ) -> Result<(DriveFile, Option<String>), BackendError> {
        let file = self.move_metadata_for(access, context, "move").await?;
        if shortcut_mime(&file.mime_type) {
            let target = self
                .move_metadata_for(shortcut_target_access(&file)?, context, "move")
                .await?;
            self.folder_target(&file, &target, context, "move").await?;
            Ok((target, file.resource_key))
        } else {
            let key = file.resource_key.clone();
            Ok((file, key))
        }
    }

    // Walk single-parent folder ancestry to a verified root or common ancestor.
    // Missing driveId alone does not establish My Drive membership; the walk also checks cycles.
    async fn check_folder_ancestry(
        &self,
        start: &DriveFile,
        source_id: &str,
        expected_drive_id: Option<&str>,
        context: &ObjectRef,
        checked: &mut HashSet<String>,
        operation: &'static str,
    ) -> Result<(), BackendError> {
        let mut folder = Cow::Borrowed(start);
        let mut chain = HashSet::new();
        let contained = || BackendError::Unsupported {
            operation: Self::DIRECTORY_CONTAINMENT_OPERATION,
        };
        loop {
            if folder.mime_type != FOLDER_MIME_TYPE
                || folder.drive_id.as_deref() != expected_drive_id
            {
                return Err(invalid_data(
                    "Google Drive parent is not a folder in the same drive",
                ));
            }
            if folder.id == source_id {
                return Err(contained());
            }
            if checked.contains(&folder.id) {
                break;
            }
            if !chain.insert(folder.id.clone()) {
                return Err(invalid_data(
                    "Google Drive folder has a cyclic parent chain",
                ));
            }
            let parent = single_parent(&folder)?;
            if parent == source_id {
                return Err(contained());
            }
            if checked.contains(parent) {
                break;
            }
            folder = Cow::Owned(
                self.move_metadata_for(access_for(context, parent), context, operation)
                    .await?,
            );
        }
        checked.extend(chain);
        Ok(())
    }

    async fn move_siblings(
        &self,
        context: &ObjectRef,
        parent: FileAccess<'_>,
        source: &DriveFile,
    ) -> Result<Vec<(String, String)>, BackendError> {
        let query = children_query(parent.id);
        let mut tokens = HashSet::new();
        let mut ids = HashSet::new();
        let mut token = None;
        let mut siblings = Vec::new();
        loop {
            let page = self
                .client
                .list_files_with_fields(
                    Some(&query),
                    token.as_deref(),
                    source.drive_id.as_deref(),
                    MOVE_FIELDS,
                    Some(parent),
                )
                .await
                .map_err(|err| backend_error(err, context, "list_names"))?;
            if page.incomplete_search {
                return Err(invalid_data("Google Drive returned an incomplete listing"));
            }
            for file in page.files {
                if !matches_child(&file, parent.id, &file.name)
                    || file.drive_id != source.drive_id
                    || !ids.insert(file.id.clone())
                {
                    return Err(invalid_data(
                        "Google Drive returned an invalid child listing",
                    ));
                }
                if file.id != source.id {
                    siblings.push((listed_name(&file, &file.name).into_owned(), file.name));
                } else if source.parents != file.parents || source.name != file.name {
                    return Err(invalid_data(
                        "Google Drive move source changed during listing",
                    ));
                }
            }
            let Some(next) = page.next_page_token.filter(|token| !token.is_empty()) else {
                return Ok(siblings);
            };
            if !tokens.insert(next.clone()) {
                return Err(invalid_data("Google Drive repeated a listing page token"));
            }
            token = Some(next);
        }
    }

    async fn upload_target(
        &self,
        dst: &ObjectRef,
        folder: &DriveFile,
        name: &str,
        existing_id: Option<&str>,
        policy: ConflictResolution,
    ) -> Result<(String, Option<DriveFile>), BackendError> {
        let conflict = || BackendError::Conflict {
            object: Box::new(dst.clone()),
        };
        let parent = folder.id.as_str();
        if let Some(id) = existing_id {
            let access = access_for(dst, id);
            let mut file: DriveFile = self
                .client
                .file_metadata(access, WRITE_FIELDS)
                .await
                .map_err(|err| backend_error(err, dst, "write"))?;
            if !matches_child(&file, parent, name) || file.id != id {
                return Err(invalid_data(
                    "Google Drive upload target no longer matches its identity",
                ));
            }
            if matches!(policy, ConflictResolution::Overwrite) && binary_mime(&file.mime_type) {
                retain_key(&mut file, access);
                return Ok((file.name.clone(), Some(file)));
            }
            if !matches!(policy, ConflictResolution::Rename) {
                return Err(conflict());
            }
        }

        let drive_id = folder.drive_id.as_deref();
        if existing_id.is_none()
            && self
                .named_child(dst, folder.access(), name, drive_id)
                .await?
                .is_none()
        {
            return Ok((name.to_owned(), None));
        }

        if !matches!(policy, ConflictResolution::Rename) {
            // Fail and Skip report a conflict, as do overwrites without a verified binary ID.
            return Err(conflict());
        }
        let (base, extension) = split_extension(name);
        for number in 1..=u32::MAX {
            let candidate = format!("{base} ({number}){extension}");
            if self
                .named_child(dst, folder.access(), &candidate, drive_id)
                .await?
                .is_none()
            {
                return Ok((candidate, None));
            }
        }
        Err(conflict())
    }
}

#[async_trait]
impl BackendAdapter for GoogleDriveAdapter {
    fn encode_path_component(&self, name: &str) -> String {
        drive_path_component(name)
    }

    fn decode_path_component(&self, component: &str) -> Result<String, BackendError> {
        decode_drive_path_component(component)
            .ok_or_else(|| invalid_data("invalid Google Drive path component"))
    }

    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let display_name = if self.shared_drives {
            SHARED_DRIVES_NAME
        } else {
            let root = self.object_ref(ROOT_ALIAS.into(), None, String::new());
            self.file_metadata(ROOT_ALIAS, &root).await?;
            "Google Drive"
        };
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: display_name.into(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let id = self.object_id(dir)?;
        if id == SHARED_DRIVE_CATALOG_ROOT_ID {
            let raw = cursor.as_ref().map(|cursor| cursor.0.as_str());
            return self.list_catalog(dir, raw).await;
        }
        let bound = cursor
            .as_ref()
            .map(|cursor| decode_drive_cursor(&cursor.0))
            .transpose()?;
        if bound.as_ref().is_some_and(|bound| bound.logical != id) {
            return Err(invalid_data(
                "Google Drive listing cursor does not match folder",
            ));
        }
        // Re-resolve shortcuts on each page. The cursor binds IDs, not resource keys.
        let (folder, logical_key) = if id == ROOT_ALIAS {
            (None, None)
        } else {
            let (folder, key) = self.exact_folder(id, dir, "list_names").await?;
            (Some(folder), key)
        };
        let parent = folder
            .as_ref()
            .map_or_else(|| object_access(dir), DriveFile::access);
        let drive_id = folder
            .as_ref()
            .and_then(|folder| folder.drive_id.as_deref());
        if bound
            .as_ref()
            .is_some_and(|bound| bound.physical != parent.id || bound.drive.as_deref() != drive_id)
        {
            return Err(invalid_data("Google Drive folder changed during listing"));
        }
        let query = children_query(parent.id);
        let page = self
            .client
            .list_children(
                &query,
                bound.as_ref().map(|bound| bound.token.as_str()),
                drive_id,
                parent,
            )
            .await
            .map_err(|err| backend_error(err, dir, "list_names"))?;
        if page.incomplete_search {
            return Err(invalid_data("Google Drive returned an incomplete listing"));
        }
        let entries = map_drive_children(
            self,
            dir,
            page.files,
            drive_id,
            logical_key.as_deref().or(object_access(dir).key),
        )?;
        Ok(ListPage {
            entries,
            next_cursor: encode_drive_cursor(id, parent.id, drive_id, page.next_page_token)?,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let id = self.object_id(object)?;
        if id == SHARED_DRIVE_CATALOG_ROOT_ID {
            return Ok(MetadataResult {
                level: MetadataLevel::L1,
                is_dir: true,
                is_type_known: true,
                size: None,
                mtime: None,
                ctime: None,
                content_type: Some(FOLDER_MIME_TYPE.into()),
                etag: None,
            });
        }
        let file = self.file_metadata(id, object).await?;
        let is_shortcut = shortcut_mime(&file.mime_type);
        // Stat still describes an existing alias when its content is unavailable.
        let target = if is_shortcut {
            match self.shortcut_target(&file, object).await {
                Ok(target) => {
                    let valid = if target.mime_type == FOLDER_MIME_TYPE {
                        self.folder_target(&file, &target, object, "stat")
                            .await
                            .is_ok()
                    } else {
                        self.check_shortcut_content(&target, object).is_ok()
                    };
                    valid.then_some(target)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let content = if is_shortcut {
            target.as_ref()
        } else {
            Some(&file)
        };
        let export = content.and_then(|file| workspace_export(&file.mime_type));
        let (size, mtime) = content_metadata(&file, content, export.is_some());
        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: content.is_some_and(|file| file.mime_type == FOLDER_MIME_TYPE),
            is_type_known: true,
            size,
            mtime,
            ctime: None,
            content_type: Some(match export {
                Some((mime, _)) => mime.into(),
                None => content.unwrap_or(&file).mime_type.clone(),
            }),
            etag: None,
        })
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        _level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        self.stat(object).await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        let id = self.object_id(object)?;
        if id == ROOT_ALIAS {
            return Ok(StableId(self.file_metadata(id, object).await?.id));
        }
        Ok(object.key.stable_id.clone())
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_rename: true,
            can_range_read: true,
            can_trash: true,
            can_permanently_delete: false,
            ..CapabilitySet::default()
        }
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let id = self.object_id(object)?;
        let file = self.file_metadata(id, object).await?;
        let file = if shortcut_mime(&file.mime_type) {
            let target = self.shortcut_target(&file, object).await?;
            self.check_shortcut_content(&target, object)?;
            target
        } else {
            file
        };
        let mime_type = file.mime_type.trim();
        if mime_type.eq_ignore_ascii_case(FOLDER_MIME_TYPE) {
            return Err(BackendError::Unsupported {
                operation: "read Google Drive folders",
            });
        }
        if mime_type.is_empty() {
            return Err(invalid_data("Google Drive metadata has no MIME type"));
        }

        let map_error = |err| backend_error(err, object, "read");
        let (body, content_length, content_range) = if native_mime(mime_type) {
            let (export_mime, _) =
                workspace_export(mime_type).ok_or(BackendError::Unsupported {
                    operation: "read unsupported Google Drive native file types",
                })?;
            if range.is_some() {
                return Err(BackendError::Unsupported {
                    operation: "range read Google Workspace exports",
                });
            }
            if !file
                .capabilities
                .as_ref()
                .is_some_and(|caps| caps.can_download == Some(true))
            {
                return Err(BackendError::PermissionDenied {
                    object: Box::new(object.clone()),
                    operation: "read",
                });
            }
            let (body, content_length) = self
                .client
                .export_file(file.access(), export_mime)
                .await
                .map_err(map_error)?;
            (body, content_length, None)
        } else if let Some(range) = range {
            let (body, actual) = self
                .client
                .download_file_range(file.access(), range)
                .await
                .map_err(map_error)?;
            (body, actual.length, Some(actual))
        } else {
            let (body, content_length) = self
                .client
                .download_file(file.access())
                .await
                .map_err(map_error)?;
            (body, content_length, None)
        };
        Ok(media_handle(body, content_length, content_range))
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let length = data.len() as u64;
        self.write_from_reader(
            dst,
            Box::pin(io::Cursor::new(data)),
            Some(length),
            on_conflict,
        )
        .await
        .map(|outcome| outcome.ticket)
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        self.check_backend(dst)?;
        let length = content_length.ok_or(BackendError::Unsupported {
            operation: "upload to Google Drive without a known length",
        })?;
        let id = dst.key.stable_id.0.as_str();
        let existing_id = if id.starts_with("pending:") {
            None
        } else {
            if !actual_id(id) {
                return Err(invalid_data("invalid Google Drive upload target ID"));
            }
            Some(id)
        };
        // Only the final component is a name; neither the display parent path nor the
        // pending ID can address a Drive object. Listed targets use escaped components.
        let component = dst.display_path.rsplit('/').next().unwrap_or_default();
        let name = self.decode_path_component(component)?;
        if existing_id.is_none() {
            validate_name(&name, false)?;
        }
        let parent_id = dst
            .parent_stable_id
            .as_ref()
            .ok_or_else(|| invalid_data("Google Drive upload requires an exact parent ID"))?;
        let (folder, _) = self.exact_folder(&parent_id.0, dst, "write").await?;
        let parent = folder.id.as_str();
        let (name, existing) = self
            .upload_target(dst, &folder, &name, existing_id, on_conflict)
            .await?;
        let file = self
            .client
            .upload(
                folder.access(),
                &name,
                existing.as_ref().map(DriveFile::access),
                reader,
                length,
            )
            .await
            .map_err(|err| backend_error(err, dst, "write"))?;
        if !matches_child(&file, parent, &name)
            || existing.is_some_and(|existing| file.id != existing.id)
            || !binary_mime(&file.mime_type)
            || file.size.as_deref().and_then(decimal) != Some(length)
        {
            return Err(invalid_data(
                "Google Drive returned invalid uploaded file metadata",
            ));
        }
        Ok(WriteOutcome {
            ticket: OperationTicket {
                id: TicketId(self.ticket_counter.fetch_add(1, Ordering::Relaxed)),
                kind: OperationKind::Copy,
            },
            stable_id: Some(StableId(file.id)),
            etag: None,
        })
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let id = self.object_id(parent)?;
        validate_name(name, true)?;
        let (folder, logical_key) = self.exact_folder(id, parent, "mkdir").await?;
        let exact_id = folder.id.as_str();
        let path_component = drive_path_component(name);
        let display_path = child_display_path(&parent.display_path, &path_component);
        if let Some(occupied) = self
            .named_child(parent, folder.access(), name, folder.drive_id.as_deref())
            .await?
        {
            return Err(BackendError::Conflict {
                object: Box::new(self.child_ref(
                    parent,
                    occupied.id,
                    display_path,
                    occupied.resource_key,
                    logical_key.as_deref(),
                )),
            });
        }
        let file = self
            .client
            .create_folder(folder.access(), name)
            .await
            .map_err(|err| backend_error(err, parent, "mkdir"))?;
        if !matches_child(&file, exact_id, name) || file.mime_type != FOLDER_MIME_TYPE {
            return Err(invalid_data(
                "Google Drive returned invalid folder metadata",
            ));
        }
        Ok(self.child_ref(
            parent,
            file.id,
            display_path,
            file.resource_key,
            logical_key.as_deref(),
        ))
    }

    async fn copy(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported { operation: "copy" })
    }

    fn object_ref_for_child(
        &self,
        parent: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.object_id(parent)?;
        let path = child_display_path(&parent.display_path, &drive_path_component(name));
        let pending = format!("pending:{}:{path}", self.backend_id.0);
        Ok(Some(self.child_ref(
            parent,
            pending,
            path,
            None,
            object_access(parent).key,
        )))
    }

    fn rename_destination(
        &self,
        source: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.object_id(source)?;
        validate_name(name, false)?;
        Ok(Some(ObjectRef {
            display_path: child_display_path(
                parent_path(&source.display_path),
                &drive_path_component(name),
            ),
            ..source.clone()
        }))
    }

    fn move_preserves_stable_ids(&self) -> bool {
        true
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        let component = basename(&dst.display_path);
        let name = self.decode_path_component(component)?;
        let name = (component != basename(&src.display_path)).then_some(name.as_str());
        self.move_with_identity(
            src,
            dst,
            ExactMoveOptions {
                name,
                on_conflict: options.on_conflict,
                expected_name: None,
            },
        )
        .await?;
        Ok(OperationTicket {
            id: TicketId(self.ticket_counter.fetch_add(1, Ordering::Relaxed)),
            kind: OperationKind::Move,
        })
    }

    async fn move_with_identity(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        ExactMoveOptions {
            expected_name,
            name,
            on_conflict,
        }: ExactMoveOptions<'_>,
    ) -> Result<Option<ExactMove>, BackendError> {
        self.move_with_identity_inner(
            src,
            dst,
            ExactMoveOptions {
                expected_name,
                name,
                on_conflict,
            },
        )
        .await
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        let file_id = self.object_id(object)?;
        match mode {
            DeleteMode::Trash
                if matches!(file_id, ROOT_ALIAS | SHARED_DRIVE_CATALOG_ROOT_ID)
                    || (self.shared_drives
                        && object
                            .parent_stable_id
                            .as_ref()
                            .is_some_and(|parent| parent.0 == SHARED_DRIVE_CATALOG_ROOT_ID)) =>
            {
                return Err(BackendError::Unsupported {
                    operation: "trash Drive root",
                });
            }
            DeleteMode::Trash => self
                .client
                .trash(object_access(object), parent_access(object))
                .await
                .map_err(|err| backend_error(err, object, "trash"))?,
            DeleteMode::Permanent => {
                return Err(BackendError::Unsupported {
                    operation: "permanent delete",
                });
            }
        }
        Ok(OperationTicket {
            id: TicketId(self.ticket_counter.fetch_add(1, Ordering::Relaxed)),
            kind: OperationKind::Delete,
        })
    }
}

fn list_cursor(token: Option<String>) -> Option<ListCursor> {
    token.filter(|token| !token.is_empty()).map(ListCursor)
}

/// Opaque pagination cursor for Drive file listings. It binds the logical folder ID
/// seen by the caller to the resolved physical folder and drive so a retargeted
/// shortcut cannot reuse a stale page token. The catalog cursor stays a raw token.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DriveFileCursor {
    #[serde(rename = "l")]
    logical: String,
    #[serde(rename = "p")]
    physical: String,
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    drive: Option<String>,
    #[serde(rename = "t")]
    token: String,
}

fn encode_drive_cursor(
    logical: &str,
    physical: &str,
    drive: Option<&str>,
    token: Option<String>,
) -> Result<Option<ListCursor>, BackendError> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    let cursor = DriveFileCursor {
        logical: logical.to_owned(),
        physical: physical.to_owned(),
        drive: drive.map(str::to_owned),
        token,
    };
    serde_json::to_string(&cursor)
        .map(ListCursor)
        .map(Some)
        .map_err(|_| invalid_data("could not encode Google Drive listing cursor"))
}

fn decode_drive_cursor(cursor: &str) -> Result<DriveFileCursor, BackendError> {
    let bound: DriveFileCursor =
        serde_json::from_str(cursor).map_err(|_| invalid_data("invalid Drive listing cursor"))?;
    if bound.token.is_empty()
        || !(bound.logical == ROOT_ALIAS || actual_id(&bound.logical))
        || !(bound.physical == ROOT_ALIAS || actual_id(&bound.physical))
        || bound
            .drive
            .as_deref()
            .is_some_and(|drive| !actual_id(drive))
    {
        return Err(invalid_data("invalid Drive listing cursor"));
    }
    Ok(bound)
}

fn map_drive_children(
    adapter: &GoogleDriveAdapter,
    dir: &ObjectRef,
    files: Vec<DriveFile>,
    drive_id: Option<&str>,
    parent_key: Option<&str>,
) -> Result<Vec<ListedEntry>, BackendError> {
    files
        .into_iter()
        .map(|mut file| {
            if !actual_id(&file.id)
                || drive_id.is_some_and(|id| file.drive_id.as_deref() != Some(id))
            {
                return Err(invalid_data(
                    "Google Drive listing contains an invalid file or drive ID",
                ));
            }
            let is_shortcut = shortcut_mime(&file.mime_type);
            let export = workspace_export(&file.mime_type);
            let (size, mtime) =
                content_metadata(&file, (!is_shortcut).then_some(&file), export.is_some());
            file.name = listed_name(&file, &file.name).into_owned();
            let is_dir = display_mime(&file) == Some(FOLDER_MIME_TYPE);
            let display_path =
                child_display_path(&dir.display_path, &drive_path_component(&file.name));
            let name = EntryNameOnly {
                object_ref: adapter.child_ref(
                    dir,
                    file.id,
                    display_path,
                    file.resource_key,
                    parent_key,
                ),
                name: file.name,
                is_dir,
                is_type_known: true,
                is_symlink: is_shortcut,
                is_inaccessible: false,
            };
            Ok(ListedEntry::WithMeta(EntryWithMeta {
                name,
                size,
                mtime,
                ctime: None,
            }))
        })
        .collect()
}

fn q_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn children_query(parent: &str) -> String {
    format!("{} in parents and trashed = false", q_literal(parent))
}

fn drive_path_component(name: &str) -> String {
    if name.is_empty() {
        return "%EMPTY".into();
    }
    let dot_segment = matches!(name, "." | "..");
    let mut component = String::with_capacity(name.len());
    for character in name.chars() {
        if matches!(character, '/' | '\\' | '%') || character.is_control() || dot_segment {
            let mut encoded = [0; 4];
            for byte in character.encode_utf8(&mut encoded).bytes() {
                component.push('%');
                component.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
                component.push(char::from(b"0123456789ABCDEF"[(byte & 0x0F) as usize]));
            }
        } else {
            component.push(character);
        }
    }
    component
}

fn decode_drive_path_component(component: &str) -> Option<String> {
    if component == "%EMPTY" {
        return Some(String::new());
    }
    let mut decoded = Vec::with_capacity(component.len());
    let mut bytes = component.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            byte
        });
    }
    let name = String::from_utf8(decoded).ok()?;
    // Reject alternate spellings as well as raw separators and dot segments.
    (drive_path_component(&name) == component).then_some(name)
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

fn split_extension(name: &str) -> (&str, &str) {
    name.rsplit_once('.')
        .filter(|(base, _)| !base.is_empty())
        .map_or((name, ""), |(base, _)| (base, &name[base.len()..]))
}

fn media_handle(
    body: super::DriveStream,
    content_length: Option<u64>,
    content_range: Option<ByteRange>,
) -> ReadHandle {
    let body = body.map_err(|error| {
        let kind = match error {
            DriveError::Timeout => io::ErrorKind::TimedOut,
            DriveError::InvalidMediaResponse | DriveError::ExportTooLarge => {
                io::ErrorKind::InvalidData
            }
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    });
    ReadHandle {
        stream: Box::pin(StreamReader::new(body)),
        content_length,
        content_range,
    }
}

// files.update interprets parent parameters as comma-separated lists.
fn move_id(id: &str) -> bool {
    actual_id(id) && !id.contains(',')
}

fn single_parent(file: &DriveFile) -> Result<&str, BackendError> {
    match file.parents.as_deref() {
        Some([parent]) if move_id(parent) && parent != &file.id => Ok(parent),
        _ => Err(invalid_data("Google Drive move requires one actual parent")),
    }
}

fn shortcut_target_access(shortcut: &DriveFile) -> Result<FileAccess<'_>, BackendError> {
    if shortcut.trashed {
        return Err(invalid_data("Google Drive shortcut is trashed"));
    }
    let invalid = || invalid_data("Google Drive shortcut has no valid target ID");
    let details = shortcut.shortcut_details.as_ref().ok_or_else(invalid)?;
    let id = details
        .target_id
        .as_deref()
        .filter(|id| actual_id(id) && !id.chars().any(char::is_whitespace) && *id != shortcut.id)
        .ok_or_else(invalid)?;
    Ok(FileAccess {
        id,
        key: details.target_resource_key.as_deref(),
    })
}

fn display_mime(file: &DriveFile) -> Option<&str> {
    // A shortcut's target MIME hint is for presentation only.
    if shortcut_mime(&file.mime_type) {
        file.shortcut_details
            .as_ref()
            .and_then(|details| details.target_mime_type.as_deref())
    } else {
        Some(&file.mime_type)
    }
}

fn listed_name<'a>(file: &DriveFile, name: &'a str) -> std::borrow::Cow<'a, str> {
    if let Some((_, suffix)) = display_mime(file).and_then(workspace_export) {
        if !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(&suffix[1..]))
        {
            return format!("{name}{suffix}").into();
        }
    }
    name.into()
}

fn child_display_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn validate_name(name: &str, allow_slash: bool) -> Result<(), BackendError> {
    if matches!(name, "" | "." | "..")
        || (!allow_slash && name.contains('/'))
        || name.chars().any(char::is_control)
    {
        return Err(invalid_data("invalid Google Drive child name"));
    }
    Ok(())
}

fn actual_id(id: &str) -> bool {
    !matches!(id, ROOT_ALIAS | SHARED_DRIVE_CATALOG_ROOT_ID) && validate_file_id(id).is_ok()
}

fn matches_child(file: &DriveFile, parent: &str, name: &str) -> bool {
    actual_id(&file.id)
        && file.id != parent
        && file.name == name
        && !file.trashed
        && file
            .parents
            .as_deref()
            .is_some_and(|parents| parents == [parent])
}

fn shortcut_mime(mime: &str) -> bool {
    mime.trim().eq_ignore_ascii_case(SHORTCUT_MIME_TYPE)
}

fn binary_mime(mime: &str) -> bool {
    let mime = mime.trim();
    !native_mime(mime) && mime.parse::<mime_guess::Mime>().is_ok()
}

// Map Workspace MIME types to their export MIME type and filename suffix.
fn workspace_export(mime: &str) -> Option<(&'static str, &'static str)> {
    let mime = mime.trim();
    if mime.eq_ignore_ascii_case("application/vnd.google-apps.document") {
        Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ".docx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.spreadsheet") {
        Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".xlsx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.presentation") {
        Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ".pptx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.drawing") {
        Some(("image/svg+xml", ".svg"))
    } else {
        None
    }
}

fn content_metadata(
    alias: &DriveFile,
    content: Option<&DriveFile>,
    is_export: bool,
) -> (Option<u64>, Option<std::time::SystemTime>) {
    // The native size does not describe the export and must not trigger ranged transfers.
    let size = if is_export {
        None
    } else {
        content
            .and_then(|file| file.size.as_deref())
            .and_then(decimal)
    };
    let mtime = content
        .unwrap_or(alias)
        .modified_time
        .as_deref()
        .and_then(|mtime| DateTime::parse_from_rfc3339(mtime).ok())
        .map(Into::into);
    (size, mtime)
}

fn invalid_data(message: &'static str) -> BackendError {
    BackendError::Internal(Box::new(io::Error::new(
        io::ErrorKind::InvalidData,
        message,
    )))
}

fn backend_error(error: DriveError, object: &ObjectRef, operation: &'static str) -> BackendError {
    match error {
        DriveError::InvalidToken
        | DriveError::TokenUnavailable
        | DriveError::Status(StatusCode::UNAUTHORIZED) => {
            BackendError::Auth(AuthErrorDetail {
                message: error.to_string(),
                // Unauthorized does not distinguish expiration from revocation or other failures.
                is_token_expired: false,
            })
        }
        DriveError::Status(StatusCode::FORBIDDEN) => BackendError::PermissionDenied {
            object: Box::new(object.clone()),
            operation,
        },
        DriveError::Status(StatusCode::NOT_FOUND | StatusCode::GONE) => BackendError::NotFound {
            object: Box::new(object.clone()),
        },
        DriveError::Timeout | DriveError::Transport => BackendError::Network(NetworkErrorDetail {
            message: error.to_string(),
            is_timeout: error == DriveError::Timeout,
        }),
        DriveError::Status(status)
            if status.is_server_error()
                || matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                ) =>
        {
            BackendError::Network(NetworkErrorDetail {
                message: error.to_string(),
                is_timeout: matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT
                ),
            })
        }
        // DriveError never retains server bodies, request URLs or Authorization headers.
        _ => BackendError::Internal(Box::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_drive_path_component, drive_path_component};
    use std::collections::HashSet;

    #[test]
    fn drive_path_components_round_trip_without_collisions() {
        let mut components = HashSet::new();
        for name in [
            "Sales/EMEA",
            "Sales%2FEMEA",
            "Sales%252FEMEA",
            "Sales%2fEMEA",
            "",
            "%EMPTY",
            ".",
            "..",
            "%2E",
            ".hello",
            "report.pdf",
            "Ops\\Tokyo",
            "Ops%5CTokyo",
            "日本語🗺",
            "line\n",
            "line%0A",
            "\u{0085}",
            "%C2%85",
            "\0",
        ] {
            let component = drive_path_component(name);
            assert_eq!(
                decode_drive_path_component(&component).as_deref(),
                Some(name)
            );
            assert!(components.insert(component));
        }
        for invalid in [
            "", ".", "..", "/", "\\", "\n", "%", "%0", "%ZZ", "%FF", "%2f", "%41", "%2Ex",
            "%EMPTYx",
        ] {
            assert_eq!(decode_drive_path_component(invalid), None, "{invalid:?}");
        }
    }
}
