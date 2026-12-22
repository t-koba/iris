use super::*;

#[async_trait]
impl BackendAdapter for SmbAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let session = self.pool.session().await?;
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: format!("SMB: {}", session.native.tree.unc_path),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        reject_pinned_path_operation(dir)?;
        if cursor.is_some() {
            // Continuations are generation-bound: never reconnect/restart a page.
            let native = self.native_session().await?;
            let result = self.list_names_native(&native, dir, cursor).await;
            self.finish_mutation(&native, result).await
        } else {
            self.with_read_reconnect(|native| async move {
                self.list_names_native(&native, dir, None).await
            })
            .await
        }
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            let size = pin.active_size().await?;
            return Ok(NativeSmbReadStream::open(
                Arc::clone(&pin.pool),
                pin.native.clone(),
                NativeSmbReadSource::Pinned(Arc::clone(pin)),
                size,
                range,
                Vec::new(),
            ));
        }
        self.with_read_reconnect(|native| {
            let range = range.clone();
            async move { self.read_native(&native, object, range).await }
        })
        .await
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "SMB move source belongs to a different backend",
            });
        }
        if let Some(pin) = self.move_source_pin(source)? {
            pin.active_size().await?;
            return Ok(source.clone());
        }
        let path = smb_relative_path(&source.display_path)?;
        if path.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "pin SMB share root as a move source",
            });
        }
        let native = self.native_session().await?;
        let mut guard = SmbGenerationGuard::new(&self.pool, native.generation);
        let result = open_file_for_move_source(&native.actor, path).await;
        guard.armed = ambiguous_handle_result(&result);
        let file = result.map_err(|error| smb_network_error("open move source pin", error))?;
        let attributes = file.file_attributes;
        let pin = SmbMoveSourcePin {
            key: source.key.clone(),
            native,
            pool: Arc::clone(&self.pool),
            file: tokio::sync::Mutex::new(Some(file)),
        };
        if attributes.contains(Smb2FileAttributes::DIRECTORY)
            || attributes.contains(Smb2FileAttributes::REPARSE_POINT)
        {
            pin.release().await?;
            return Err(BackendError::Unsupported {
                operation: "pin non-regular SMB move source",
            });
        }
        Ok(ObjectRef {
            context: Some(ObjectContext::new(Arc::new(pin))),
            ..source.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let pin = self.require_move_source_pin(source)?;
        let file = pin.active_file().await?;
        let mut guard = SmbGenerationGuard::new(&pin.pool, pin.native.generation);
        let result = mark_for_deletion(&pin.native.actor, &file).await;
        guard.armed = ambiguous_handle_result(&result);
        result.map_err(|error| smb_network_error("mark pinned move source for deletion", error))
    }

    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        self.require_move_source_pin(source)?.release().await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let conflict_result = self
            .native_conflict_display_path(&native, dst, &on_conflict)
            .await;
        let final_display_path = self.finish_mutation(&native, conflict_result).await?;
        let result = self
            .write_bytes_native(
                &native,
                &final_display_path,
                data,
                native_write_disposition(&on_conflict),
            )
            .await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        _content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let conflict_result = self
            .native_conflict_display_path(&native, dst, &on_conflict)
            .await;
        let final_display_path = self.finish_mutation(&native, conflict_result).await?;
        let result = self
            .write_reader_native(
                &native,
                &final_display_path,
                reader,
                native_write_disposition(&on_conflict),
            )
            .await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Copy).into())
    }

    async fn set_mtime(
        &self,
        object: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        reject_pinned_path_operation(object)?;
        let native = self.native_session().await?;
        let path = smb_relative_path(&object.display_path)?;
        let result = set_basic_info(
            &native.actor,
            path,
            Smb2FileBasicInformation {
                // Zero leaves a time unchanged; only the write time is set.
                creation_time: 0,
                last_access_time: 0,
                last_write_time: system_time_to_filetime(mtime)?,
                change_time: 0,
                file_attributes: Smb2FileAttributes(0),
            },
        )
        .await
        .map_err(|error| smb_network_error("set modification time", error));
        self.finish_mutation(&native, result).await
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        reject_pinned_path_operation(parent)?;
        let native = self.native_session().await?;
        let display_path = child_display_path(&parent.display_path, name);
        let smb_path = smb_relative_path(&display_path)?;
        let result = create_directory(&native.actor, smb_path)
            .await
            .map_err(|error| smb_network_error("create directory", error));
        let directory = self.finish_mutation(&native, result).await?;
        let result = close_directory_after_create(&native.actor, directory).await;
        self.finish_mutation(&native, result).await?;
        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(display_path.clone()),
            },
            parent_stable_id: Some(parent.key.stable_id.clone()),
            display_path,
        })
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let result = self.copy_native(&native, src, dst, &options).await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let native = self.native_session().await?;
        let result = self.move_native(&native, src, dst, &options).await;
        self.finish_mutation(&native, result).await?;
        Ok(self.next_ticket(OperationKind::Move))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(object)?;
        let native = self.native_session().await?;
        match mode {
            DeleteMode::Trash => {
                return Err(BackendError::Unsupported {
                    operation: "trash on SMB native",
                });
            }
            DeleteMode::Permanent => {
                let result = self.delete_native_recursive(&native, object).await;
                self.finish_mutation(&native, result).await?;
            }
        }
        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn remove_empty_directory(&self, object: &ObjectRef) -> Result<bool, BackendError> {
        reject_pinned_path_operation(object)?;
        let path = smb_relative_path(&object.display_path)?;
        if path.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "delete SMB share root",
            });
        }
        let native = self.native_session().await?;
        // FILE_DISPOSITION_INFORMATION on a directory handle lets the server enforce
        // emptiness. Unlike the adapter's recursive delete, this never visits children.
        let result = match delete(&native.actor, path, true).await {
            Ok(()) => Ok(true),
            Err(SmbConnectionError::UnexpectedStatus { status, .. })
                if SmbNtStatus(status) == SmbNtStatus::DIRECTORY_NOT_EMPTY =>
            {
                Ok(false)
            }
            Err(error) => Err(smb_network_error("remove empty directory", error)),
        };
        self.finish_mutation(&native, result).await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(MetadataResult {
                level,
                is_dir: false,
                is_type_known: true,
                size: Some(pin.active_size().await?),
                mtime: None,
                ctime: None,
                content_type: mime_guess::from_path(&object.display_path)
                    .first()
                    .map(|mime| mime.to_string()),
                etag: None,
            });
        }
        self.with_read_reconnect(
            |native| async move { self.stat_native(&native, object, level).await },
        )
        .await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(pin.key.stable_id.clone());
        }
        let _native = self.native_session().await?;
        smb_relative_path(&object.display_path)?;
        Ok(StableId(object.display_path.clone()))
    }

    fn capabilities(&self) -> CapabilitySet {
        smb_capabilities()
    }
}
