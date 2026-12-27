//! The backend adapter trait implementation for the Google Drive adapter.

use super::*;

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
        let (size, mtime, ctime) = content_metadata(&file, content, export.is_some());
        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: content.is_some_and(|file| file.mime_type == FOLDER_MIME_TYPE),
            is_type_known: true,
            size,
            mtime,
            ctime,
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
        // Keep the logical parent ID: the resolved Drive folder can be a root or shortcut alias.
        let mut destination = dst.clone();
        destination.display_path =
            child_display_path(parent_path(&dst.display_path), &drive_path_component(&name));
        destination.key.stable_id = StableId(file.id.clone());
        Ok(WriteOutcome {
            ticket: OperationTicket {
                id: TicketId(self.ticket_counter.fetch_add(1, Ordering::Relaxed)),
                kind: OperationKind::Copy,
            },
            destination: Some(destination),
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
