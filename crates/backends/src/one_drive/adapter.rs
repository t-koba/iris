use super::{validate_id, GraphClient, GraphError};
use async_trait::async_trait;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        capability::CapabilitySet,
        error::{AuthErrorDetail, BackendError, NetworkErrorDetail},
        list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
        metadata::{MetadataLevel, MetadataResult},
        object::{BackendId, ObjectKey, ObjectRef, StableId},
        operation::{OperationTicket, WriteOutcome},
        options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions},
        progress::ByteRange,
        read_handle::ReadHandle,
        session::BackendSession,
    },
};
use reqwest::StatusCode;
use std::{pin::Pin, time::SystemTime};
use tokio::io::AsyncRead;

/// Read-only adapter for the default drive. Object references address item IDs, not paths.
/// Use a distinct backend ID for each connection.
pub struct OneDriveAdapter {
    client: GraphClient,
    backend_id: BackendId,
}

impl OneDriveAdapter {
    pub fn new(client: GraphClient, backend_id: BackendId) -> Self {
        Self { client, backend_id }
    }

    /// Discovers the default drive's root and returns its stable item ID.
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
            local_path_is_lossy: false,
        }
    }

    fn object_id<'a>(&self, object: &'a ObjectRef) -> Result<&'a str, BackendError> {
        object.ensure_operable()?;
        let id = &object.key.stable_id.0;
        if object.key.backend_id != self.backend_id {
            return Err(GraphError::InvalidItem.into());
        }
        validate_id(id)?;
        Ok(id)
    }
}

#[async_trait]
impl BackendAdapter for OneDriveAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        self.root().await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: "OneDrive".into(),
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
                let display_path = if dir.display_path.is_empty() {
                    item.name.clone()
                } else {
                    format!("{}/{}", dir.display_path.trim_end_matches('/'), item.name)
                };
                ListedEntry::NameOnly(EntryNameOnly {
                    object_ref: self.object_ref(
                        item.id,
                        Some(dir.key.stable_id.clone()),
                        display_path,
                    ),
                    name: item.name,
                    is_dir: item.folder.is_some(),
                    is_symlink: false,
                    is_inaccessible: item.folder.is_none() && item.file.is_none(),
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
            size: item.size,
            mtime: timestamp(item.last_modified_date_time.as_deref())?,
            ctime: timestamp(item.created_date_time.as_deref())?,
            content_type: item.file.and_then(|file| file.mime_type),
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

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: true,
            ..CapabilitySet::default()
        }
    }

    async fn write_object(
        &self,
        _: &ObjectRef,
        _: Vec<u8>,
        _: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        unsupported("write OneDrive item")
    }

    // The trait's default would read and buffer the whole source before failing a write.
    async fn write_from_reader(
        &self,
        _: &ObjectRef,
        _: Pin<Box<dyn AsyncRead + Send>>,
        _: Option<u64>,
        _: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        unsupported("write OneDrive item")
    }

    async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
        unsupported("create OneDrive folder")
    }

    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unsupported("copy OneDrive item")
    }

    async fn move_object(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        unsupported("move OneDrive item")
    }

    async fn delete(&self, _: &ObjectRef, _: DeleteMode) -> Result<OperationTicket, BackendError> {
        unsupported("delete OneDrive item")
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
        GraphError::Status(StatusCode::NOT_FOUND | StatusCode::GONE) => BackendError::NotFound {
            object: object.clone(),
        },
        GraphError::Status(StatusCode::FORBIDDEN) => BackendError::PermissionDenied {
            object: object.clone(),
            operation,
        },
        _ => error.into(),
    }
}

impl From<GraphError> for BackendError {
    fn from(error: GraphError) -> Self {
        match error {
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
