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
mod backend;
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
