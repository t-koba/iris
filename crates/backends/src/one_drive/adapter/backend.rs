//! The backend adapter trait implementation for the OneDrive adapter.

use super::*;

fn metadata_result(item: DriveItem) -> Result<MetadataResult, BackendError> {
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
                let name = EntryNameOnly {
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
                };
                // Children pages request the stat fields (STAT_FIELDS), so a
                // complete record needs no per-item lookup. Incomplete or
                // untyped records keep the NameOnly path.
                let mtime = timestamp(item.last_modified_date_time.as_deref())
                    .ok()
                    .flatten();
                let complete = is_type_known && mtime.is_some() && (is_dir || item.size.is_some());
                if !complete {
                    return ListedEntry::NameOnly(name);
                }
                ListedEntry::WithMeta(EntryWithMeta {
                    size: (!is_dir).then_some(item.size).flatten(),
                    mtime,
                    ctime: timestamp(item.created_date_time.as_deref()).ok().flatten(),
                    name,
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
        metadata_result(item)
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        _level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let Some(parent) = object.parent_stable_id.as_ref() else {
            return self.stat(object).await;
        };
        let item = self
            .exact_child(
                object,
                &parent.0,
                basename(&object.display_path),
                "get_metadata",
            )
            .await?;
        metadata_result(item)
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if object.parent_stable_id.is_none() {
            self.object_id(object)?;
            return Ok(object.key.stable_id.clone());
        }
        let parent = parent_id(object)?;
        let item = self
            .exact_child(
                object,
                parent,
                basename(&object.display_path),
                "stable identity",
            )
            .await?;
        Ok(StableId(item.id))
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
            can_verify_move_destination_current: true,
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
        item.validate_child(parent, Some(&item.name))?;
        let stable_id = StableId(item.id.clone());
        let destination = self.object_ref(
            item.id,
            Some(StableId(parent.to_owned())),
            child_path(display_parent(&dst.display_path), &item.name),
        );
        Ok(WriteOutcome {
            ticket: self.ticket(OperationKind::Copy),
            destination: Some(destination),
            stable_id: Some(stable_id),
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
