use super::*;
use crate::undo::{UndoJournal, UndoOpKind, UndoableOp};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::NetworkErrorDetail;
use iris_core_domain::types::list::{EntryNameOnly, ListCursor, ListPage, ListedEntry};
use iris_core_domain::types::operation::{
    ExactMove, MoveEndpoint, OperationKind, OperationTicket, TicketId, WriteOutcome,
};
use iris_core_domain::types::options::ExactMoveOptions;
use iris_core_domain::types::session::BackendSession;
use std::collections::HashMap;
use std::io::Cursor;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::Notify;

const BEFORE: &[u8] = b"\0old";
const AFTER: &[u8] = b"\xffnew!";
const CHANGED: &[u8] = b"\x80edit";
const RACED: &[u8] = b"race";
const TRANSFER: Transfer = (JobId(1), 0);
const PROBE_TIMEOUT: StdDuration = StdDuration::from_secs(5);

struct File {
    object: ObjectRef,
    bytes: Vec<u8>,
}

#[derive(Default)]
enum WriteFault {
    #[default]
    None,
    BeforeCommit,
    CreateFails,
    CreateWithoutId,
    AfterCommit,
    AfterCommitUnreadable,
    BeforeCommitUnreadable,
    AfterCommitReadBlocks,
}

#[derive(Clone, Copy)]
enum ReadFault {
    WrongLengthHeader,
    Truncated,
}

fn listed_object(object: &ObjectRef, is_dir: bool) -> ListedEntry {
    ListedEntry::NameOnly(EntryNameOnly {
        object_ref: object.clone(),
        name: object.display_path.rsplit('/').next().unwrap().into(),
        is_dir,
        is_type_known: true,
        is_symlink: false,
        is_inaccessible: false,
    })
}

const TEST_SOURCE_DIR: &str = "folder:test-source";
const TEST_REMOTE_SOURCE_BACKEND: &str = "synthetic-remote-source";

#[derive(Default)]
struct PostEofIdentityProbe {
    preflight_passed: bool,
    entered: Arc<Notify>,
}

struct ConditionalTrash {
    etag: Option<&'static str>,
    edit_on_overwrite: bool,
    omit_create_etag: bool,
}

const ORIGINAL_REVISION: &str = r#""original""#;
const CREATED_REVISION: &str = r#""created""#;
const RECREATED_REVISION: &str = r#""recreated""#;
const NEWER_REVISION: &str = r#""newer""#;

struct DriveState {
    source: File,
    target: File,
    created_files: Vec<File>,
    created_file_etags: HashMap<StableId, String>,
    created_folder: Option<ObjectRef>,
    source_directory: Option<ObjectRef>,
    source_children: Vec<File>,
    late_source_child: Option<File>,
    trashed_ids: Vec<StableId>,
    next_created_id: u64,
    writes: usize,
    write_fault: WriteFault,
    target_read_fault: Option<ReadFault>,
    target_read_blocks: bool,
    target_read_notify: Arc<Notify>,
    source_content_type: String,
    source_metadata_size: Option<u64>,
    source_read_length: Option<u64>,
    source_read_blocks: bool,
    source_read_notify: Arc<Notify>,
    post_eof_identity_probe: Option<PostEofIdentityProbe>,
    mutate_target_after_source_read: bool,
    replace_source_after_target_write: bool,
    supports_delete: bool,
    can_rename: bool,
    can_pin_move_source: bool,
    supports_remove_empty_directory: bool,
    conditional_trash: Option<ConditionalTrash>,
    source_exists: bool,
    source_at_original_path: bool,
    source_stat_unknown: bool,
    delete_fault: bool,
    delete_after_commit_error: bool,
    delete_after_commit_wait: bool,
    delete_after_commit_started: Arc<Notify>,
    delete_after_commit_continue: Arc<Notify>,
    remove_empty_directory_calls: usize,
    source_id_seq: u64,
}

struct PendingRead {
    notify: Arc<Notify>,
    notified: bool,
}

impl AsyncRead for PendingRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.notified {
            self.notified = true;
            self.notify.notify_one();
        }
        Poll::Pending
    }
}

struct MemoryDrive(Mutex<DriveState>);

#[async_trait::async_trait]
impl BackendAdapter for MemoryDrive {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        unreachable!("synthetic Drive is registered directly")
    }

    async fn list_names(
        &self,
        parent: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        assert!(cursor.is_none());
        let drive = lock(&self.0);
        let mut entries = Vec::new();
        if parent.key.stable_id.0 == TEST_SOURCE_DIR {
            entries.extend(
                drive
                    .source_children
                    .iter()
                    .filter(|file| file.object.key.backend_id == parent.key.backend_id)
                    .map(|file| listed_object(&file.object, false)),
            );
        } else if parent.key.backend_id.0 == TEST_REMOTE_SOURCE_BACKEND {
            if let Some(folder) = drive
                .source_directory
                .as_ref()
                .filter(|folder| folder.key.backend_id == parent.key.backend_id)
            {
                let mut folder = folder.clone();
                folder.display_path = "test-source".into();
                entries.push(listed_object(&folder, true));
            }
        } else if Some(&parent.key.stable_id) == drive.target.object.parent_stable_id.as_ref() {
            if drive.source_exists
                && drive.source_at_original_path
                && drive.source.object.key.backend_id == parent.key.backend_id
            {
                entries.push(listed_object(&drive.source.object, false));
            }
            if drive.target.object.key.backend_id == parent.key.backend_id {
                entries.push(listed_object(&drive.target.object, false));
            }
            for folder in drive
                .source_directory
                .iter()
                .chain(&drive.created_folder)
                .filter(|folder| folder.key.backend_id == parent.key.backend_id)
            {
                entries.push(listed_object(folder, true));
            }
        }
        entries.extend(
            drive
                .created_files
                .iter()
                .filter(|file| {
                    file.object.key.backend_id == parent.key.backend_id
                        && file.object.parent_stable_id.as_ref() == Some(&parent.key.stable_id)
                })
                .map(|file| listed_object(&file.object, false)),
        );
        Ok(ListPage {
            entries,
            next_cursor: None,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let drive = lock(&self.0);
        let is_dir = object.key.stable_id.0 == "root"
            || drive
                .created_folder
                .iter()
                .chain(&drive.source_directory)
                .any(|folder| folder.key == object.key);
        let is_source =
            drive.source_exists && object.key.stable_id == drive.source.object.key.stable_id;
        let is_target = object.key.stable_id == drive.target.object.key.stable_id;
        let created = drive
            .created_files
            .iter()
            .chain(&drive.source_children)
            .find(|file| file.object.key.stable_id == object.key.stable_id);
        if is_source && drive.source_stat_unknown {
            return Err(BackendError::Network(NetworkErrorDetail {
                message: "synthetic source identity probe timeout".into(),
                is_timeout: true,
            }));
        }
        if !is_dir && !is_source && !is_target && created.is_none() {
            return Err(BackendError::NotFound {
                object: Box::new(object.clone()),
            });
        }
        let size = if is_dir {
            None
        } else if is_source {
            drive.source_metadata_size
        } else if is_target {
            Some(drive.target.bytes.len() as u64)
        } else {
            created.map(|file| file.bytes.len() as u64)
        };
        let content_type = if is_source {
            drive.source_content_type.clone()
        } else {
            "application/octet-stream".into()
        };
        Ok(MetadataResult {
            level,
            is_dir,
            is_type_known: true,
            size,
            mtime: None,
            ctime: None,
            content_type: Some(content_type),
            etag: (is_source || object.key.backend_id.0 == TEST_REMOTE_SOURCE_BACKEND)
                .then(|| drive.conditional_trash.as_ref()?.etag.map(str::to_owned))
                .flatten(),
        })
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        assert!(range.is_none());
        let mut drive = lock(&self.0);
        let is_source =
            drive.source_exists && object.key.stable_id == drive.source.object.key.stable_id;
        let is_target = object.key.stable_id == drive.target.object.key.stable_id;
        let other = drive
            .created_files
            .iter()
            .chain(&drive.source_children)
            .find(|file| file.object.key.stable_id == object.key.stable_id)
            .map(|file| file.bytes.clone());
        if !is_source && !is_target && other.is_none() {
            return Err(BackendError::NotFound {
                object: Box::new(object.clone()),
            });
        }
        if is_source && drive.mutate_target_after_source_read {
            drive.mutate_target_after_source_read = false;
            drive.target.bytes = RACED.to_vec();
            drive.target_read_fault = None;
        }
        if is_source && drive.source_read_blocks {
            return Ok(ReadHandle {
                stream: Box::pin(PendingRead {
                    notify: drive.source_read_notify.clone(),
                    notified: false,
                }),
                content_length: Some(drive.source.bytes.len() as u64),
                content_range: None,
            });
        }
        if is_target && drive.target_read_blocks {
            return Ok(ReadHandle {
                stream: Box::pin(PendingRead {
                    notify: drive.target_read_notify.clone(),
                    notified: false,
                }),
                content_length: Some(drive.target.bytes.len() as u64),
                content_range: None,
            });
        }
        let mut bytes = if is_source {
            drive.source.bytes.clone()
        } else if is_target {
            drive.target.bytes.clone()
        } else {
            other.expect("other file")
        };
        let mut length = if is_source {
            drive.source_read_length
        } else {
            Some(bytes.len() as u64)
        };
        if is_target {
            match drive.target_read_fault {
                Some(ReadFault::WrongLengthHeader) => length = length.map(|length| length + 1),
                Some(ReadFault::Truncated) => {
                    bytes.pop();
                }
                None => {}
            }
        }
        Ok(ReadHandle {
            stream: Box::pin(Cursor::new(bytes)),
            content_length: length,
            content_range: None,
        })
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        let blocked = {
            let mut drive = lock(&self.0);
            if object.key.stable_id.0 == "root" {
                return Ok(StableId("root".into()));
            }
            if drive
                .source_directory
                .as_ref()
                .is_some_and(|folder| folder.key == object.key)
            {
                return Ok(object.key.stable_id.clone());
            }
            let is_source =
                drive.source_exists && object.key.stable_id == drive.source.object.key.stable_id;
            if is_source
                && drive
                    .post_eof_identity_probe
                    .as_mut()
                    .is_some_and(|probe| std::mem::replace(&mut probe.preflight_passed, true))
            {
                // Only the second exact source ID call blocks; a retry can finish.
                drive.post_eof_identity_probe.take().unwrap().entered
            } else {
                if is_source
                    || (drive.source_exists
                        && object.display_path == drive.source.object.display_path
                        && object.key.stable_id.0.starts_with("pending:"))
                {
                    return Ok(drive.source.object.key.stable_id.clone());
                }
                if object.key.stable_id == drive.target.object.key.stable_id {
                    return Ok(drive.target.object.key.stable_id.clone());
                }
                if let Some(file) = drive
                    .created_files
                    .iter()
                    .chain(&drive.source_children)
                    .find(|file| {
                        file.object.key.stable_id == object.key.stable_id
                            || (object.key.stable_id.0.starts_with("pending:")
                                && file.object.display_path == object.display_path)
                    })
                {
                    return Ok(file.object.key.stable_id.clone());
                }
                return Err(BackendError::NotFound {
                    object: Box::new(object.clone()),
                });
            }
        };
        blocked.notify_one();
        std::future::pending().await
    }

    async fn write_from_reader(
        &self,
        target: &ObjectRef,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        length: Option<u64>,
        policy: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| BackendError::Internal(Box::new(error)))?;
        assert_eq!(length, Some(bytes.len() as u64));
        // Source recreation uses Fail; destination overwrites use Overwrite.
        if target.display_path == lock(&self.0).source.object.display_path {
            assert!(matches!(policy, ConflictResolution::Fail));
            let mut drive = lock(&self.0);
            if drive.source_exists {
                // Fail must not overwrite an existing entry.
                if drive.source.bytes == bytes {
                    // Idempotent retry after a lost acknowledgement.
                    return Ok(WriteOutcome {
                        ticket: OperationTicket {
                            id: TicketId(drive.writes as u64),
                            kind: OperationKind::Copy,
                        },
                        stable_id: Some(drive.source.object.key.stable_id.clone()),
                        etag: None,
                    });
                }
                return Err(BackendError::Conflict {
                    object: Box::new(target.clone()),
                });
            }
            drive.writes += 1;
            drive.source_id_seq += 1;
            let new_id = StableId(format!("source-id-recreated-{}", drive.source_id_seq));
            drive.source.object.key.stable_id = new_id.clone();
            drive.source.bytes = bytes.clone();
            drive.source_exists = true;
            drive.source_at_original_path = true;
            drive.source_metadata_size = Some(bytes.len() as u64);
            drive.source_read_length = Some(bytes.len() as u64);
            drive.source_content_type = "application/octet-stream".into();
            let etag = drive.conditional_trash.as_mut().and_then(|source| {
                source.etag = Some(RECREATED_REVISION);
                (!source.omit_create_etag).then(|| RECREATED_REVISION.to_owned())
            });
            return Ok(WriteOutcome {
                ticket: OperationTicket {
                    id: TicketId(drive.writes as u64),
                    kind: OperationKind::Copy,
                },
                stable_id: Some(new_id),
                etag,
            });
        }
        if target.key.stable_id.0.starts_with("pending:") {
            assert!(matches!(policy, ConflictResolution::Fail));
            let mut drive = lock(&self.0);
            drive.writes += 1;
            if matches!(drive.write_fault, WriteFault::CreateFails) {
                drive.write_fault = WriteFault::None;
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "synthetic create failure",
                ))));
            }
            drive.next_created_id += 1;
            let object = ObjectRef {
                key: ObjectKey {
                    backend_id: target.key.backend_id.clone(),
                    stable_id: StableId(format!("created-id-{}", drive.next_created_id)),
                },
                parent_stable_id: target.parent_stable_id.clone(),
                display_path: target.display_path.clone(),
                context: None,
                local_path_is_lossy: false,
            };
            let id = (!matches!(drive.write_fault, WriteFault::CreateWithoutId))
                .then(|| object.key.stable_id.clone());
            let etag = drive
                .conditional_trash
                .as_ref()
                .filter(|conditional| !conditional.omit_create_etag)
                .map(|_| CREATED_REVISION.to_owned());
            if let Some(etag) = &etag {
                drive
                    .created_file_etags
                    .insert(object.key.stable_id.clone(), etag.clone());
            }
            drive.created_files.push(File { object, bytes });
            return Ok(WriteOutcome {
                ticket: OperationTicket {
                    id: TicketId(drive.writes as u64),
                    kind: OperationKind::Copy,
                },
                stable_id: id,
                etag,
            });
        }
        assert!(matches!(policy, ConflictResolution::Overwrite));

        let mut drive = lock(&self.0);
        drive.writes += 1;
        assert_ref(target, &drive.target.object);
        let fault = std::mem::take(&mut drive.write_fault);
        if !matches!(
            fault,
            WriteFault::BeforeCommit | WriteFault::BeforeCommitUnreadable
        ) {
            drive.target.bytes = bytes;
        }
        match fault {
            WriteFault::AfterCommitUnreadable | WriteFault::BeforeCommitUnreadable => {
                drive.target_read_fault = Some(ReadFault::Truncated);
            }
            WriteFault::AfterCommitReadBlocks => drive.target_read_blocks = true,
            _ => {}
        }
        if let Some(source) = &mut drive.conditional_trash {
            if source.edit_on_overwrite {
                source.edit_on_overwrite = false;
                source.etag = Some(NEWER_REVISION);
            }
        }
        if drive.replace_source_after_target_write {
            drive.replace_source_after_target_write = false;
            drive.source.object.key.stable_id = StableId("replacement-after-write".into());
            drive.source.bytes = RACED.to_vec();
        }
        if !matches!(fault, WriteFault::None) {
            return Err(BackendError::Network(NetworkErrorDetail {
                message: "synthetic write timeout".into(),
                is_timeout: true,
            }));
        }
        Ok(WriteOutcome {
            ticket: OperationTicket {
                id: TicketId(drive.writes as u64),
                kind: OperationKind::Copy,
            },
            stable_id: Some(drive.target.object.key.stable_id.clone()),
            etag: None,
        })
    }

    async fn write_object(
        &self,
        _: &ObjectRef,
        _: Vec<u8>,
        _: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite streams its snapshots")
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        assert_eq!(parent.key.stable_id.0, "root");
        let folder = ObjectRef {
            key: ObjectKey {
                stable_id: StableId("created-folder-id".into()),
                ..parent.key.clone()
            },
            parent_stable_id: Some(parent.key.stable_id.clone()),
            display_path: name.into(),
            context: None,
            local_path_is_lossy: false,
        };
        assert!(lock(&self.0)
            .created_folder
            .replace(folder.clone())
            .is_none());
        Ok(folder)
    }

    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!("exact overwrite does not use server-side copy")
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        let source_name = src.display_path.rsplit('/').next().unwrap_or_default();
        let destination_name = dst.display_path.rsplit('/').next().unwrap_or_default();
        self.move_with_identity(
            src,
            dst,
            ExactMoveOptions {
                name: (source_name != destination_name).then_some(destination_name),
                on_conflict: options.on_conflict,
                expected_name: None,
            },
        )
        .await?;
        Ok(OperationTicket {
            id: TicketId(999),
            kind: OperationKind::Move,
        })
    }

    fn move_preserves_stable_ids(&self) -> bool {
        lock(&self.0).can_rename
    }

    async fn trash_if_match(
        &self,
        object: &ObjectRef,
        expected: &str,
    ) -> Result<OperationTicket, BackendError> {
        let (ticket, after_commit) = {
            let mut drive = lock(&self.0);
            if let Some(index) = drive
                .created_files
                .iter()
                .position(|file| file.object.key == object.key)
            {
                if drive
                    .created_file_etags
                    .get(&object.key.stable_id)
                    .map(String::as_str)
                    != Some(expected)
                {
                    return Err(BackendError::Conflict {
                        object: Box::new(object.clone()),
                    });
                }
                drive.created_files.remove(index);
                drive.created_file_etags.remove(&object.key.stable_id);
                drive.trashed_ids.push(object.key.stable_id.clone());
                return Ok(OperationTicket {
                    id: TicketId(999),
                    kind: OperationKind::Delete,
                });
            }
            if drive.conditional_trash.as_ref().unwrap().etag != Some(expected) {
                return Err(BackendError::Conflict {
                    object: Box::new(object.clone()),
                });
            }
            if let Some(index) = drive
                .source_children
                .iter()
                .position(|child| child.object.key == object.key)
            {
                drive.source_children.remove(index);
                drive.trashed_ids.push(object.key.stable_id.clone());
                return Ok(OperationTicket {
                    id: TicketId(999),
                    kind: OperationKind::Delete,
                });
            }
            assert!(drive.source_exists);
            assert_ref(object, &drive.source.object);
            if drive.delete_fault {
                drive.delete_fault = false;
                return Err(BackendError::Network(NetworkErrorDetail {
                    message: "synthetic delete timeout".into(),
                    is_timeout: true,
                }));
            }
            let ticket = OperationTicket {
                id: TicketId(999),
                kind: OperationKind::Delete,
            };
            let after_commit = if drive.delete_after_commit_error || drive.delete_after_commit_wait
            {
                let wait = drive.delete_after_commit_wait;
                drive.delete_after_commit_error = false;
                drive.delete_after_commit_wait = false;
                Some((
                    wait,
                    drive.delete_after_commit_started.clone(),
                    drive.delete_after_commit_continue.clone(),
                ))
            } else {
                None
            };
            drive.source_exists = false;
            drive.source_at_original_path = false;
            drive.trashed_ids.push(object.key.stable_id.clone());
            (ticket, after_commit)
        };
        if let Some((wait, started, continue_delete)) = after_commit {
            if wait {
                started.notify_one();
                continue_delete.notified().await;
            }
            return Err(BackendError::Network(NetworkErrorDetail {
                message: "synthetic lost delete acknowledgement".into(),
                is_timeout: true,
            }));
        }
        Ok(ticket)
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        assert!(
            lock(&self.0).conditional_trash.is_none(),
            "conditional cleanup used unconditional delete"
        );
        if matches!(mode, DeleteMode::Trash) {
            let mut drive = lock(&self.0);
            drive.trashed_ids.push(object.key.stable_id.clone());
            if let Some(index) = drive
                .created_files
                .iter()
                .position(|file| file.object.key.stable_id == object.key.stable_id)
            {
                drive.created_files.remove(index);
                drive.created_file_etags.remove(&object.key.stable_id);
                return Ok(OperationTicket {
                    id: TicketId(999),
                    kind: OperationKind::Delete,
                });
            }
            if drive
                .created_folder
                .as_ref()
                .is_some_and(|folder| folder.key.stable_id == object.key.stable_id)
            {
                drive.created_folder = None;
                return Ok(OperationTicket {
                    id: TicketId(999),
                    kind: OperationKind::Delete,
                });
            }
            return Err(BackendError::NotFound {
                object: Box::new(object.clone()),
            });
        }
        let (ticket, after_commit) = {
            let mut drive = lock(&self.0);
            let removed_from_directory = if object.key.stable_id.0 == TEST_SOURCE_DIR {
                // Model a recursive backend whose delete races with another client's create.
                if let Some(child) = drive.late_source_child.take() {
                    drive.source_children.push(child);
                }
                drive.source_directory = None;
                drive.source_children.clear();
                true
            } else if let Some(index) = drive
                .source_children
                .iter()
                .position(|file| file.object.key == object.key)
            {
                drive.source_children.remove(index);
                true
            } else {
                false
            };
            if removed_from_directory {
                return Ok(OperationTicket {
                    id: TicketId(999),
                    kind: OperationKind::Delete,
                });
            }
            if object.key.stable_id != drive.source.object.key.stable_id {
                return Err(BackendError::Unsupported {
                    operation: "delete non-source in synthetic Drive",
                });
            }
            if !drive.supports_delete {
                return Err(BackendError::Unsupported {
                    operation: "delete",
                });
            }
            if !drive.source_exists || object.key.stable_id != drive.source.object.key.stable_id {
                return Err(BackendError::NotFound {
                    object: Box::new(object.clone()),
                });
            }
            if drive.delete_fault {
                drive.delete_fault = false;
                return Err(BackendError::Network(NetworkErrorDetail {
                    message: "synthetic delete timeout".into(),
                    is_timeout: true,
                }));
            }
            let ticket = OperationTicket {
                id: TicketId(drive.writes as u64 + 1000),
                kind: OperationKind::Copy,
            };
            let after_commit = if drive.delete_after_commit_error || drive.delete_after_commit_wait
            {
                let wait = drive.delete_after_commit_wait;
                drive.delete_after_commit_error = false;
                drive.delete_after_commit_wait = false;
                Some((
                    wait,
                    drive.delete_after_commit_started.clone(),
                    drive.delete_after_commit_continue.clone(),
                ))
            } else {
                None
            };
            drive.source_exists = false;
            drive.source_at_original_path = false;
            (ticket, after_commit)
        };
        if let Some((wait, started, continue_delete)) = after_commit {
            if wait {
                started.notify_one();
                continue_delete.notified().await;
            }
            return Err(BackendError::Network(NetworkErrorDetail {
                message: "synthetic lost delete acknowledgement".into(),
                is_timeout: true,
            }));
        }
        Ok(ticket)
    }

    async fn move_with_identity(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: ExactMoveOptions<'_>,
    ) -> Result<Option<ExactMove>, BackendError> {
        let mut drive = lock(&self.0);
        let Some(folder) = drive.source_directory.as_ref() else {
            return Err(BackendError::NotFound {
                object: Box::new(src.clone()),
            });
        };
        if folder.key != src.key
            || options
                .expected_name
                .is_some_and(|name| name != src.display_path.rsplit('/').next().unwrap_or_default())
        {
            return Err(BackendError::Conflict {
                object: Box::new(src.clone()),
            });
        }
        let old_name = src
            .display_path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let new_name = options.name.unwrap_or(&old_name).to_owned();
        if src.parent_stable_id == dst.parent_stable_id && old_name == new_name {
            return Ok(None);
        }
        if !matches!(options.on_conflict, ConflictResolution::Fail) {
            return Err(BackendError::Unsupported {
                operation: "synthetic exact move conflict policy",
            });
        }
        let old_prefix = format!("{}/", src.display_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", dst.display_path.trim_end_matches('/'));
        for child in &mut drive.source_children {
            if let Some(suffix) = child.object.display_path.strip_prefix(&old_prefix) {
                child.object.display_path = format!("{new_prefix}{suffix}");
            }
        }
        if let Some(mut child) = drive.late_source_child.take() {
            if let Some(suffix) = child.object.display_path.strip_prefix(&old_prefix) {
                child.object.display_path = format!("{new_prefix}{suffix}");
            }
            drive.source_children.push(child);
        }
        let moved_path = virtual_root_path(&src.key.backend_id)
            .join(&dst.display_path)
            .to_string_lossy()
            .into_owned();
        let folder = drive
            .source_directory
            .as_mut()
            .expect("folder checked above");
        folder.display_path = moved_path;
        folder.parent_stable_id = dst.parent_stable_id.clone();
        let after = ObjectRef {
            parent_stable_id: dst.parent_stable_id.clone(),
            display_path: dst.display_path.clone(),
            ..src.clone()
        };
        Ok(Some(ExactMove {
            before: MoveEndpoint {
                object: src.clone(),
                name: old_name,
            },
            after: MoveEndpoint {
                object: after,
                name: new_name,
            },
        }))
    }

    async fn remove_empty_directory(&self, object: &ObjectRef) -> Result<bool, BackendError> {
        let mut drive = lock(&self.0);
        drive.remove_empty_directory_calls += 1;
        assert_eq!(object.key.stable_id.0, TEST_SOURCE_DIR);
        if !drive.supports_remove_empty_directory {
            return Err(BackendError::Unsupported {
                operation: "remove empty directory",
            });
        }
        if let Some(child) = drive.late_source_child.take() {
            // A concurrent create races the backend's atomic emptiness check.
            drive.source_children.push(child);
        }
        if !drive.source_children.is_empty() {
            return Ok(false);
        }
        drive.source_directory = None;
        Ok(true)
    }

    fn capabilities(&self) -> CapabilitySet {
        let drive = lock(&self.0);
        CapabilitySet {
            can_rename: drive.can_rename,
            can_trash: true,
            can_permanently_delete: drive.supports_delete,
            can_conditional_trash: drive.conditional_trash.is_some(),
            can_pin_move_source: drive.can_pin_move_source,
            can_etag: drive.conditional_trash.is_some(),
            ..CapabilitySet::default()
        }
    }
}

fn assert_ref(actual: &ObjectRef, expected: &ObjectRef) {
    assert_eq!(actual.key, expected.key);
    assert_eq!(actual.parent_stable_id, expected.parent_stable_id);
    assert_eq!(actual.display_path, expected.display_path);
    assert_eq!(actual.local_path_is_lossy, expected.local_path_is_lossy);
}

struct Fixture {
    runtime: Arc<AppRuntime>,
    drive: Arc<MemoryDrive>,
    source: ObjectRef,
    target: ObjectRef,
    destination: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        *lock(&runtime.drive_overwrites.store) = Some(SnapshotStore::new_in(temp.path()).unwrap());
        let backend = BackendId("google-drive:overwrite-test".into());
        let root_id = StableId("root".into());
        let file = |id: &str, name: &str, bytes: &[u8]| File {
            object: ObjectRef {
                key: ObjectKey {
                    backend_id: backend.clone(),
                    stable_id: StableId(id.into()),
                },
                parent_stable_id: Some(root_id.clone()),
                display_path: name.into(),
                context: None,
                local_path_is_lossy: false,
            },
            bytes: bytes.to_vec(),
        };
        let source_file = file("source-id", "source.bin", AFTER);
        let target_file = file("target-id", "target.bin", BEFORE);
        let root = virtual_root_path(&backend);
        let source = ObjectRef {
            display_path: root
                .join(&source_file.object.display_path)
                .to_str()
                .unwrap()
                .into(),
            ..source_file.object.clone()
        };
        let target = target_file.object.clone();
        let destination = root.join(&target.display_path);
        let drive = Arc::new(MemoryDrive(Mutex::new(DriveState {
            source: source_file,
            target: target_file,
            created_files: Vec::new(),
            created_file_etags: HashMap::new(),
            created_folder: None,
            source_directory: None,
            source_children: Vec::new(),
            late_source_child: None,
            trashed_ids: Vec::new(),
            next_created_id: 0,
            writes: 0,
            write_fault: WriteFault::None,
            target_read_fault: None,
            target_read_blocks: false,
            target_read_notify: Arc::new(Notify::new()),
            source_content_type: "application/octet-stream".into(),
            source_metadata_size: Some(AFTER.len() as u64),
            source_read_length: Some(AFTER.len() as u64),
            source_read_blocks: false,
            source_read_notify: Arc::new(Notify::new()),
            post_eof_identity_probe: None,
            mutate_target_after_source_read: false,
            replace_source_after_target_write: false,
            supports_delete: true,
            can_rename: false,
            can_pin_move_source: false,
            supports_remove_empty_directory: false,
            conditional_trash: Some(ConditionalTrash {
                etag: Some(ORIGINAL_REVISION),
                edit_on_overwrite: false,
                omit_create_etag: false,
            }),
            source_exists: true,
            source_at_original_path: true,
            source_stat_unknown: false,
            delete_fault: false,
            delete_after_commit_error: false,
            delete_after_commit_wait: false,
            delete_after_commit_started: Arc::new(Notify::new()),
            delete_after_commit_continue: Arc::new(Notify::new()),
            remove_empty_directory_calls: 0,
            source_id_seq: 0,
        })));
        runtime.register_remote_backend(
            backend,
            "Synthetic Drive".into(),
            root_id,
            VolumeKind::OtherNetwork,
            drive.clone(),
        );
        Self {
            runtime,
            drive,
            source,
            target,
            destination,
            _temp: temp,
        }
    }

    async fn overwrite(&self) -> Result<(u64, UndoItem), String> {
        self.overwrite_with_evidence(&DestinationWriteEvidence::default())
            .await
    }

    async fn overwrite_with_evidence(
        &self,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        self.overwrite_with_control(evidence, &TransferControl::default())
            .await
    }

    async fn overwrite_with_control(
        &self,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        self.overwrite_for_transfer(TRANSFER, evidence, control)
            .await
    }

    async fn overwrite_for_transfer(
        &self,
        transfer: Transfer,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        let dst = self.runtime.resolve_backend(&self.destination);
        let (progress, _receiver) = watch::channel(ProgressInfo::single_file(0, None, false));
        self.runtime
            .overwrite_drive_file(
                &self.source,
                &self.destination,
                &dst,
                &self.target,
                transfer,
                &progress,
                control,
                evidence,
            )
            .await
    }

    async fn replay(&self, item: &UndoItem, undo: bool) -> Result<(), String> {
        self.runtime.replay_drive_overwrite(item, undo).await
    }

    async fn drive_move(&self) -> Result<(u64, UndoItem), String> {
        self.drive_move_with_evidence(&DestinationWriteEvidence::default())
            .await
    }

    async fn drive_move_with_evidence(
        &self,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        self.drive_move_with_control(evidence, &TransferControl::default())
            .await
    }

    async fn drive_move_with_control(
        &self,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        self.drive_move_for_transfer(TRANSFER, evidence, control)
            .await
    }

    async fn drive_move_for_transfer(
        &self,
        transfer: Transfer,
        evidence: &DestinationWriteEvidence,
        control: &TransferControl,
    ) -> Result<(u64, UndoItem), String> {
        let dst = self.runtime.resolve_backend(&self.destination);
        let (progress, _receiver) = watch::channel(ProgressInfo::single_file(0, None, false));
        self.runtime
            .move_drive_file(
                &self.source,
                &self.destination,
                &dst,
                &self.target,
                transfer,
                &progress,
                control,
                evidence,
            )
            .await
    }

    fn ordered_source_directory(&self, children: &[(&str, &[u8])]) -> ObjectRef {
        let root = virtual_root_path(&self.target.key.backend_id);
        let mut directory = self.source.clone();
        directory.key.stable_id = StableId(TEST_SOURCE_DIR.into());
        directory.display_path = "test-source".into();
        let mut drive = lock(&self.drive.0);
        drive.source_directory = Some(directory.clone());
        drive.source_children = children
            .iter()
            .enumerate()
            .map(|(index, (name, bytes))| File {
                object: ObjectRef {
                    key: ObjectKey {
                        stable_id: StableId(format!("test-child-{index}")),
                        ..directory.key.clone()
                    },
                    parent_stable_id: Some(directory.key.stable_id.clone()),
                    display_path: format!("test-source/{name}"),
                    context: None,
                    local_path_is_lossy: false,
                },
                bytes: bytes.to_vec(),
            })
            .collect();
        directory.display_path = root
            .join(&directory.display_path)
            .to_string_lossy()
            .into_owned();
        directory
    }

    // Drive-specific transfer hooks require the concrete production adapter; keep this
    // synthetic source generic when the tests are about Drive-destination rollback.
    fn register_remote_source_backend(&self, mut source: ObjectRef) -> (ObjectRef, BackendId) {
        let backend_id = BackendId(TEST_REMOTE_SOURCE_BACKEND.into());
        let root_id = StableId("root".into());
        let source_path = virtual_root_path(&backend_id)
            .join("test-source")
            .to_string_lossy()
            .into_owned();
        {
            let mut drive = lock(&self.drive.0);
            let directory = drive
                .source_directory
                .as_mut()
                .expect("source directory was prepared");
            directory.key.backend_id = backend_id.clone();
            directory.parent_stable_id = Some(root_id.clone());
            directory.display_path = source_path.clone();
            for child in &mut drive.source_children {
                child.object.key.backend_id = backend_id.clone();
            }
        }
        source.key.backend_id = backend_id.clone();
        source.parent_stable_id = Some(root_id.clone());
        source.display_path = source_path;
        self.runtime.register_remote_backend(
            backend_id.clone(),
            "Synthetic remote source".into(),
            root_id,
            VolumeKind::OtherNetwork,
            self.drive.clone(),
        );
        (source, backend_id)
    }

    fn assert_target(&self, expected: &ObjectRef, bytes: &[u8], writes: usize) {
        let drive = lock(&self.drive.0);
        assert_ref(&drive.target.object, expected);
        assert_eq!(drive.target.bytes, bytes);
        assert_eq!(drive.writes, writes);
    }

    fn assert_source(&self, exists: bool, bytes: &[u8]) {
        let drive = lock(&self.drive.0);
        assert_eq!(drive.source_exists, exists);
        if exists {
            assert_eq!(drive.source.bytes, bytes);
        }
    }

    fn source_id(&self) -> StableId {
        lock(&self.drive.0).source.object.key.stable_id.clone()
    }

    fn block_post_eof_source_identity(&self) -> Arc<Notify> {
        let probe = PostEofIdentityProbe::default();
        let entered = probe.entered.clone();
        lock(&self.drive.0).post_eof_identity_probe = Some(probe);
        entered
    }

    fn recovery(&self) -> Option<Recovery> {
        self.runtime
            .drive_overwrites
            .reserve(&self.target)
            .unwrap()
            .saved()
    }
}

#[tokio::test]
async fn directory_copy_rolls_back_new_drive_children_after_later_overwrite_failure() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[
        ("a-new.bin", b"new child"),
        ("b-overwrite.bin", b"replacement"),
    ]);
    let (source, _) = fixture.register_remote_source_backend(source);
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.object.display_path = "b-overwrite.bin".into();
        drive.write_fault = WriteFault::BeforeCommit;
    }
    let job_id = JobId(9_101_000);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    let result = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await;
    let error = result.unwrap_err();
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.writes, 2, "both children tried to write: {error:?}");
    assert_eq!(drive.source_children[0].bytes, b"new child");
    assert_eq!(drive.source_children[1].bytes, b"replacement");
    assert!(drive.created_files.is_empty());
    assert_eq!(drive.trashed_ids, [StableId("created-id-1".into())]);
    assert_eq!(
        drive.target.object.key.stable_id,
        StableId("target-id".into())
    );
    assert_eq!(drive.target.bytes, BEFORE);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_empty_created_drive_folder_during_rollback() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("a-fail.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    lock(&fixture.drive.0).write_fault = WriteFault::CreateFails;
    let job_id = JobId(9_101_001);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);

    let error = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Skip,
            0,
        )
        .await
        .unwrap_err();

    assert!(
        error.message().contains("synthetic create failure"),
        "{error:?}"
    );
    assert!(
        error
            .message()
            .contains("cannot safely trash created Drive directory"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_folder.is_some());
    assert!(drive.created_files.is_empty());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_late_child_added_after_empty_rollback_probe() {
    use crate::runtime::transfer_driver::tests::{
        install_directory_child_pause, install_drive_folder_rollback_pause,
    };

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("a-owned.bin", AFTER), ("b-gone.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_011);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let child_pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = child_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }

    let rollback_pause = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_children.remove(1);
        install_drive_folder_rollback_pause(&job_id)
    };
    child_pause.release.notify_one();
    tokio::select! {
        () = rollback_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive folder rollback: {result:?}"),
    }

    let late_child = {
        let mut late = fixture.target.clone();
        late.key.stable_id = StableId("late-child-id".into());
        late.display_path = "new-folder/late.bin".into();
        late.parent_stable_id = Some(StableId("created-folder-id".into()));
        lock(&fixture.drive.0).created_files.push(File {
            object: late.clone(),
            bytes: RACED.to_vec(),
        });
        late
    };
    rollback_pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error
            .message()
            .contains("cannot safely trash created Drive directory"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.trashed_ids, [StableId("created-id-1".into())]);
    assert!(drive.created_folder.is_some());
    assert_eq!(drive.created_files.len(), 1);
    assert_ref(&drive.created_files[0].object, &late_child);
    assert_eq!(drive.created_files[0].bytes, RACED);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_preserves_created_file_when_write_has_no_etag() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    lock(&fixture.drive.0)
        .conditional_trash
        .as_mut()
        .unwrap()
        .omit_create_etag = true;
    let source = fixture.ordered_source_directory(&[("a-owned.bin", AFTER), ("b-gone.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_014);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let child_pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = child_pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }

    lock(&fixture.drive.0).source_children.remove(1);
    child_pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("without a strong ETag"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.created_files.len(), 1);
    assert_eq!(drive.created_files[0].bytes, AFTER);
    assert!(drive.created_file_etags.is_empty());
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_folder.is_some());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_does_not_trash_concurrent_skipped_child_after_later_failure() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let root = virtual_root_path(&fixture.target.key.backend_id);
    let destination = root.join("new-folder");
    let source = fixture.ordered_source_directory(&[("a-raced.bin", AFTER), ("b-fail.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let mut raced = fixture.target.clone();
    raced.key.stable_id = StableId("concurrent-id".into());
    raced.display_path = "new-folder/a-raced.bin".into();
    raced.parent_stable_id = Some(StableId("created-folder-id".into()));
    let raced_path = root.join(&raced.display_path);
    lock(&fixture.drive.0).write_fault = WriteFault::CreateFails;
    let guidance = fixture.runtime.backend_error_guidance();
    fixture
        .runtime
        .ensure_transfer_destination_listing(root.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    // The child is necessarily absent before its parent is created.
    fixture.runtime.remember_negative_path(
        &raced.key.backend_id,
        raced_path.to_str().unwrap(),
        crate::runtime::NegativeCacheKind::MissingPath,
    );
    let job_id = JobId(9_101_002);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        false,
        ConflictResolution::Skip,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    assert!(!fixture
        .runtime
        .path_exists(&raced_path, &guidance)
        .await
        .unwrap());
    lock(&fixture.drive.0).created_files.push(File {
        object: raced.clone(),
        bytes: RACED.to_vec(),
    });
    // Publish the new listing entry and invalidate the negative cache before Skip checks it.
    fixture
        .runtime
        .ensure_transfer_destination_listing(destination.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    fixture
        .runtime
        .clear_negative_path(&raced.key.backend_id, raced_path.to_str().unwrap());
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("synthetic create failure"),
        "{error:?}"
    );
    assert!(
        error
            .message()
            .contains("created Drive directory was not empty during rollback"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.writes, 1, "only the later sibling tried to write");
    assert!(
        drive.trashed_ids.is_empty(),
        "Trashed IDs: {:?}",
        drive.trashed_ids
    );
    assert_eq!(drive.created_files.len(), 1);
    assert_ref(&drive.created_files[0].object, &raced);
    assert_eq!(drive.created_files[0].bytes, RACED);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_copy_reports_an_unidentified_create_without_trashing_it() {
    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("unidentified.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    lock(&fixture.drive.0).write_fault = WriteFault::CreateWithoutId;
    let job_id = JobId(9_101_003);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let error = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .unwrap_err();
    assert!(
        error.message().contains("no exact ID returned"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.created_files.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_keeps_a_remote_child_added_after_enumeration() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("copied.bin", AFTER)]);
    let (source, source_backend) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_004);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    lock(&fixture.drive.0).source_children.push(File {
        object: ObjectRef {
            key: ObjectKey {
                backend_id: source_backend,
                stable_id: StableId("late-child".into()),
            },
            parent_stable_id: Some(StableId(TEST_SOURCE_DIR.into())),
            display_path: "test-source/unvisited.bin".into(),
            context: None,
            local_path_is_lossy: false,
        },
        bytes: RACED.to_vec(),
    });
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error.message().contains("Drive Move source changed"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 2);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.created_files.len(), 1);
    assert_eq!(
        drive.created_files[0].object.display_path,
        "new-folder/copied.bin"
    );
    assert_eq!(drive.created_files[0].bytes, AFTER);
    assert!(drive
        .source_children
        .iter()
        .any(
            |child| child.object.display_path == "test-source/unvisited.bin"
                && child.bytes == RACED
        ));
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_refreshes_an_empty_remote_source_before_removing_it() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[]);
    let (source, source_backend) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("empty-folder");
    let job_id = JobId(9_101_010);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach remote source cleanup: {result:?}"),
    }
    lock(&fixture.drive.0).source_children.push(File {
        object: ObjectRef {
            key: ObjectKey {
                backend_id: source_backend,
                stable_id: StableId("late-child".into()),
            },
            parent_stable_id: Some(StableId(TEST_SOURCE_DIR.into())),
            display_path: "test-source/late.bin".into(),
            context: None,
            local_path_is_lossy: false,
        },
        bytes: RACED.to_vec(),
    });
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error.message().contains("source changed before deletion"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert!(drive.created_files.is_empty());
    assert_eq!(drive.remove_empty_directory_calls, 0);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_uses_exact_identity_without_recursive_delete() {
    for race in [true, false] {
        let fixture = Fixture::new();
        let source = fixture.ordered_source_directory(&[if race {
            ("late.bin", RACED)
        } else {
            ("copied.bin", AFTER)
        }]);
        if race {
            // A concurrent child must move with its parent, not be erased by cleanup.
            let mut drive = lock(&fixture.drive.0);
            drive.late_source_child = drive.source_children.pop();
        }
        lock(&fixture.drive.0).can_rename = true;
        let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
        let job_id = JobId(9_101_011);
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let outcome = Arc::clone(&fixture.runtime)
            .apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem {
                    source,
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: false,
                },
                true,
                ConflictResolution::Fail,
                0,
            )
            .await
            .expect("Google Drive moves the folder by exact identity");

        assert!(outcome.applied);
        assert_eq!(
            outcome.installed_path.as_deref(),
            Some(destination.to_string_lossy().as_ref())
        );
        let drive = lock(&fixture.drive.0);
        let moved = drive
            .source_directory
            .as_ref()
            .expect("folder is preserved");
        assert_eq!(moved.display_path, destination.to_string_lossy());
        assert_eq!(moved.key.stable_id.0, TEST_SOURCE_DIR);
        assert_eq!(moved.parent_stable_id, Some(StableId("root".into())));
        assert!(drive.created_folder.is_none());
        assert!(drive.created_files.is_empty());
        assert!(drive.trashed_ids.is_empty());
        assert_eq!(drive.remove_empty_directory_calls, 0);
        assert!(drive.late_source_child.is_none());
        let [child] = drive.source_children.as_slice() else {
            panic!("the original or concurrent child must remain under the moved folder");
        };
        assert_eq!(
            child.object.display_path,
            if race {
                "new-folder/late.bin"
            } else {
                "new-folder/copied.bin"
            }
        );
        assert_eq!(child.bytes, if race { RACED } else { AFTER });
        fixture.runtime.cancel_job(&job_id);
    }
}

#[tokio::test]
async fn remote_directory_move_checks_cleanup_before_trashing_children() {
    use crate::runtime::negative_cache::NegativeCacheKind;
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    for race in [true, false] {
        let fixture = Fixture::new();
        let mut children = vec![("copied.bin", AFTER)];
        if race {
            children.push(("late.bin", RACED));
        }
        let source = fixture.ordered_source_directory(&children);
        let (source, source_backend) = fixture.register_remote_source_backend(source);
        let mut late_child = if race {
            Some(
                lock(&fixture.drive.0)
                    .source_children
                    .pop()
                    .expect("late child prepared"),
            )
        } else {
            None
        };
        lock(&fixture.drive.0).supports_remove_empty_directory = race;
        let source_path = source.display_path.clone();
        let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
        let job_id = JobId(if race { 9_101_012 } else { 9_101_013 });
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let pause = install_drive_move_cleanup_pause(&job_id);
        let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            true,
            ConflictResolution::Fail,
            0,
        ));
        tokio::select! {
            () = pause.entered.notified() => {}
            result = &mut transfer => panic!("transfer did not reach remote source cleanup: {result:?}"),
        }
        fixture.runtime.remember_negative_path(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        );
        assert!(fixture.runtime.negative_cache_contains(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        ));
        // This child is hidden from the listing until the atomic empty-only probe.
        if let Some(child) = late_child.take() {
            lock(&fixture.drive.0).late_source_child = Some(child);
        }
        pause.release.notify_one();
        let error = transfer.await.unwrap().unwrap_err();
        if race {
            assert!(
                error.message().contains("source changed before deletion"),
                "{error:?}"
            );
        } else {
            assert!(
                error
                    .message()
                    .contains("could not safely remove source directory"),
                "{error:?}"
            );
        }

        let drive = lock(&fixture.drive.0);
        let source_directory = drive
            .source_directory
            .as_ref()
            .expect("source directory remains after incomplete Move");
        assert_eq!(source_directory.key.backend_id, source_backend);
        assert_eq!(source_directory.display_path, source_path);
        assert_eq!(drive.remove_empty_directory_calls, 1);
        assert_eq!(drive.created_files.len(), 1);
        assert_eq!(drive.created_files[0].bytes, AFTER);
        assert!(drive.created_folder.is_some());
        assert!(drive.trashed_ids.is_empty());
        assert!(drive.late_source_child.is_none());
        if race {
            assert_eq!(drive.source_children.len(), 2);
            assert!(drive.source_children.iter().any(|child| {
                child.object.display_path == "test-source/late.bin" && child.bytes == RACED
            }));
        } else {
            let [child] = drive.source_children.as_slice() else {
                panic!("unsupported cleanup must not trash the copied source child");
            };
            assert_eq!(child.object.display_path, "test-source/copied.bin");
            assert_eq!(child.bytes, AFTER);
        }
        drop(drive);
        assert!(!fixture.runtime.negative_cache_contains(
            &source_backend,
            &source_path,
            NegativeCacheKind::MissingPath,
        ));
        fixture.runtime.cancel_job(&job_id);
    }
}

#[tokio::test]
async fn directory_move_deletes_remote_tree_after_verified_copies() {
    let fixture = Fixture::new();
    let source =
        fixture.ordered_source_directory(&[("a-first.bin", AFTER), ("b-second.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_007);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let outcome = Arc::clone(&fixture.runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source,
                destination_path: destination.to_string_lossy().into_owned(),
                installed_path: None,
                undoable: false,
            },
            true,
            ConflictResolution::Fail,
            0,
        )
        .await
        .expect("verified copies and atomic empty-only cleanup complete the Move");

    assert!(outcome.applied);
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_none());
    assert!(drive.source_children.is_empty());
    assert_eq!(
        drive.trashed_ids,
        [
            StableId("test-child-0".into()),
            StableId("test-child-1".into())
        ]
    );
    assert_eq!(drive.remove_empty_directory_calls, 2);
    assert_eq!(drive.created_files.len(), 2);
    let mut names = drive
        .created_files
        .iter()
        .map(|file| file.object.display_path.clone())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "new-folder/a-first.bin".to_string(),
            "new-folder/b-second.bin".to_string()
        ]
    );
    for file in &drive.created_files {
        assert_eq!(file.bytes, AFTER);
    }
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_preserves_source_when_remote_destination_changes_after_copy() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("victim.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id).join("new-folder");
    let job_id = JobId(9_101_008);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Fail,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive Move cleanup: {result:?}"),
    }
    // The copy already reached Drive; changing it must block source deletion.
    lock(&fixture.drive.0).created_files[0].bytes = RACED.to_vec();
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();
    assert!(
        error.message().contains("verify")
            || error.message().contains("mismatch")
            || error.message().contains("Drive Move"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.source_children[0].bytes, AFTER);
    assert_eq!(drive.created_files[0].bytes, RACED);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_overwrite_keeps_remote_source_when_destination_changes_before_cleanup() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("target.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    lock(&fixture.drive.0).supports_remove_empty_directory = true;
    let destination = virtual_root_path(&fixture.target.key.backend_id);
    let job_id = JobId(9_101_009);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_drive_move_cleanup_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Overwrite,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach Drive Move cleanup: {result:?}"),
    }
    lock(&fixture.drive.0).target.bytes = RACED.to_vec();
    pause.release.notify_one();
    let error = transfer.await.unwrap().unwrap_err();

    assert!(
        error
            .message()
            .contains("destination changed before source deletion"),
        "{error:?}"
    );
    let drive = lock(&fixture.drive.0);
    assert!(drive.source_directory.is_some());
    assert_eq!(drive.source_children.len(), 1);
    assert!(drive.trashed_ids.is_empty());
    assert_eq!(drive.source_children[0].bytes, AFTER);
    assert_eq!(drive.target.bytes, RACED);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn directory_move_skip_preserves_even_the_remote_source_child_that_was_copied() {
    use crate::runtime::transfer_driver::tests::install_directory_child_pause;

    let fixture = Fixture::new();
    let source = fixture.ordered_source_directory(&[("skipped.bin", AFTER), ("copied.bin", AFTER)]);
    let (source, _) = fixture.register_remote_source_backend(source);
    let root = virtual_root_path(&fixture.target.key.backend_id);
    let destination = root.join("new-folder");
    let mut raced = fixture.target.clone();
    raced.key.stable_id = StableId("concurrent-id".into());
    raced.display_path = "new-folder/skipped.bin".into();
    raced.parent_stable_id = Some(StableId("created-folder-id".into()));
    let guidance = fixture.runtime.backend_error_guidance();
    let job_id = JobId(9_101_005);
    fixture
        .runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let pause = install_directory_child_pause(&job_id);
    let mut transfer = tokio::spawn(Arc::clone(&fixture.runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source,
            destination_path: destination.to_string_lossy().into_owned(),
            installed_path: None,
            undoable: false,
        },
        true,
        ConflictResolution::Skip,
        0,
    ));
    tokio::select! {
        () = pause.entered.notified() => {}
        result = &mut transfer => panic!("transfer did not reach its first child: {result:?}"),
    }
    lock(&fixture.drive.0).created_files.push(File {
        object: raced,
        bytes: RACED.to_vec(),
    });
    fixture
        .runtime
        .ensure_transfer_destination_listing(destination.to_str().unwrap(), &guidance)
        .await
        .unwrap();
    pause.release.notify_one();
    let outcome = transfer
        .await
        .unwrap()
        .expect("a skipped child is a successful partial operation");

    assert!(!outcome.applied);
    let drive = lock(&fixture.drive.0);
    assert_eq!(drive.source_children.len(), 2);
    assert_eq!(drive.writes, 1);
    assert_eq!(drive.created_files[0].bytes, RACED);
    assert_eq!(
        drive.created_files[1].object.display_path,
        "new-folder/copied.bin"
    );
    assert_eq!(drive.created_files[1].bytes, AFTER);
    drop(drive);
    fixture.runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn local_directory_move_to_drive_fails_closed_before_overwrite() {
    for (index, with_child) in [true, false].into_iter().enumerate() {
        let fixture = Fixture::new();
        let source = tempfile::tempdir().unwrap();
        let source_file = source.path().join("target.bin");
        if with_child {
            std::fs::write(&source_file, AFTER).unwrap();
        }
        let source_ref = ObjectRef {
            display_path: source.path().to_str().unwrap().into(),
            ..fixture
                .runtime
                .object_ref_for_drop_path(source.path())
                .unwrap()
        };
        let job_id = JobId(9_101_006 + index as u64);
        fixture
            .runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let (outcome, receipts) = Arc::clone(&fixture.runtime)
            .apply_pending_item_recording(
                job_id.clone(),
                0,
                (
                    PendingFileItem {
                        source: source_ref,
                        destination_path: virtual_root_path(&fixture.target.key.backend_id)
                            .to_string_lossy()
                            .into_owned(),
                        installed_path: None,
                        undoable: false,
                    },
                    None,
                    None,
                ),
                true,
                false,
                ConflictResolution::Overwrite,
                0,
            )
            .await;
        let error = outcome.expect_err("LocalFS cross-backend directory Move is unsupported");
        assert_eq!(
            error,
            crate::runtime::TransferFailure::Error(
                fixture
                    .runtime
                    .backend_error_guidance()
                    .cross_backend_move_unsupported
                    .clone(),
            )
        );
        assert!(receipts.is_empty());
        assert!(source.path().is_dir());
        if with_child {
            assert_eq!(std::fs::read(&source_file).unwrap(), AFTER);
        }
        fixture.assert_target(&fixture.target, BEFORE, 0);
        let drive = lock(&fixture.drive.0);
        assert!(drive.created_files.is_empty());
        assert!(drive.trashed_ids.is_empty());
        drop(drive);
        fixture.runtime.cancel_job(&job_id);
    }
}

#[tokio::test]
async fn exact_overwrite_undo_and_redo_keep_the_target_identity() {
    let f = Fixture::new();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    assert_ref(&item.drive_overwrite.as_ref().unwrap().0.target, &f.target);
    f.assert_target(&f.target, AFTER, 1);

    // Redo must use the captured bytes, not the live source.
    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
    f.replay(&item, false).await.unwrap();
    f.assert_target(&f.target, AFTER, 3);
}

#[tokio::test]
async fn cancel_interrupts_a_blocked_snapshot_capture_before_any_write() {
    let fixture = Fixture::new();
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_content_type = "application/vnd.google-apps.document".into();
        drive.source_metadata_size = None;
        drive.source_read_length = None;
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_control = control.clone();
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    source_read_notify.notified().await;
    control.cancel();
    assert_eq!(task.await.unwrap().unwrap_err(), "transfer canceled");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
}

#[tokio::test]
async fn unknown_length_workspace_export_source_is_staged_before_overwrite() {
    let f = Fixture::new();
    {
        let mut state = lock(&f.drive.0);
        state.source_content_type = "application/vnd.google-apps.document".into();
        state.source_metadata_size = None;
        state.source_read_length = None;
    }

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn undo_refuses_changed_bytes_before_writing() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("bytes no longer match"), "{error}");
    f.assert_target(&f.target, CHANGED, 1);
}

#[tokio::test]
async fn undo_refuses_a_different_stable_id_even_with_matching_bytes() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    let mut replacement = f.target.clone();
    replacement.key.stable_id = StableId("replacement-id".into());
    lock(&f.drive.0).target.object = replacement.clone();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(
        error.contains("file identity changed") || error.contains("not found"),
        "{error}"
    );
    f.assert_target(&replacement, AFTER, 1);
}

#[tokio::test]
async fn a_committed_write_with_a_lost_acknowledgement_is_applied_once() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::AfterCommit;

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn a_new_transfer_reconciles_an_abandoned_write_and_captures_current_source() {
    for (fault, before) in [
        (WriteFault::BeforeCommitUnreadable, BEFORE),
        (WriteFault::AfterCommitUnreadable, AFTER),
    ] {
        let fixture = Fixture::new();
        lock(&fixture.drive.0).write_fault = fault;
        let first_evidence = DestinationWriteEvidence::default();
        assert!(fixture
            .overwrite_with_evidence(&first_evidence)
            .await
            .is_err());
        assert_eq!(
            first_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture
            .recovery()
            .is_some_and(|recovery| recovery.uncertain));

        {
            let mut drive = lock(&fixture.drive.0);
            drive.source.bytes = CHANGED.to_vec();
            drive.target_read_fault = None;
        }
        let second_evidence = DestinationWriteEvidence::default();
        let (bytes, item) = fixture
            .overwrite_for_transfer((JobId(2), 0), &second_evidence, &TransferControl::default())
            .await
            .unwrap();

        assert_eq!(bytes, CHANGED.len() as u64);
        assert_eq!(
            item.drive_overwrite.as_ref().unwrap().0.before.len(),
            before.len() as u64
        );
        assert_eq!(
            second_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture.recovery().is_none());
        fixture.assert_target(&fixture.target, CHANGED, 2);
    }
}

#[tokio::test]
async fn a_target_change_during_fresh_capture_keeps_the_old_recovery() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    {
        let mut drive = lock(&fixture.drive.0);
        drive.source.bytes = CHANGED.to_vec();
        drive.target_read_fault = None;
        drive.mutate_target_after_source_read = true;
    }

    let evidence = DestinationWriteEvidence::default();
    let error = fixture
        .overwrite_for_transfer((JobId(2), 0), &evidence, &TransferControl::default())
        .await
        .unwrap_err();

    assert!(error.contains("captured Drive target"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain && recovery.transfer == Some(TRANSFER)));
    fixture.assert_target(&fixture.target, RACED, 1);
}

#[tokio::test]
async fn a_new_transfer_keeps_uncertain_recovery_when_target_matches_neither_snapshot() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.bytes = CHANGED.to_vec();
        drive.target_read_fault = None;
        drive.source.bytes = b"new payload".to_vec();
    }
    let evidence = DestinationWriteEvidence::default();
    let error = fixture
        .overwrite_for_transfer((JobId(2), 0), &evidence, &TransferControl::default())
        .await
        .unwrap_err();

    assert!(error.contains("neither retained snapshot"));
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, CHANGED, 1);
}

#[tokio::test]
async fn cancel_at_post_eof_source_identity_keeps_previous_uncertain_recovery() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    let previous = fixture.recovery().unwrap();
    assert!(previous.uncertain);
    lock(&fixture.drive.0).target_read_fault = None;
    let entered = fixture.block_post_eof_source_identity();
    let control = TransferControl::default();
    let evidence = DestinationWriteEvidence::default();
    let overwrite = fixture.overwrite_for_transfer((JobId(2), 0), &evidence, &control);
    tokio::pin!(overwrite);

    tokio::select! {
        result = &mut overwrite => panic!("overwrite returned before the probe blocked: {:?}", result.err()),
        probe = tokio::time::timeout(PROBE_TIMEOUT, entered.notified()) =>
            probe.expect("source identity probe did not block after EOF"),
    }
    control.cancel();
    let error = tokio::time::timeout(PROBE_TIMEOUT, &mut overwrite)
        .await
        .expect("cancellation did not interrupt the post-EOF identity probe")
        .unwrap_err();
    assert_eq!(error, "transfer canceled");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    let retained = fixture.recovery().unwrap();
    assert!(retained.uncertain && retained.transfer == Some(TRANSFER));
    assert_eq!(retained.overwrite, previous.overwrite);
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn pause_restarts_post_eof_identity_without_recapturing_source_bytes() {
    let fixture = Fixture::new();
    let entered = fixture.block_post_eof_source_identity();
    let control = TransferControl::default();
    let evidence = DestinationWriteEvidence::default();
    let overwrite = fixture.overwrite_with_control(&evidence, &control);
    tokio::pin!(overwrite);

    tokio::select! {
        result = &mut overwrite => panic!("overwrite returned before the probe blocked: {:?}", result.err()),
        probe = tokio::time::timeout(PROBE_TIMEOUT, entered.notified()) =>
            probe.expect("source identity probe did not block after EOF"),
    }
    control.pause();
    // Reopening the source now would produce a stream that never yields bytes.
    lock(&fixture.drive.0).source_read_blocks = true;
    tokio::select! {
        biased;
        result = &mut overwrite => panic!("overwrite returned while paused: {:?}", result.err()),
        () = std::future::ready(()) => {}
    }
    fixture.assert_target(&fixture.target, BEFORE, 0);
    control.resume();
    tokio::time::timeout(PROBE_TIMEOUT, &mut overwrite)
        .await
        .expect("resume did not retry the post-EOF probe using the staged bytes")
        .unwrap();
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn cancel_during_ambiguous_reconciliation_keeps_recovery_snapshots() {
    let fixture = Arc::new(Fixture::new());
    let target_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.write_fault = WriteFault::AfterCommitReadBlocks;
        drive.target_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        task_fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    target_read_notify.notified().await;
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"));
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn an_unchanged_failed_write_keeps_snapshots_for_retry() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::BeforeCommit;

    let evidence = DestinationWriteEvidence::default();
    let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
    assert!(error.contains("synthetic write timeout"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    f.assert_target(&f.target, BEFORE, 1);
    let paths = {
        let saved = f
            .recovery()
            .expect("failed transfer should retain recovery");
        assert!(!saved.uncertain);
        let change = &saved.overwrite.0;
        [
            change.before.test_path().to_owned(),
            change.after.test_path().to_owned(),
        ]
    };
    assert!(paths.iter().all(|path| path.is_file()));

    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 2);
    assert!(f.recovery().is_none());
    assert!(paths.iter().all(|path| path.is_file()));
    drop(item);
    assert!(paths.iter().all(|path| !path.exists()));
}

#[tokio::test]
async fn malformed_or_truncated_target_capture_leaves_the_target_untouched() {
    let f = Fixture::new();
    for (fault, message) in [
        (
            ReadFault::WrongLengthHeader,
            "full stream matching the file size",
        ),
        (
            ReadFault::Truncated,
            "stream did not match its declared size",
        ),
    ] {
        lock(&f.drive.0).target_read_fault = Some(fault);
        let evidence = DestinationWriteEvidence::default();
        let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
        assert!(error.contains(message), "{error}");
        assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
        f.assert_target(&f.target, BEFORE, 0);
        assert!(f.recovery().is_none());
    }
}

#[tokio::test]
async fn snapshot_files_follow_undo_history_eviction_and_redo_clearing() {
    async fn snapshot_pair(fixture: &Fixture) -> (DriveOverwrite, [PathBuf; 2]) {
        let store = lock(&fixture.runtime.drive_overwrites.store)
            .as_ref()
            .unwrap()
            .clone();
        let before = store.capture(BEFORE).await.unwrap();
        let after = store.capture(AFTER).await.unwrap();
        let paths = [before.test_path().to_owned(), after.test_path().to_owned()];
        let overwrite = DriveOverwrite(Arc::new(Change {
            source: fixture.source.clone(),
            target: fixture.target.clone(),
            before,
            after,
            before_mtime: None,
            after_mtime: None,
            is_move: false,
            source_etag: None,
            recreated_source: Mutex::new(None),
        }));
        (overwrite, paths)
    }

    fn operation(
        source: &ObjectRef,
        target: &ObjectRef,
        overwrite: Option<DriveOverwrite>,
    ) -> UndoableOp {
        UndoableOp {
            kind: if overwrite.is_some() {
                UndoOpKind::DriveOverwrite
            } else {
                UndoOpKind::Copy
            },
            items: vec![UndoItem {
                source_path: PathBuf::from(&source.display_path),
                destination_path: PathBuf::from(&target.display_path),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: overwrite,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: SystemTime::UNIX_EPOCH,
        }
    }

    let fixture = Fixture::new();
    let mut journal = UndoJournal::with_limit(1);

    let (overwrite, redo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(redo_paths.iter().all(|path| path.is_file()));
    let redo_op = journal.pop_undo().unwrap();
    journal.push_redo(redo_op);
    assert!(redo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(redo_paths.iter().all(|path| !path.exists()));

    let (overwrite, undo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(undo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(undo_paths.iter().all(|path| !path.exists()));
}

#[tokio::test]
async fn drive_move_with_differing_content_preserves_destination_id_and_deletes_source() {
    let f = Fixture::new();
    let target_before = f.target.clone();
    let (bytes, item) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    let overwrite = item.drive_overwrite.as_ref().unwrap();
    assert!(overwrite.0.is_move);
    assert_ref(&overwrite.0.target, &target_before);
    // Destination ID is preserved, content is the captured source bytes.
    f.assert_target(&target_before, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    // Snapshots are retained by the journal entry.
    assert!(overwrite.0.before.test_path().is_file());
    assert!(overwrite.0.after.test_path().is_file());
}

#[tokio::test]
async fn drive_move_with_same_content_still_uses_snapshot_journal() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.target.bytes = AFTER.to_vec();
    }
    let target_before = f.target.clone();
    let (bytes, item) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    let overwrite = item.drive_overwrite.as_ref().unwrap();
    assert!(overwrite.0.is_move);
    // Same bytes: destination ID still preserved, source removed. The entry is a
    // DriveOverwrite (snapshot journal), never a generic newly-created path.
    f.assert_target(&target_before, AFTER, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_move_rejects_workspace_export_source_before_mutation() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.source_content_type = "application/vnd.google-apps.document".into();
        drive.source_metadata_size = None;
        drive.source_read_length = None;
    }
    let evidence = DestinationWriteEvidence::default();

    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();

    assert!(
        error.contains("binary files") || error.contains("known binary"),
        "{error}"
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_can_use_conditional_cleanup_without_permanent_delete() {
    let f = Fixture::new();
    lock(&f.drive.0).supports_delete = false;
    let (bytes, _) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_overwrite_refuses_pinned_move_sources_before_writing() {
    let f = Fixture::new();
    lock(&f.drive.0).can_pin_move_source = true;
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert_eq!(
        error,
        f.runtime
            .backend_error_guidance()
            .drive_existing_target_move_unsupported
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_refuses_missing_or_weak_source_etags_before_overwriting() {
    for etag in [None, Some("W/\"weak\"")] {
        let f = Fixture::new();
        lock(&f.drive.0).conditional_trash.as_mut().unwrap().etag = etag;
        let evidence = DestinationWriteEvidence::default();
        let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
        assert!(error.contains("strong ETag"), "{error}");
        assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
        f.assert_target(&f.target, BEFORE, 0);
        f.assert_source(true, AFTER);
        assert!(f.recovery().is_none());
    }
}

#[tokio::test]
async fn drive_move_refuses_permanent_delete_without_conditional_source_removal() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.conditional_trash = None;
        drive.supports_delete = true;
    }
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert_eq!(
        error,
        f.runtime
            .backend_error_guidance()
            .drive_existing_target_move_unsupported
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_preserves_source_when_delete_fails() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_fault = true;
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert!(
        error.contains("Drive move") || error.contains("not reconciled"),
        "{error}"
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    // Destination was overwritten (exact ID kept) but the source must survive.
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
    // Move recovery survives job cleanup and a new job can take over only after
    // checking the same exact source and one of the retained target snapshots.
    f.runtime
        .drive_overwrites
        .discard_unchanged(&JobId(1), Some(0));
    let saved = f.recovery().expect("move delete failure keeps recovery");
    assert!(saved.is_move);
    assert!(!saved.uncertain);
    let (_, item) = f
        .drive_move_for_transfer(
            (JobId(2), 0),
            &DestinationWriteEvidence::default(),
            &TransferControl::default(),
        )
        .await
        .unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_undo_restores_destination_and_source_with_new_source_id() {
    let f = Fixture::new();
    let target_before = f.target.clone();
    let source_id_before = f.source_id();
    let (_, item) = f.drive_move().await.unwrap();
    f.assert_source(false, AFTER);
    f.replay(&item, true).await.unwrap();
    // Destination preimage restored with the exact ID (two destination writes so
    // far, plus the recreated source makes three total writes).
    f.assert_target(&target_before, BEFORE, 3);
    // Source recreated from the snapshot; Drive cannot keep the old file ID.
    f.assert_source(true, AFTER);
    let source_id_after = f.source_id();
    assert_ne!(source_id_before, source_id_after);
    // Redo re-applies the move: destination gets source bytes, source deleted.
    f.replay(&item, false).await.unwrap();
    f.assert_target(&target_before, AFTER, 4);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn a_new_move_job_recovers_a_completed_delete_with_pending_snapshots() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.drive_move().await.is_err());
    assert!(f.recovery().is_some_and(|saved| saved.is_move));
    // Model a task loss after source deletion but before it cleared recovery.
    lock(&f.drive.0).source_exists = false;

    let (_, item) = f
        .drive_move_for_transfer(
            (JobId(2), 0),
            &DestinationWriteEvidence::default(),
            &TransferControl::default(),
        )
        .await
        .unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_cancel_after_ambiguous_write_keeps_recovery_for_retry() {
    let fixture = Arc::new(Fixture::new());
    let target_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.write_fault = WriteFault::AfterCommitReadBlocks;
        drive.target_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        task_fixture
            .drive_move_with_control(&task_evidence, &task_control)
            .await
    });
    target_read_notify.notified().await;
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    fixture.assert_target(&fixture.target, AFTER, 1);
    fixture.assert_source(true, AFTER);
    let recovery = fixture.recovery().expect("Move recovery retained");
    assert!(recovery.is_move && recovery.uncertain);

    lock(&fixture.drive.0).target_read_blocks = false;
    let (_, item) = fixture.drive_move().await.unwrap();
    fixture.assert_target(&fixture.target, AFTER, 1);
    fixture.assert_source(false, AFTER);
    assert!(fixture.recovery().is_none());
    fixture.replay(&item, true).await.unwrap();
    fixture.assert_target(&fixture.target, BEFORE, 3);
    fixture.assert_source(true, AFTER);
}

#[tokio::test]
async fn move_does_not_delete_a_source_replaced_during_the_destination_write() {
    let f = Fixture::new();
    lock(&f.drive.0).replace_source_after_target_write = true;
    let evidence = DestinationWriteEvidence::default();

    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();

    assert!(error.contains("source path"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, RACED);
    assert!(f.recovery().is_some_and(|saved| saved.is_move));
}

#[tokio::test]
async fn cancellation_after_source_delete_commit_keeps_the_move_undo_receipt() {
    let f = Arc::new(Fixture::new());
    let delete_notify = {
        let mut drive = lock(&f.drive.0);
        drive.delete_after_commit_wait = true;
        (
            drive.delete_after_commit_started.clone(),
            drive.delete_after_commit_continue.clone(),
        )
    };
    let control = Arc::new(TransferControl::default());
    let task_fixture = Arc::clone(&f);
    let task_control = Arc::clone(&control);
    let task = tokio::spawn(async move {
        task_fixture
            .drive_move_with_control(&DestinationWriteEvidence::default(), &task_control)
            .await
    });

    let (delete_started, continue_delete) = delete_notify;
    delete_started.notified().await;
    control.cancel();
    continue_delete.notify_one();
    let (_, item) = task.await.unwrap().unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_reconciles_a_lost_delete_acknowledgement() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_after_commit_error = true;

    let (_, item) = f.drive_move().await.unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());

    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
    f.replay(&item, false).await.unwrap();
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn redo_recovery_does_not_treat_a_source_moved_elsewhere_as_deleted() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.replay(&item, false).await.is_err());
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.is_move && !saved.undo));
    {
        let mut drive = lock(&f.drive.0);
        drive.source_at_original_path = false;
    }

    let error = f.replay(&item, false).await.unwrap_err();

    assert!(error.contains("still exists outside"), "{error}");
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.is_move && !saved.undo));
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn redo_recovery_keeps_uncertain_source_identity_probe() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.replay(&item, false).await.is_err());
    {
        let mut drive = lock(&f.drive.0);
        drive.source_at_original_path = false;
        drive.source_stat_unknown = true;
    }

    assert!(f.replay(&item, false).await.is_err());
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.is_move && !saved.undo));
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn move_undo_refuses_a_replacement_at_the_source_path_before_mutating_target() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    {
        let mut drive = lock(&f.drive.0);
        drive.source.object.key.stable_id = StableId("replacement-source-id".into());
        drive.source.bytes = RACED.to_vec();
        drive.source_exists = true;
        drive.source_at_original_path = true;
    }

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("unexpected entry"), "{error}");
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, RACED);
}

#[tokio::test]
async fn move_undo_refuses_a_source_moved_to_another_path() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    {
        let mut drive = lock(&f.drive.0);
        drive.source.object.display_path = "moved.bin".into();
        drive.source_exists = true;
    }

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("original path"), "{error}");
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_undo_refuses_changed_destination() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();
    let error = f.replay(&item, true).await.unwrap_err();
    assert!(
        error.contains("destination") || error.contains("snapshot"),
        "{error}"
    );
    // Failed undo leaves the live bytes alone and keeps the source deleted.
    f.assert_target(&f.target, CHANGED, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_move_redo_refuses_changed_source_bytes() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    // Corrupt the recreated source: undo must not have overwritten it, redo must refuse.
    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    // Undo again would see destination mismatch (already before) or source mismatch;
    // redo must verify source ID/content and refuse.
    let error = f.replay(&item, false).await.unwrap_err();
    assert!(
        error.contains("source") || error.contains("snapshot"),
        "{error}"
    );
}

#[tokio::test]
async fn drive_move_redo_verifies_source_and_preimage() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    // Change the destination preimage: redo must refuse before writing/deleting.
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();
    let error = f.replay(&item, false).await.unwrap_err();
    assert!(
        error.contains("preimage")
            || error.contains("snapshot")
            || error.contains("no longer match"),
        "{error}"
    );
    // Neither side is further mutated on a refused redo.
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_cancel_during_capture_keeps_no_write_and_no_recovery() {
    let fixture = Arc::new(Fixture::new());
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let mut task = tokio::spawn(async move {
        task_fixture
            .drive_move_with_control(&task_evidence, &task_control)
            .await
    });
    if tokio::time::timeout(
        std::time::Duration::from_secs(2),
        source_read_notify.notified(),
    )
    .await
    .is_err()
    {
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await {
            Ok(Ok(Err(error))) => panic!("move failed before source read: {error}"),
            Ok(Ok(Ok(_))) => panic!("move completed before source read"),
            Ok(Err(error)) => panic!("move task failed before source read: {error}"),
            Err(_) => panic!("move blocked before source read"),
        }
    }
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    fixture.assert_target(&fixture.target, BEFORE, 0);
    fixture.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_copy_does_not_discard_pending_move_recovery() {
    let f = Fixture::new();
    // Create an uncertain move recovery via a delete failure.
    lock(&f.drive.0).delete_fault = true;
    assert!(f.drive_move().await.is_err());
    let saved = f.recovery().expect("move recovery kept");
    assert!(saved.is_move && !saved.uncertain);
    // A copy overwrite for the same target must fail closed, not discard the move.
    let error = f.overwrite().await.unwrap_err();
    assert!(
        error.contains("pending Drive move") || error.contains("reconciliation"),
        "{error}"
    );
    let still = f
        .recovery()
        .expect("move recovery must survive copy attempt");
    assert!(still.is_move);
    // Destination still holds the move's source bytes; source still exists.
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_rejects_self_move_before_mutation() {
    let f = Fixture::new();
    let dst = f.runtime.resolve_backend(&f.destination);
    let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let evidence = DestinationWriteEvidence::default();
    let self_source = ObjectRef {
        display_path: f.destination.to_str().unwrap().into(),
        ..f.target.clone()
    };
    let error = f
        .runtime
        .move_drive_file(
            &self_source,
            &f.destination,
            &dst,
            &f.target,
            TRANSFER,
            &progress,
            &TransferControl::default(),
            &evidence,
        )
        .await
        .unwrap_err();
    assert!(error.contains("itself"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
}

#[tokio::test]
async fn conditional_overwrite_move_keeps_both_snapshots_when_same_bytes_have_a_new_revision() {
    let f = Fixture::new();
    lock(&f.drive.0).conditional_trash = Some(ConditionalTrash {
        etag: Some(ORIGINAL_REVISION),
        edit_on_overwrite: true,
        omit_create_etag: false,
    });
    let error = f.drive_move().await.unwrap_err();
    assert!(error.contains("conflict"), "{error}");
    f.assert_source(true, AFTER);
    f.assert_target(&f.target, AFTER, 1);
    assert!(lock(&f.drive.0).trashed_ids.is_empty());
    let saved = f.recovery().expect("overwrite snapshots retained");
    assert_eq!(saved.overwrite.source_etag(), Some(ORIGINAL_REVISION));
    assert_eq!(saved.overwrite.0.before.len(), BEFORE.len() as u64);
    assert_eq!(saved.overwrite.0.after.len(), AFTER.len() as u64);
}

#[tokio::test]
async fn conditional_overwrite_redo_uses_only_the_revision_created_by_undo() {
    for (edited, missing) in [(false, false), (true, false), (false, true)] {
        let f = Fixture::new();
        lock(&f.drive.0).conditional_trash = Some(ConditionalTrash {
            etag: Some(ORIGINAL_REVISION),
            edit_on_overwrite: false,
            omit_create_etag: missing,
        });
        let old_id = f.source_id();
        let (_, item) = f.drive_move().await.unwrap();
        f.assert_source(false, AFTER);
        f.replay(&item, true).await.unwrap();
        let new_id = f.source_id();
        assert_ne!(old_id, new_id);
        f.assert_target(&f.target, BEFORE, 3);
        lock(&f.drive.0)
            .conditional_trash
            .as_mut()
            .unwrap()
            .edit_on_overwrite = edited;
        let redo = f.replay(&item, false).await;
        f.assert_target(&f.target, AFTER, 4);
        if edited || missing {
            let error = redo.unwrap_err();
            assert!(
                error.contains(if edited { "conflict" } else { "strong ETag" }),
                "{error}"
            );
            f.assert_source(true, AFTER);
            assert!(f.recovery().is_some());
            assert_eq!(lock(&f.drive.0).trashed_ids, [old_id]);
        } else {
            redo.unwrap();
            f.assert_source(false, AFTER);
            assert_eq!(lock(&f.drive.0).trashed_ids, [old_id, new_id]);
        }
    }
}

#[tokio::test]
async fn drive_directory_cleanup_uses_each_copied_files_revision() {
    use crate::runtime::transfer_driver::tests::install_drive_move_cleanup_pause;

    for (index, captured) in [Some(ORIGINAL_REVISION), Some(NEWER_REVISION), None]
        .into_iter()
        .enumerate()
    {
        let f = Fixture::new();
        let source = f.ordered_source_directory(&[("copied.bin", AFTER)]);
        let (source, _) = f.register_remote_source_backend(source);
        {
            let mut state = lock(&f.drive.0);
            state.conditional_trash = Some(ConditionalTrash {
                etag: captured,
                edit_on_overwrite: false,
                omit_create_etag: false,
            });
            state.supports_remove_empty_directory = true;
        }
        let destination = virtual_root_path(&f.target.key.backend_id).join("new-folder");
        let job_id = JobId(9_101_030 + index as u64);
        f.runtime
            .job_manager
            .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
        let pause = install_drive_move_cleanup_pause(&job_id);
        let outcome = tokio::time::timeout(PROBE_TIMEOUT, async {
            let transfer = Arc::clone(&f.runtime).apply_pending_item(
                job_id.clone(),
                0,
                PendingFileItem {
                    source,
                    destination_path: destination.to_string_lossy().into_owned(),
                    installed_path: None,
                    undoable: false,
                },
                true,
                ConflictResolution::Fail,
                0,
            );
            let (outcome, ()) = tokio::join!(transfer, async {
                pause.entered.notified().await;
                let mut state = lock(&f.drive.0);
                assert_eq!(state.created_files[0].bytes, AFTER);
                state.conditional_trash.as_mut().unwrap().etag = Some(ORIGINAL_REVISION);
                pause.release.notify_one();
            });
            outcome
        })
        .await
        .expect("directory copy and cleanup should finish");
        let state = lock(&f.drive.0);
        assert_eq!(state.created_files[0].bytes, AFTER);
        match captured {
            Some(ORIGINAL_REVISION) => {
                assert!(
                    outcome
                        .expect("matching source ETag should allow cleanup")
                        .applied
                );
                assert!(state.source_directory.is_none());
                assert!(state.source_children.is_empty());
                assert_eq!(state.trashed_ids.len(), 1);
            }
            Some(_) => {
                let error = outcome.unwrap_err();
                assert!(
                    error
                        .message()
                        .to_lowercase()
                        .contains("source revision changed"),
                    "{error:?}"
                );
                assert!(state.source_directory.is_some());
                assert_eq!(state.source_children[0].bytes, AFTER);
                assert!(state.trashed_ids.is_empty());
            }
            None => {
                let error = outcome.unwrap_err();
                assert!(
                    error.message().to_lowercase().contains("strong etag"),
                    "{error:?}"
                );
                assert!(state.source_directory.is_some());
                assert_eq!(state.source_children[0].bytes, AFTER);
                assert!(state.trashed_ids.is_empty());
            }
        }
        drop(state);
        f.runtime.cancel_job(&job_id);
    }
}
