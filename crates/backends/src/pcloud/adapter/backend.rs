//! The backend adapter trait implementation for the pCloud adapter.

use super::*;

#[async_trait]
impl BackendAdapter for PCloudAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        // Listing the root folder (id 0) checks the connection.
        self.api().await?.list_folder(0).await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: "pCloud".to_string(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        _cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let (is_folder, id) = Self::parse_id(dir)?;
        if !is_folder {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot list a file",
            ))));
        }

        // `listfolder` already returns the whole folder; this backend never emits a cursor.
        let metadata = self.api().await?.list_folder(id).await?;
        let parent_stable_id = dir.key.stable_id.clone();
        let entries = metadata
            .contents
            .unwrap_or_default()
            .iter()
            .map(|item| {
                let name = item.name.clone();
                let obj_ref = self.metadata_to_object_ref(
                    item,
                    Some(parent_stable_id.clone()),
                    &dir.display_path,
                )?;
                Ok(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: obj_ref,
                        name,
                        is_dir: item.is_folder,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size: item.size,
                    mtime: None, // pCloud dates are strings and are not parsed
                    ctime: None,
                }))
            })
            .collect::<Result<Vec<_>, BackendError>>()?;

        Ok(ListPage {
            entries,
            next_cursor: None,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let (is_folder, id) = Self::parse_id(object)?;
        if is_folder {
            // Fails when the folder does not exist.
            self.api().await?.list_folder(id).await?;
            return Ok(MetadataResult {
                level: MetadataLevel::L1,
                is_dir: true,
                is_type_known: true,
                size: None,
                mtime: None,
                ctime: None,
                content_type: None,
                etag: None,
            });
        }

        let metadata = self.api().await?.stat_file(id).await?;
        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: metadata.size,
            mtime: None,
            ctime: None,
            content_type: metadata.content_type.clone(),
            etag: metadata.hash.map(|h| h.to_string()),
        })
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let (_, file_id) = Self::parse_id(object)?;
        let download_url = self.api().await?.get_file_link(file_id).await?;

        download_read(
            self.api().await?.transfer_http_client(),
            &download_url,
            range,
        )
        .await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let (folder_id, file_name) = self.resolve_write_target(dst, &on_conflict).await?;
        self.api()
            .await?
            .upload_file_to_folder(folder_id, &file_name, data)
            .await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let (folder_id, file_name) = self.resolve_write_target(dst, &on_conflict).await?;
        self.api()
            .await?
            .upload_stream_to_folder(folder_id, &file_name, reader, content_length)
            .await?;
        Ok(self.next_ticket(OperationKind::Copy).into())
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let (_, parent_id) = Self::parse_id(parent)?;
        let metadata = self.api().await?.create_folder(parent_id, name).await?;
        self.metadata_to_object_ref(
            &metadata,
            Some(parent.key.stable_id.clone()),
            &parent.display_path,
        )
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        if src.key == dst.key {
            return Ok(self.next_ticket(OperationKind::Copy));
        }
        let (is_folder, source_id) = Self::parse_id(src)?;
        let (to_folder_id, target_name) =
            self.resolve_write_target(dst, &options.on_conflict).await?;
        if is_folder {
            let copied = self
                .api()
                .await?
                .copy_folder(source_id, to_folder_id)
                .await?;
            if copied.name != target_name {
                self.api()
                    .await?
                    .rename_folder(
                        copied.folder_id.ok_or_else(|| {
                            BackendError::Internal(Box::new(std::io::Error::other(
                                "missing folder_id in copied pCloud folder",
                            )))
                        })?,
                        to_folder_id,
                        &target_name,
                    )
                    .await?;
            }
        } else {
            self.api()
                .await?
                .copy_file(source_id, to_folder_id, &target_name)
                .await?;
        }
        Ok(self.next_ticket(OperationKind::Copy))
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
        if src.key == dst.key {
            return Ok(self.next_ticket(OperationKind::Move));
        }
        let (is_folder, source_id) = Self::parse_id(src)?;
        let (to_folder_id, target_name) =
            self.resolve_write_target(dst, &options.on_conflict).await?;
        if is_folder {
            self.api()
                .await?
                .rename_folder(source_id, to_folder_id, &target_name)
                .await?;
        } else {
            self.api()
                .await?
                .rename_file(source_id, to_folder_id, &target_name)
                .await?;
        }

        Ok(self.next_ticket(OperationKind::Move))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        match mode {
            DeleteMode::Trash => {
                return Err(BackendError::Unsupported {
                    operation: "trash on pCloud",
                });
            }
            DeleteMode::Permanent => {
                let (is_folder, id) = Self::parse_id(object)?;
                if is_folder {
                    self.api().await?.delete_folder_recursive(id).await?;
                } else {
                    self.api().await?.delete_file(id).await?;
                }
            }
        }
        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn get_thumbnail(
        &self,
        object: &ObjectRef,
        hint: ThumbnailHint,
    ) -> Result<Vec<u8>, BackendError> {
        let (_, file_id) = Self::parse_id(object)?;
        let dim = hint.max_dimension;
        self.api().await?.get_thumb(file_id, dim, dim).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let mut result = self.stat(object).await?;
        result.level = level;
        Ok(result)
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        Ok(object.key.stable_id.clone())
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: true,
            can_rename: true,
            can_server_side_copy: true,
            can_verify_by_checksum: true,
            can_permanently_delete: true,
            can_etag: true,
            ..CapabilitySet::default()
        }
    }
}
