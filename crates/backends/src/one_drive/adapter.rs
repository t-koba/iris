use super::{
    mutation::{validate_name, validate_remote_id},
    upload::{UploadKind, UploadTarget},
    valid_display_name, validate_id, DocumentLibrary, DriveItem, GraphClient, GraphError,
};
use async_trait::async_trait;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        capability::CapabilitySet,
        error::{AuthErrorDetail, BackendError, NetworkErrorDetail},
        list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
        metadata::{is_strong_http_etag, MetadataLevel, MetadataResult},
        object::{BackendId, ObjectKey, ObjectRef, StableId},
        operation::{
            ExactMove, MoveEndpoint, OperationKind, OperationTicket, TicketId, WriteOutcome,
        },
        options::{ConflictResolution, CopyOptions, DeleteMode, ExactMoveOptions, MoveOptions},
        progress::ByteRange,
        read_handle::ReadHandle,
        session::BackendSession,
        thumbnail::ThumbnailHint,
    },
};
use reqwest::StatusCode;
use std::{
    io::Cursor,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};
use tokio::io::AsyncRead;

/// Adapter for a OneDrive drive or SharePoint library. Object references address item IDs, not paths.
/// Use a distinct backend ID for each connection.
pub struct OneDriveAdapter {
    client: GraphClient,
    backend_id: BackendId,
    display_name: String,
    next_ticket: AtomicU64,
}

impl OneDriveAdapter {
    pub fn new(client: GraphClient, backend_id: BackendId) -> Self {
        Self {
            client,
            backend_id,
            display_name: "OneDrive".into(),
            next_ticket: AtomicU64::new(1),
        }
    }

    /// Connects to a selected SharePoint document library, using its name for the session.
    pub fn for_library(
        client: &GraphClient,
        backend_id: BackendId,
        library: &DocumentLibrary,
    ) -> Result<Self, GraphError> {
        if !valid_display_name(&library.name) {
            return Err(GraphError::InvalidLibrary);
        }
        Ok(Self {
            display_name: library.name.clone(),
            ..Self::new(client.for_drive_id(&library.id)?, backend_id)
        })
    }

    /// The selected Graph drive ID, or `None` for the user's default drive.
    pub fn drive_id(&self) -> Option<&str> {
        self.client.drive_id.as_deref()
    }

    /// Discovers the current drive's root and returns its stable item ID.
    pub async fn root(&self) -> Result<ObjectRef, BackendError> {
        let item = self.client.root().await?;
        Ok(self.object_ref(item.id, None, String::new()))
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

    fn check_backend(&self, object: &ObjectRef) -> Result<(), BackendError> {
        object.ensure_operable()?;
        if object.key.backend_id != self.backend_id {
            return Err(GraphError::InvalidItem.into());
        }
        Ok(())
    }

    fn object_id<'a>(&self, object: &'a ObjectRef) -> Result<&'a str, BackendError> {
        self.check_backend(object)?;
        let id = &object.key.stable_id.0;
        validate_id(id)?;
        Ok(id)
    }

    async fn exact_child(
        &self,
        object: &ObjectRef,
        parent: &str,
        name: &str,
        operation: &'static str,
    ) -> Result<DriveItem, BackendError> {
        let id = self.object_id(object)?;
        validate_remote_id(id)?;
        validate_name(name)?;
        let item = self
            .client
            .mutation_metadata(id)
            .await
            .map_err(|error| object_error(error, object, operation))?;
        if item.parent_id() != Some(parent) || item.name != name {
            return Err(conflict(object));
        }
        item.validate_child(parent, Some(name))?;
        Ok(item)
    }

    async fn rename_candidate(
        &self,
        parent: &str,
        source_id: &str,
        requested: &str,
        context: &ObjectRef,
    ) -> Result<String, BackendError> {
        // Establish destination sibling names from complete paginated children
        // listings. The validated continuation mechanism rejects forged or
        // rerouted pages; duplicate IDs and repeated links are corrupt listings.
        // Comparison is case-insensitive because Graph treats names that way, but
        // the racing PATCH stays authoritative: any post-preflight conflict stays
        // a conflict and never overwrites.
        let mut occupied = std::collections::HashSet::new();
        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_links = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .client
                .children(parent, cursor.as_deref())
                .await
                .map_err(|error| object_error(error, context, "move"))?;
            for item in page.items {
                validate_remote_id(&item.id)?;
                validate_name(&item.name)?;
                if !seen_ids.insert(item.id.clone()) {
                    return Err(GraphError::InvalidItem.into());
                }
                if item.id == source_id {
                    continue;
                }
                occupied.insert(item.name.to_lowercase());
            }
            let Some(next) = page.next_link else {
                break;
            };
            if !seen_links.insert(next.clone()) {
                return Err(GraphError::InvalidNextLink.into());
            }
            cursor = Some(next);
        }
        let (stem, extension) = split_extension(requested);
        for attempt in 1..=u32::MAX {
            let candidate = format!("{stem} ({attempt}){extension}");
            validate_name(&candidate)?;
            if !occupied.contains(&candidate.to_lowercase()) {
                return Ok(candidate);
            }
        }
        Err(conflict(context))
    }

    fn ticket(&self, kind: OperationKind) -> OperationTicket {
        OperationTicket {
            id: TicketId(self.next_ticket.fetch_add(1, Ordering::Relaxed)),
            kind,
        }
    }
}

#[async_trait]
impl BackendAdapter for OneDriveAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        self.root().await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: self.display_name.clone(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let id = self.object_id(dir)?;
        let page = self
            .client
            .children(id, cursor.as_ref().map(|c| c.0.as_str()))
            .await
            .map_err(|error| object_error(error, dir, "list_names"))?;
        let entries = page
            .items
            .into_iter()
            .map(|item| {
                let display_path = child_path(&dir.display_path, &item.name);
                let is_dir = item.folder.is_some();
                let is_type_known = is_dir || item.file.is_some();
                ListedEntry::NameOnly(EntryNameOnly {
                    object_ref: self.object_ref(
                        item.id,
                        Some(dir.key.stable_id.clone()),
                        display_path,
                    ),
                    name: item.name,
                    is_dir,
                    is_type_known,
                    is_symlink: false,
                    is_inaccessible: !is_type_known,
                })
            })
            .collect();
        Ok(ListPage {
            entries,
            next_cursor: page.next_link.map(ListCursor),
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let item = self
            .client
            .metadata(self.object_id(object)?)
            .await
            .map_err(|error| object_error(error, object, "stat"))?;
        let is_dir = item.folder.is_some();
        if !is_dir && item.file.is_none() {
            return unsupported("stat OneDrive item without a file or folder facet");
        }
        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir,
            is_type_known: true,
            size: item.size,
            mtime: timestamp(item.last_modified_date_time.as_deref())?,
            ctime: timestamp(item.created_date_time.as_deref())?,
            content_type: item.file.and_then(|file| file.mime_type),
            etag: item.etag.filter(|tag| is_strong_http_etag(tag)),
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
        self.object_id(object)?;
        Ok(object.key.stable_id.clone())
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        self.client
            .download(self.object_id(object)?, range)
            .await
            .map_err(|error| object_error(error, object, "read"))
    }

    async fn get_thumbnail(
        &self,
        object: &ObjectRef,
        hint: ThumbnailHint,
    ) -> Result<Vec<u8>, BackendError> {
        let unavailable = BackendError::Unsupported {
            operation: "Graph medium thumbnail",
        };
        // The medium rendition has a nominal long edge of 176 pixels.
        if !(1..=176).contains(&hint.max_dimension) {
            return Err(unavailable);
        }
        match self.client.thumbnail(self.object_id(object)?).await {
            Ok(Some(result)) => Ok(result),
            Ok(None) => Err(unavailable),
            Err(GraphError::Status(status) | GraphError::DownloadStatus(status))
                if matches!(
                    status,
                    StatusCode::NO_CONTENT
                        | StatusCode::NOT_FOUND
                        | StatusCode::GONE
                        | StatusCode::UNSUPPORTED_MEDIA_TYPE
                        | StatusCode::NOT_IMPLEMENTED
                ) =>
            {
                Err(unavailable)
            }
            Err(error) => Err(object_error(error, object, "thumbnail")),
        }
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: true,
            can_direct_thumbnail: true,
            can_rename: true,
            can_trash: true,
            can_conditional_trash: true,
            can_pin_move_source: false,
            can_etag: true,
            can_permanently_delete: true,
            ..CapabilitySet::default()
        }
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let length = data.len() as u64;
        self.write_from_reader(dst, Box::pin(Cursor::new(data)), Some(length), on_conflict)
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
        let Some(length) = content_length else {
            return unsupported("upload to OneDrive without a known length");
        };
        self.check_backend(dst)?;
        let parent = parent_id(dst)?;
        let name = basename(&dst.display_path);
        validate_name(name)?;
        let id = dst.key.stable_id.0.as_str();
        let is_pending = id.starts_with("pending:");
        let kind = if is_pending {
            // An unbound destination may create, but never replace an object by name.
            UploadKind::Create {
                rename: matches!(on_conflict, ConflictResolution::Rename),
                occupied_id: None,
            }
        } else {
            validate_remote_id(id)?;
            match on_conflict {
                ConflictResolution::Fail | ConflictResolution::Skip => return Err(conflict(dst)),
                ConflictResolution::Overwrite => {
                    let item = self.exact_child(dst, parent, name, "write").await?;
                    if item.file.is_none() {
                        return Err(conflict(dst));
                    }
                    UploadKind::Replace {
                        id,
                        if_match: item.if_match()?,
                    }
                }
                ConflictResolution::Rename => UploadKind::Create {
                    rename: true,
                    occupied_id: Some(id),
                },
            }
        };
        let item = self
            .client
            .upload(UploadTarget { parent, name, kind }, reader, length)
            .await
            .map_err(|error| object_error(error, dst, "write"))?;
        Ok(WriteOutcome {
            ticket: self.ticket(OperationKind::Copy),
            stable_id: Some(StableId(item.id)),
            etag: item.etag.filter(|tag| is_strong_http_etag(tag)),
        })
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let id = self.object_id(parent)?;
        validate_remote_id(id)?;
        validate_name(name)?;
        let item = self
            .client
            .create_folder(id, name)
            .await
            .map_err(|e| object_error(e, parent, "mkdir"))?;
        Ok(self.object_ref(
            item.id,
            Some(parent.key.stable_id.clone()),
            child_path(&parent.display_path, name),
        ))
    }

    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unsupported("copy OneDrive item")
    }

    fn rename_destination(
        &self,
        source: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        validate_remote_id(self.object_id(source)?)?;
        parent_id(source)?;
        validate_name(name)?;
        Ok(Some(ObjectRef {
            display_path: child_path(display_parent(&source.display_path), name),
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
        self.move_with_identity(
            src,
            dst,
            ExactMoveOptions {
                name: Some(basename(&dst.display_path)),
                on_conflict: options.on_conflict,
                expected_name: None,
            },
        )
        .await?;
        Ok(self.ticket(OperationKind::Move))
    }

    async fn move_with_identity(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: ExactMoveOptions<'_>,
    ) -> Result<Option<ExactMove>, BackendError> {
        self.check_backend(dst)?;
        let old_parent = parent_id(src)?;
        let new_parent = parent_id(dst)?;
        let old_name = options
            .expected_name
            .unwrap_or_else(|| basename(&src.display_path));
        let name = options.name.unwrap_or(old_name);
        validate_name(name)?;
        let source = self.exact_child(src, old_parent, old_name, "move").await?;
        if source.file.is_none() && source.folder.is_none() || source.id == new_parent {
            return Err(GraphError::InvalidItem.into());
        }
        if old_parent == new_parent && old_name == name {
            return Ok(None);
        }
        // PATCH has no documented atomic replace policy. Never remove or modify a
        // destination item to make room; rely on Graph's name-conflict check.
        // A 409 reports an occupied destination while a 412 reports a stale source.
        let moved = match self.client.move_item(&source, new_parent, name).await {
            Ok(moved) => moved,
            Err(GraphError::Status(StatusCode::CONFLICT)) => match options.on_conflict {
                ConflictResolution::Fail => return Err(conflict(dst)),
                ConflictResolution::Skip => return Ok(None),
                ConflictResolution::Overwrite => {
                    return Err(BackendError::Unsupported {
                        operation: "overwrite during a OneDrive move",
                    })
                }
                ConflictResolution::Rename => {
                    let candidate = self
                        .rename_candidate(new_parent, &source.id, name, dst)
                        .await?;
                    self.client
                        .move_item(&source, new_parent, &candidate)
                        .await
                        .map_err(|error| object_error(error, dst, "move"))?
                }
            },
            Err(error) => return Err(object_error(error, dst, "move")),
        };
        Ok(Some(ExactMove {
            before: MoveEndpoint {
                object: src.clone(),
                name: source.name,
            },
            after: MoveEndpoint {
                object: self.object_ref(
                    moved.id,
                    dst.parent_stable_id.clone(),
                    child_path(display_parent(&dst.display_path), &moved.name),
                ),
                name: moved.name,
            },
        }))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        let id = self.object_id(object)?;
        validate_remote_id(id)?;
        if object.parent_stable_id.is_none() {
            return unsupported("delete the OneDrive root or an object without an exact parent");
        }
        let item = self
            .exact_child(
                object,
                parent_id(object)?,
                basename(&object.display_path),
                "delete",
            )
            .await?;
        let result = match mode {
            DeleteMode::Trash => self.client.trash_item(&item).await,
            DeleteMode::Permanent => self.client.permanently_delete_item(&item).await,
        };
        result.map_err(|error| object_error(error, object, "delete"))?;
        Ok(self.ticket(OperationKind::Delete))
    }

    async fn trash_if_match(
        &self,
        object: &ObjectRef,
        expected_strong_etag: &str,
    ) -> Result<OperationTicket, BackendError> {
        if !is_strong_http_etag(expected_strong_etag) {
            return Err(conflict(object));
        }
        let item = self
            .exact_child(
                object,
                parent_id(object)?,
                basename(&object.display_path),
                "conditional trash",
            )
            .await?;
        // A folder's ETag cannot guard its descendants. Do not allow recursive cleanup.
        if item.file.is_none() || item.etag.as_deref() != Some(expected_strong_etag) {
            return Err(conflict(object));
        }
        self.client
            .trash_item(&item)
            .await
            .map_err(|error| object_error(error, object, "conditional trash"))?;
        Ok(self.ticket(OperationKind::Delete))
    }
}

fn parent_id(object: &ObjectRef) -> Result<&str, GraphError> {
    let parent = &object
        .parent_stable_id
        .as_ref()
        .ok_or(GraphError::InvalidItem)?
        .0;
    validate_remote_id(parent)?;
    Ok(parent)
}

fn split_extension(name: &str) -> (&str, &str) {
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or((name, ""), |(stem, _)| (stem, &name[stem.len()..]))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

fn display_parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn child_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    }
}

fn conflict(object: &ObjectRef) -> BackendError {
    BackendError::Conflict {
        object: Box::new(object.clone()),
    }
}

fn timestamp(value: Option<&str>) -> Result<Option<SystemTime>, GraphError> {
    value
        .map(|raw| {
            chrono::DateTime::parse_from_rfc3339(raw)
                .map(SystemTime::from)
                .map_err(|_| GraphError::InvalidItem)
        })
        .transpose()
}

fn unsupported<T>(operation: &'static str) -> Result<T, BackendError> {
    Err(BackendError::Unsupported { operation })
}

fn object_error(error: GraphError, object: &ObjectRef, operation: &'static str) -> BackendError {
    match error {
        GraphError::Status(StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED) => {
            conflict(object)
        }
        GraphError::Status(StatusCode::NOT_FOUND | StatusCode::GONE) => BackendError::NotFound {
            object: Box::new(object.clone()),
        },
        GraphError::Status(StatusCode::FORBIDDEN) => BackendError::PermissionDenied {
            object: Box::new(object.clone()),
            operation,
        },
        _ => error.into(),
    }
}

impl From<GraphError> for BackendError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::Status(StatusCode::INSUFFICIENT_STORAGE) => Self::StorageFull,
            GraphError::InvalidToken
            | GraphError::TokenUnavailable
            | GraphError::Status(StatusCode::UNAUTHORIZED) => Self::Auth(AuthErrorDetail {
                message: error.to_string(),
                is_token_expired: false,
            }),
            GraphError::Timeout | GraphError::Transport => Self::Network(NetworkErrorDetail {
                message: error.to_string(),
                is_timeout: error == GraphError::Timeout,
            }),
            _ => Self::Internal(Box::new(error)),
        }
    }
}
