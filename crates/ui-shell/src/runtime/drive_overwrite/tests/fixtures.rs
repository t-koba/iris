use super::*;

pub(super) struct File {
    pub(super) object: ObjectRef,
    pub(super) bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) enum WriteFault {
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
pub(super) enum ReadFault {
    WrongLengthHeader,
    Truncated,
}

pub(super) fn listed_object(object: &ObjectRef, is_dir: bool) -> ListedEntry {
    ListedEntry::NameOnly(EntryNameOnly {
        object_ref: object.clone(),
        name: object.display_path.rsplit('/').next().unwrap().into(),
        is_dir,
        is_type_known: true,
        is_symlink: false,
        is_inaccessible: false,
    })
}

pub(super) const TEST_SOURCE_DIR: &str = "folder:test-source";
pub(super) const TEST_REMOTE_SOURCE_BACKEND: &str = "synthetic-remote-source";

#[derive(Default)]
pub(super) struct PostEofIdentityProbe {
    pub(super) preflight_passed: bool,
    pub(super) entered: Arc<Notify>,
}

pub(super) struct ConditionalTrash {
    pub(super) etag: Option<&'static str>,
    pub(super) edit_on_overwrite: bool,
    pub(super) omit_create_etag: bool,
}

pub(super) const ORIGINAL_REVISION: &str = r#""original""#;
pub(super) const CREATED_REVISION: &str = r#""created""#;
pub(super) const RECREATED_REVISION: &str = r#""recreated""#;
pub(super) const NEWER_REVISION: &str = r#""newer""#;

pub(super) struct DriveState {
    pub(super) source: File,
    pub(super) target: File,
    pub(super) target_etag: String,
    pub(super) created_files: Vec<File>,
    pub(super) created_file_etags: HashMap<StableId, String>,
    pub(super) created_folder: Option<ObjectRef>,
    pub(super) source_directory: Option<ObjectRef>,
    pub(super) source_children: Vec<File>,
    pub(super) late_source_child: Option<File>,
    pub(super) trashed_ids: Vec<StableId>,
    pub(super) next_created_id: u64,
    pub(super) writes: usize,
    pub(super) write_fault: WriteFault,
    pub(super) target_read_fault: Option<ReadFault>,
    pub(super) target_read_blocks: bool,
    pub(super) target_read_notify: Arc<Notify>,
    pub(super) source_content_type: String,
    pub(super) source_metadata_size: Option<u64>,
    pub(super) source_read_length: Option<u64>,
    pub(super) source_read_blocks: bool,
    pub(super) source_read_notify: Arc<Notify>,
    pub(super) post_eof_identity_probe: Option<PostEofIdentityProbe>,
    pub(super) mutate_target_after_source_read: bool,
    pub(super) replace_source_after_target_write: bool,
    pub(super) supports_delete: bool,
    pub(super) can_rename: bool,
    pub(super) can_pin_move_source: bool,
    pub(super) supports_remove_empty_directory: bool,
    pub(super) conditional_trash: Option<ConditionalTrash>,
    pub(super) source_exists: bool,
    pub(super) source_at_original_path: bool,
    pub(super) source_stat_unknown: bool,
    pub(super) delete_fault: bool,
    pub(super) delete_after_commit_error: bool,
    pub(super) delete_after_commit_wait: bool,
    pub(super) delete_after_commit_started: Arc<Notify>,
    pub(super) delete_after_commit_continue: Arc<Notify>,
    pub(super) remove_empty_directory_calls: usize,
    pub(super) source_id_seq: u64,
}

pub(super) struct PendingRead {
    pub(super) notify: Arc<Notify>,
    pub(super) notified: bool,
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

pub(super) struct MemoryDrive(pub(super) Mutex<DriveState>);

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
        if (is_target && object.display_path != drive.target.object.display_path)
            || created.is_some_and(|file| object.display_path != file.object.display_path)
        {
            return Err(BackendError::Conflict {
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
        let etag = if is_source || object.key.backend_id.0 == TEST_REMOTE_SOURCE_BACKEND {
            drive
                .conditional_trash
                .as_ref()
                .and_then(|conditional| conditional.etag.map(str::to_owned))
        } else if is_target {
            Some(drive.target_etag.clone())
        } else {
            created.and_then(|file| {
                drive
                    .created_file_etags
                    .get(&file.object.key.stable_id)
                    .cloned()
            })
        };
        Ok(MetadataResult {
            level,
            is_dir,
            is_type_known: true,
            size,
            mtime: None,
            ctime: None,
            content_type: Some(content_type),
            etag,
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
            drive.target_etag = format!("\"target-mutated-{}\"", drive.writes);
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
                        destination: Some(drive.source.object.clone()),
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
                destination: Some(drive.source.object.clone()),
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
            let destination = id.as_ref().map(|_| object.clone());
            drive.created_files.push(File { object, bytes });
            return Ok(WriteOutcome {
                ticket: OperationTicket {
                    id: TicketId(drive.writes as u64),
                    kind: OperationKind::Copy,
                },
                destination,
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
            drive.target_etag = format!("\"target-write-{}\"", drive.writes);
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
            destination: Some(drive.target.object.clone()),
            stable_id: Some(drive.target.object.key.stable_id.clone()),
            etag: Some(drive.target_etag.clone()),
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
            can_verify_move_destination_current: true,
            can_etag: drive.conditional_trash.is_some(),
            ..CapabilitySet::default()
        }
    }
}

pub(super) fn assert_ref(actual: &ObjectRef, expected: &ObjectRef) {
    assert_eq!(actual.key, expected.key);
    assert_eq!(actual.parent_stable_id, expected.parent_stable_id);
    assert_eq!(actual.display_path, expected.display_path);
    assert_eq!(actual.local_path_is_lossy, expected.local_path_is_lossy);
}
