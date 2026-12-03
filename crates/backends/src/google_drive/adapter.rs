use super::{decimal, validate_file_id, DriveClient, DriveError, DriveFile};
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
use iris_core_domain::types::operation::OperationTicket;
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use reqwest::StatusCode;
use std::{io, pin::Pin};
use tokio::io::AsyncRead;
use tokio_util::io::StreamReader;

const ROOT_ALIAS: &str = "root";
const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";
const NATIVE_MIME_PREFIX: &str = "application/vnd.google-apps.";

/// Browsing, L1 metadata, and stored binary reads for one Drive connection.
/// Object references use Drive file IDs; `root` also addresses My Drive's root.
pub struct GoogleDriveAdapter {
    client: DriveClient,
    backend_id: BackendId,
}

impl GoogleDriveAdapter {
    pub fn new(client: DriveClient, backend_id: BackendId) -> Self {
        Self { client, backend_id }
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

    fn file_id<'a>(&self, object: &'a ObjectRef) -> Result<&'a str, BackendError> {
        if object.key.backend_id != self.backend_id {
            return Err(BackendError::Internal(Box::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "object belongs to a different backend",
            ))));
        }
        let id = &object.key.stable_id.0;
        validate_file_id(id).map_err(|err| BackendError::Internal(Box::new(err)))?;
        Ok(id)
    }

    async fn file_metadata(&self, object: &ObjectRef) -> Result<DriveFile, BackendError> {
        let id = self.file_id(object)?;
        let file = self
            .client
            .metadata(id)
            .await
            .map_err(|err| backend_error(err, object, "metadata"))?;
        if id == ROOT_ALIAS {
            if file.mime_type != FOLDER_MIME_TYPE
                || file.id == ROOT_ALIAS
                || validate_file_id(&file.id).is_err()
            {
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
}

#[async_trait]
impl BackendAdapter for GoogleDriveAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let root = self.object_ref(ROOT_ALIAS.into(), None, String::new());
        self.file_metadata(&root).await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: "Google Drive".into(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let id = self.file_id(dir)?;
        let literal = id.replace('\\', "\\\\").replace('\'', "\\'");
        let query = format!("'{literal}' in parents and trashed = false");
        let page = self
            .client
            .list_files(
                Some(&query),
                cursor.as_ref().map(|cursor| cursor.0.as_str()),
            )
            .await
            .map_err(|err| backend_error(err, dir, "list_names"))?;
        if page.incomplete_search {
            return Err(invalid_data("Google Drive returned an incomplete listing"));
        }
        let parent_path = &dir.display_path;
        let entries = page
            .files
            .into_iter()
            .map(|file| {
                if validate_file_id(&file.id).is_err() || file.id == ROOT_ALIAS {
                    return Err(invalid_data(
                        "Google Drive listing contains an invalid file ID",
                    ));
                }
                let (size, mtime) = size_and_mtime(&file);
                let display_path = if parent_path.is_empty() {
                    file.name.clone()
                } else {
                    format!("{parent_path}/{}", file.name)
                };
                Ok(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: self.object_ref(
                            file.id,
                            Some(dir.key.stable_id.clone()),
                            display_path,
                        ),
                        name: file.name,
                        is_dir: file.mime_type == FOLDER_MIME_TYPE,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size,
                    mtime,
                    ctime: None,
                }))
            })
            .collect::<Result<_, _>>()?;
        Ok(ListPage {
            entries,
            next_cursor: page
                .next_page_token
                .filter(|token| !token.is_empty())
                .map(ListCursor),
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let file = self.file_metadata(object).await?;
        let (size, mtime) = size_and_mtime(&file);
        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: file.mime_type == FOLDER_MIME_TYPE,
            size,
            mtime,
            ctime: None,
            content_type: Some(file.mime_type),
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
        if self.file_id(object)? == ROOT_ALIAS {
            return Ok(StableId(self.file_metadata(object).await?.id));
        }
        Ok(object.key.stable_id.clone())
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: true,
            ..CapabilitySet::default()
        }
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let file = self.file_metadata(object).await?;
        let mime_type = file.mime_type.trim();
        if mime_type.eq_ignore_ascii_case(FOLDER_MIME_TYPE) {
            return Err(BackendError::Unsupported {
                operation: "read Google Drive folders",
            });
        }
        if mime_type
            .get(..NATIVE_MIME_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(NATIVE_MIME_PREFIX))
        {
            // Native files require an export format and output filename, not a media GET.
            return Err(BackendError::Unsupported {
                operation: "read Google Drive native files or shortcuts",
            });
        }
        if mime_type.is_empty() {
            return Err(invalid_data("Google Drive metadata has no MIME type"));
        }

        let map_error = |err| backend_error(err, object, "read");
        let (body, content_length, content_range) = if let Some(range) = range {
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
                DriveError::InvalidMediaResponse => io::ErrorKind::InvalidData,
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
        _dst: &ObjectRef,
        _data: Vec<u8>,
        _on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "write_object",
        })
    }

    async fn write_from_reader(
        &self,
        _dst: &ObjectRef,
        _reader: Pin<Box<dyn AsyncRead + Send>>,
        _content_length: Option<u64>,
        _on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        // The trait default reads and buffers the stream before calling write_object.
        Err(BackendError::Unsupported {
            operation: "write_from_reader",
        })
    }

    async fn mkdir(&self, _parent: &ObjectRef, _name: &str) -> Result<ObjectRef, BackendError> {
        Err(BackendError::Unsupported { operation: "mkdir" })
    }

    async fn copy(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported { operation: "copy" })
    }

    async fn move_object(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "move_object",
        })
    }

    async fn delete(
        &self,
        _object: &ObjectRef,
        _mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "delete",
        })
    }
}

fn size_and_mtime(file: &DriveFile) -> (Option<u64>, Option<std::time::SystemTime>) {
    let size = file.size.as_deref().and_then(decimal);
    let mtime = file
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
