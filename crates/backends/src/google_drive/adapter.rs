use super::oauth::DriveScope;
use super::{
    decimal, native_mime, validate_file_id, DriveClient, DriveError, DriveFile, FOLDER_MIME_TYPE,
    MOVE_FIELDS, SHORTCUT_MIME_TYPE,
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
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::operation::{
    ExactMove, MoveEndpoint, OperationKind, OperationTicket, TicketId, WriteOutcome,
};
use iris_core_domain::types::options::{
    ConflictResolution, CopyOptions, DeleteMode, ExactMoveOptions, MoveOptions,
};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use reqwest::StatusCode;
use std::{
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

/// Browsing, L1 metadata, binary transfers, Workspace exports, and folder creation for Drive.
/// Object references use Drive file IDs; `root` also addresses My Drive's root.
pub struct GoogleDriveAdapter {
    client: Arc<DriveClient>,
    shared_drives: bool,
    backend_id: BackendId,
    ticket_counter: AtomicU64,
}

impl GoogleDriveAdapter {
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
            local_path_is_lossy: false,
        }
    }

    fn child_entry(
        &self,
        parent: &ObjectRef,
        id: String,
        name: String,
        is_dir: bool,
    ) -> EntryNameOnly {
        let path_component = drive_path_component(&name);
        self.child_entry_with_component(parent, id, name, is_dir, &path_component)
    }

    fn child_entry_with_component(
        &self,
        parent: &ObjectRef,
        id: String,
        name: String,
        is_dir: bool,
        path_component: &str,
    ) -> EntryNameOnly {
        let display_path = child_display_path(&parent.display_path, path_component);
        EntryNameOnly {
            object_ref: self.object_ref(id, Some(parent.key.stable_id.clone()), display_path),
            name,
            is_dir,
            is_symlink: false,
            is_inaccessible: false,
        }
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
        self.check_file_id(id)?;
        let file = self
            .client
            .metadata(id)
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
        Ok(file)
    }

    // Resolve exactly one hop, only for content. Callers retain the alias ObjectRef.
    async fn shortcut_target(
        &self,
        shortcut: &DriveFile,
        alias: &ObjectRef,
    ) -> Result<DriveFile, BackendError> {
        let id = shortcut
            .shortcut_details
            .as_ref()
            .and_then(|details| details.target_id.as_deref())
            .filter(|id| {
                actual_id(id) && !id.chars().any(char::is_whitespace) && *id != shortcut.id
            })
            .ok_or_else(|| invalid_data("Google Drive shortcut has no valid target ID"))?;
        if shortcut.trashed {
            return Err(invalid_data("Google Drive shortcut is trashed"));
        }
        // Request no resource keys. Drive must grant this account direct access to the target.
        let target = self.file_metadata(id, alias).await?;
        if target.trashed {
            return Err(invalid_data("Google Drive shortcut target is trashed"));
        }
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
                object: alias.clone(),
                operation: "read",
            });
        }
        Ok(target)
    }

    async fn exact_parent_id(&self, id: &str) -> Result<String, BackendError> {
        self.check_file_id(id)?;
        if id == ROOT_ALIAS {
            // Drive reports the canonical ID (not "root") in a child's parents.
            let root = self.object_ref(ROOT_ALIAS.into(), None, String::new());
            return Ok(self.file_metadata(id, &root).await?.id);
        }
        Ok(id.to_owned())
    }

    async fn listing_drive_id(
        &self,
        folder_id: &str,
        context: &ObjectRef,
    ) -> Result<Option<String>, BackendError> {
        if !self.shared_drives {
            return Ok(None);
        }
        let folder = self.file_metadata(folder_id, context).await?;
        if folder.mime_type != FOLDER_MIME_TYPE {
            return Err(invalid_data("Google Drive listing target is not a folder"));
        }
        let drive_id = folder
            .drive_id
            .filter(|id| actual_id(id))
            .ok_or_else(|| invalid_data("Google Drive folder has no valid Shared Drive ID"))?;
        Ok(Some(drive_id))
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
                Ok(ListedEntry::NameOnly(self.child_entry_with_component(
                    root,
                    drive.id,
                    drive.name,
                    true,
                    &path_component,
                )))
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
        parent: &str,
        name: &str,
        drive_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        let query = format!("{} and name = {}", children_query(parent), q_literal(name));
        let mut tokens = HashSet::new();
        let mut token = None::<String>;
        let mut found = None;
        loop {
            let page = self
                .client
                .list_files(Some(&query), token.as_deref(), drive_id)
                .await
                .map_err(|err| backend_error(err, context, "list_names"))?;
            if page.incomplete_search {
                return Err(invalid_data("Google Drive returned an incomplete listing"));
            }
            for file in page.files {
                if !actual_id(&file.id)
                    || file.id == parent
                    || file.name != name
                    || drive_id.is_some_and(|id| file.drive_id.as_deref() != Some(id))
                {
                    return Err(invalid_data(
                        "Google Drive returned an invalid child listing",
                    ));
                }
                if found.replace(file.id).is_some() {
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
        self.check_file_id(id)?;
        let file = self
            .client
            .move_metadata(id)
            .await
            .map_err(|err| backend_error(err, context, "move"))?;
        if !move_id(&file.id) || (id != ROOT_ALIAS && file.id != id) || file.trashed {
            return Err(invalid_data("Google Drive returned invalid move metadata"));
        }
        Ok(file)
    }

    // Missing driveId alone does not establish My Drive membership: a folder might
    // be shared from another user's My Drive. The exact walk also checks for cycles.
    async fn check_move_parent(
        &self,
        start: &str,
        source: &DriveFile,
        context: &ObjectRef,
        checked: &mut HashSet<String>,
    ) -> Result<(), BackendError> {
        let mut id = start.to_owned();
        let mut chain = HashSet::new();
        while !checked.contains(&id) {
            if id == source.id || !chain.insert(id.clone()) {
                return Err(invalid_data("Google Drive move has a cyclic parent chain"));
            }
            let folder = self.move_metadata(&id, context).await?;
            if folder.mime_type != FOLDER_MIME_TYPE || folder.drive_id != source.drive_id {
                return Err(invalid_data(
                    "Google Drive move parent is not a folder in the same drive",
                ));
            }
            id = single_parent(&folder)?.to_owned();
        }
        checked.extend(chain);
        Ok(())
    }

    async fn move_siblings(
        &self,
        context: &ObjectRef,
        parent: &str,
        source: &DriveFile,
    ) -> Result<Vec<(String, String)>, BackendError> {
        let query = children_query(parent);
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
                )
                .await
                .map_err(|err| backend_error(err, context, "list_names"))?;
            if page.incomplete_search {
                return Err(invalid_data("Google Drive returned an incomplete listing"));
            }
            for file in page.files {
                if !matches_child(&file, parent, &file.name)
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

    async fn upload_target<'a>(
        &self,
        dst: &'a ObjectRef,
        parent: &str,
        name: &str,
        existing_id: Option<&'a str>,
        policy: ConflictResolution,
    ) -> Result<(String, Option<&'a str>), BackendError> {
        let conflict = || BackendError::Conflict {
            object: dst.clone(),
        };
        if let Some(id) = existing_id {
            let file = self
                .client
                .write_metadata(id)
                .await
                .map_err(|err| backend_error(err, dst, "write"))?;
            if !matches_child(&file, parent, name) || file.id != id {
                return Err(invalid_data(
                    "Google Drive upload target no longer matches its identity",
                ));
            }
            if matches!(policy, ConflictResolution::Overwrite) && binary_mime(&file.mime_type) {
                return Ok((file.name, Some(id)));
            }
            if !matches!(policy, ConflictResolution::Rename) {
                return Err(conflict());
            }
        }

        let drive_id = self.listing_drive_id(parent, dst).await?;
        let drive_id = drive_id.as_deref();
        if existing_id.is_none()
            && self
                .named_child(dst, parent, name, drive_id)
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
                .named_child(dst, parent, &candidate, drive_id)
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
        let cursor = cursor.as_ref().map(|cursor| cursor.0.as_str());
        if id == SHARED_DRIVE_CATALOG_ROOT_ID {
            return self.list_catalog(dir, cursor).await;
        }
        let drive_id = self.listing_drive_id(id, dir).await?;
        let drive_id = drive_id.as_deref();
        let query = children_query(id);
        let page = self
            .client
            .list_files(Some(&query), cursor, drive_id)
            .await
            .map_err(|err| backend_error(err, dir, "list_names"))?;
        if page.incomplete_search {
            return Err(invalid_data("Google Drive returned an incomplete listing"));
        }
        let entries = page
            .files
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
                let mut name =
                    self.child_entry(dir, file.id, file.name, file.mime_type == FOLDER_MIME_TYPE);
                name.is_symlink = is_shortcut;
                Ok(ListedEntry::WithMeta(EntryWithMeta {
                    name,
                    size,
                    mtime,
                    ctime: None,
                }))
            })
            .collect::<Result<_, _>>()?;
        Ok(ListPage {
            entries,
            next_cursor: list_cursor(page.next_page_token),
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let id = self.object_id(object)?;
        if id == SHARED_DRIVE_CATALOG_ROOT_ID {
            return Ok(MetadataResult {
                level: MetadataLevel::L1,
                is_dir: true,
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
            self.shortcut_target(&file, object).await.ok()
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
            is_dir: file.mime_type == FOLDER_MIME_TYPE,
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
            self.shortcut_target(&file, object).await?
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
                .is_some_and(|caps| caps.can_download == Some(true))
            {
                return Err(BackendError::PermissionDenied {
                    object: object.clone(),
                    operation: "read",
                });
            }
            let (body, content_length) = self
                .client
                .export(&file.id, export_mime)
                .await
                .map_err(map_error)?;
            (body, content_length, None)
        } else if let Some(range) = range {
            let (body, actual) = self
                .client
                .download_range(&file.id, range)
                .await
                .map_err(map_error)?;
            (body, actual.length, Some(actual))
        } else {
            let (body, content_length) = self.client.download(&file.id).await.map_err(map_error)?;
            (body, content_length, None)
        };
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
        Ok(ReadHandle {
            stream: Box::pin(StreamReader::new(body)),
            content_length,
            content_range,
        })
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
        let parent = self.exact_parent_id(&parent_id.0).await?;
        let (name, existing_id) = self
            .upload_target(dst, &parent, &name, existing_id, on_conflict)
            .await?;
        let file = self
            .client
            .upload(&parent, &name, existing_id, reader, length)
            .await
            .map_err(|err| backend_error(err, dst, "write"))?;
        if !matches_child(&file, &parent, &name)
            || existing_id.is_some_and(|id| file.id != id)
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
        })
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let id = self.object_id(parent)?;
        validate_name(name, true)?;
        let exact_id = self.exact_parent_id(id).await?;
        let path_component = drive_path_component(name);
        let display_path = child_display_path(&parent.display_path, &path_component);
        let drive_id = self.listing_drive_id(&exact_id, parent).await?;
        if let Some(occupied_id) = self
            .named_child(parent, &exact_id, name, drive_id.as_deref())
            .await?
        {
            return Err(BackendError::Conflict {
                object: self.object_ref(
                    occupied_id,
                    Some(parent.key.stable_id.clone()),
                    display_path,
                ),
            });
        }
        let file = self
            .client
            .create_folder(&exact_id, name)
            .await
            .map_err(|err| backend_error(err, parent, "mkdir"))?;
        if !matches_child(&file, &exact_id, name) || file.mime_type != FOLDER_MIME_TYPE {
            return Err(invalid_data(
                "Google Drive returned invalid folder metadata",
            ));
        }
        Ok(self.object_ref(file.id, Some(parent.key.stable_id.clone()), display_path))
    }

    async fn copy(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported { operation: "copy" })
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
        let root = self.move_metadata(root_id, src).await?;
        if root.mime_type != FOLDER_MIME_TYPE || root.drive_id != source.drive_id || root.id == id {
            return Err(invalid_data("Google Drive move has an invalid drive root"));
        }
        let canonical = |parent: &StableId| {
            if parent.0 == ROOT_ALIAS {
                root.id.clone()
            } else {
                parent.0.clone()
            }
        };
        let (old_id, new_id) = (canonical(old), canonical(new));
        if single_parent(&source)? != old_id {
            return Err(invalid_data(
                "Google Drive move source is not under its expected parent",
            ));
        }
        let mut checked = HashSet::from([root.id]);
        self.check_move_parent(&old_id, &source, src, &mut checked)
            .await?;
        self.check_move_parent(&new_id, &source, dst, &mut checked)
            .await?;
        let requested = name.unwrap_or(&source.name);
        // Keep existing Drive names, including slashes, when moving or replaying.
        if name.is_some() && expected_name.is_none() && requested != source.name {
            validate_name(requested, false)?;
        }
        let siblings = self.move_siblings(dst, &new_id, &source).await?;
        let display = listed_name(&source, requested);
        let conflicts = siblings
            .iter()
            .filter(|(shown, raw)| raw == requested || *shown == display)
            .take(2)
            .count();
        let conflict = || BackendError::Conflict {
            object: dst.clone(),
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
        if name == source.name && old_id == new_id {
            return Ok(None);
        }
        // A complete listing is not a lock: Drive does not enforce unique names.
        // Never delete, replace, or retry an unverified PATCH.
        let updated = self
            .client
            .update_location(
                id,
                (name != source.name).then_some(name.as_str()),
                (old_id != new_id).then_some((old_id.as_str(), new_id.as_str())),
            )
            .await
            .map_err(|err| backend_error(err, src, "move"))?;
        if !matches_child(&updated, &new_id, &name)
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
                .trash_file(file_id)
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

fn listed_name<'a>(file: &DriveFile, name: &'a str) -> std::borrow::Cow<'a, str> {
    // A shortcut's target MIME hint is for presentation only; never follow it for a move.
    let mime = if shortcut_mime(&file.mime_type) {
        file.shortcut_details
            .as_ref()
            .and_then(|details| details.target_mime_type.as_deref())
    } else {
        Some(file.mime_type.as_str())
    };
    if let Some((_, suffix)) = mime.and_then(workspace_export) {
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
            object: object.clone(),
            operation,
        },
        DriveError::Status(StatusCode::NOT_FOUND | StatusCode::GONE) => BackendError::NotFound {
            object: object.clone(),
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
