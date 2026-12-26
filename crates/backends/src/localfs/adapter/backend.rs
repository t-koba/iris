use super::*;

#[async_trait]
impl BackendAdapter for LocalFsAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        if !self.root.exists() {
            return Err(BackendError::NotFound {
                object: Box::new(ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: self.backend_id.clone(),
                        stable_id: StableId("root".to_string()),
                    },
                    parent_stable_id: None,
                    display_path: self.root.to_string_lossy().to_string(),
                }),
            });
        }

        let root = self.root.to_string_lossy();
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: if self.network_mount {
                format!("NFS: {root}")
            } else {
                root.into_owned()
            },
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let state = match cursor {
            Some(cursor) => self.take_list_cursor_state(cursor).await?,
            None => self.initial_list_cursor_state(dir).await?,
        };
        let (entries, next_state) = self.collect_list_page(state).await?;
        let next_cursor = if let Some(next_state) = next_state {
            let mut registry = self.list_cursors.lock().await;
            Some(registry.insert(next_state, Instant::now()))
        } else {
            None
        };

        Ok(ListPage {
            entries,
            next_cursor,
        })
        .inspect(|page| {
            debug!(
                backend_id = %self.backend_id,
                path_hash = %iris_core_domain::observability::path_hash(&dir.display_path),
                entries = page.entries.len(),
                has_next = page.next_cursor.is_some(),
                "backend.localfs.list"
            );
        })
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
            debug!(
                backend_id = %self.backend_id,
                path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
                range_offset = range.as_ref().map(|range| range.offset),
                range_length = range.as_ref().and_then(|range| range.length),
                "backend.localfs.read_pinned"
            );
            // Each stream keeps an independent logical offset. Windows
            // `seek_read` updates the shared cursor, so all readers from this
            // pin use one lock to serialize its seek/read operations.
            let std_file = pin
                .try_clone_file()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            // Do not block the executor on handle metadata: query the size on
            // the blocking pool and keep the original handle for the reader.
            let size_probe = std_file
                .try_clone()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            let total_size = tokio::task::spawn_blocking(move || {
                size_probe
                    .metadata()
                    .map_err(|e| BackendError::Internal(Box::new(e)))
                    .map(|metadata| metadata.len())
            })
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
            let (offset, content_length) = match &range {
                Some(r) => {
                    let available = total_size.saturating_sub(r.offset);
                    (r.offset, r.length.unwrap_or(available).min(available))
                }
                None => (0, total_size),
            };
            let reader = move_pin::PinnedPositionalReader::new(
                std_file,
                offset,
                content_length,
                pin.read_cursor_lock(),
            );
            return Ok(ReadHandle {
                stream: Box::pin(reader),
                content_length: Some(content_length),
                content_range: range.clone(),
            });
        }
        let path = self.resolve(object)?;
        #[cfg(windows)]
        if let Some(hold) = &self.installed_share {
            if range.is_some() {
                return Err(BackendError::Unsupported {
                    operation: "partial retained upload verification",
                });
            }
            return move_pin::windows::InstalledShare::read(
                hold,
                path,
                object.key.stable_id.clone(),
                self.transport.as_deref(),
            )
            .await;
        }
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
            range_offset = range.as_ref().map(|range| range.offset),
            range_length = range.as_ref().and_then(|range| range.length),
            "backend.localfs.read"
        );
        let mut file = open_file_for_read(&path, range.is_none())
            .map_err(|e| Self::object_error(object, "open for read", e))?;

        let metadata = file
            .metadata()
            .await
            .map_err(|e| Self::object_error(object, "read metadata", e))?;
        let total_size = metadata.len();

        if let Some(r) = range {
            file.seek(std::io::SeekFrom::Start(r.offset))
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            let available = total_size.saturating_sub(r.offset);
            let length = r.length.unwrap_or(available).min(available);
            Ok(ReadHandle::buffered_file(
                file.take(length),
                length,
                Some(r),
            ))
        } else {
            Ok(ReadHandle::buffered_file(file, total_size, None))
        }
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let len = data.len() as u64;
        self.write_from_reader(
            dst,
            Box::pin(std::io::Cursor::new(data)),
            Some(len),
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
        self.write_from_reader_with_control(dst, reader, content_length, on_conflict, None)
            .await
    }

    async fn write_from_reader_with_control(
        &self,
        dst: &ObjectRef,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
        control: Option<std::sync::Arc<dyn iris_core_domain::backend_adapter::CopyControl>>,
    ) -> Result<WriteOutcome, BackendError> {
        reject_pinned_path_operation(dst)?;
        let dst_path = self.resolve(dst)?;
        // Only an exact, fully staged file can use exclusive LINK on NFS.
        if !cfg!(unix)
            || !matches!(
                on_conflict,
                ConflictResolution::Fail | ConflictResolution::Skip
            )
        {
            self.check_conflict_support(&on_conflict)?;
        }
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            content_length = content_length,
            "backend.localfs.write_stream"
        );
        let transport = self.transport.as_ref().zip(content_length);
        let preallocate = content_length.filter(|_| transport.is_none());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let move_access = self.verification.as_ref().map(|check| {
            use std::os::unix::fs::MetadataExt;
            (check.metadata().mode(), check.metadata().gid())
        });
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let move_access = None;
        let open_dst = dst_path.clone();
        let open_mode = on_conflict.clone();
        let open_display = dst.display_path.clone();
        // Keep path creation and its owner on the same worker: a cancelled future must not
        // clean staging before a detached filesystem call has finished creating it.
        let (pending, file) = tokio::task::spawn_blocking(move || {
            Self::early_conflict(&open_dst, &open_display, &open_mode)?;
            let target = WriteDestination::prepare(&open_dst, &open_mode, None, move_access)?;
            let file = target.writer()?;
            crate::common::apply_platform_write_hints(&file);
            if let Some(len) = preallocate {
                file.set_len(len)
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            Ok::<_, BackendError>((super::super::PendingCleanup(Some(target)), file))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut readback = self
            .verification
            .as_ref()
            .filter(|_| transport.is_some())
            .map(super::super::verified_move::Readback::new);
        let uploaded = async {
            let target = pending.0.as_ref().expect("live stage");
            Ok::<_, BackendError>(if let Some((transport, length)) = transport {
                let mut stage = fs::File::from_std(file);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let observer = readback
                    .as_mut()
                    .map(|r| r as &mut dyn iris_core_domain::types::read_handle::StageReadback);
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let observer = None;
                if transport
                    .try_write(target.path(), &mut stage, reader.as_mut(), length, observer)
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?
                {
                    Some(length)
                } else {
                    write_stream_to_open_file(
                        stage.into_std().await,
                        reader,
                        content_length,
                        false,
                    )
                    .await?;
                    None
                }
            } else {
                write_stream_to_open_file(
                    file,
                    reader,
                    content_length,
                    move_access.is_some() && !self.network_mount,
                )
                .await?;
                None
            })
        }
        .await;
        let network_mount = self.network_mount;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let verification = self.verification.clone();
        let (installed_path, stable_id) = tokio::task::spawn_blocking(move || {
            let mut target = pending.take();
            // A returned write failure joins cleanup just like success.
            let uploaded = uploaded?;
            if let Some(length) = uploaded {
                target.refresh_size(length)?;
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let target = if let Some(check) = &verification {
                if !matches!(on_conflict, ConflictResolution::Fail) {
                    return Err(BackendError::Unsupported {
                        operation: "verified move requires a new destination",
                    });
                }
                check
                    .verify(target, uploaded.and(readback))
                    .map_err(|e| BackendError::Internal(Box::new(e)))?
            } else {
                &target
            };
            let id = target.committed_id();
            // The last read can precede a slow flush, attribute refresh or
            // verification. Once installation begins, settle it normally.
            if let Some(control) = control {
                control.check_cancelled()?;
            }
            let path = target.install_stream(&dst_path, &on_conflict, network_mount)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(check) = &verification {
                check
                    .record_install()
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            Ok::<_, BackendError>((path, id))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        let mut destination =
            self.make_object_ref(&installed_path, dst.parent_stable_id.clone())?;
        // A mount ID can guard this metadata update without becoming a
        // persistent Undo receipt across reconnects.
        let stable_id = if network_mount {
            destination.context = stable_id.map(move_pin::native_file_context);
            None
        } else {
            if let Some(id) = &stable_id {
                destination.key.stable_id = id.clone();
            }
            stable_id
        };
        Ok(WriteOutcome {
            ticket: self.next_ticket(OperationKind::Copy),
            destination: Some(destination),
            stable_id,
            etag: None,
        })
    }

    fn range_staging_path(
        &self,
        dst: &ObjectRef,
        session_id: &str,
    ) -> Result<String, BackendError> {
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "invalid staging session id",
            ))));
        }
        let path = self.resolve(dst)?;
        let parent = path.parent().ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::other("destination has no parent")))
        })?;
        Ok(iris_platform_integration::staging::encode_path(
            &parent.join(format!(".iris-range-{session_id}")),
        ))
    }

    async fn open_range_write(
        &self,
        dst: &ObjectRef,
        final_size: u64,
        session_id: &str,
        binding: &str,
        file_identity: Option<&str>,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        reject_pinned_path_operation(dst)?;
        self.check_conflict_support(&ConflictResolution::Fail)?;
        let dst_path = self.resolve(dst)?;
        let dir = iris_platform_integration::staging::decode_path(
            &self.range_staging_path(dst, session_id)?,
        )
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let binding = binding.to_owned();
        let file_identity = file_identity.map(str::to_owned);
        let stage_path = dst_path.clone();
        // Reopening a stage touches the file system; keep it off the async workers
        // like every other staging operation in this adapter.
        let stage = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(dir.parent().expect("staging parent"))
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            use iris_platform_integration::staging::{InstalledStage, OwnedStage};
            match OwnedStage::reopen(&dir, &binding, final_size) {
                Ok(stage) => {
                    if let Some(recorded) = file_identity.as_deref() {
                        if stage
                            .file_identity()
                            .map_err(|e| BackendError::Internal(Box::new(e)))?
                            != recorded
                        {
                            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                                "range file identity mismatch",
                            ))));
                        }
                    }
                    Ok(PersistentRangeFile::Staged(stage))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(file_identity) = file_identity.as_deref() else {
                        return Err(BackendError::Internal(Box::new(error)));
                    };
                    InstalledStage::reopen(&dir, &binding, final_size, &stage_path, file_identity)
                        .map(PersistentRangeFile::Installed)
                        .map_err(|e| BackendError::Internal(Box::new(e)))
                }
                Err(error) => Err(BackendError::Internal(Box::new(error))),
            }
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(Box::new(PersistentLocalRangeWrite {
            stage: std::sync::Arc::new(stage),
            dst_path,
            final_size,
        }))
    }

    async fn begin_range_write(
        &self,
        dst: &ObjectRef,
        final_size: u64,
        on_conflict: ConflictResolution,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        reject_pinned_path_operation(dst)?;
        let dst_path = self.resolve(dst)?;
        self.check_conflict_support(&on_conflict)?;
        let mode = on_conflict.clone();
        // Range sessions always stage, including overwrite, so their ownership contract holds.
        let staging = tokio::task::spawn_blocking(move || {
            let target = WriteDestination::new(&dst_path, &mode)?;
            let file = target.writer()?;
            file.set_len(final_size)
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            Ok::<_, BackendError>(LocalRangeWrite {
                target,
                dst_path,
                final_size,
                on_conflict,
            })
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(Box::new(staging))
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        reject_pinned_path_operation(parent)?;
        // A name is one directory entry, never a path: joining "../x" or "a/b"
        // would create outside the parent the caller resolved.
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "directory name must be a single path component",
            ))));
        }
        let parent_path = self.resolve(parent)?;
        let new_dir = parent_path.join(name);
        debug!(
            backend_id = %self.backend_id,
            parent_path_hash = %iris_core_domain::observability::path_hash(&parent.display_path),
            name_hash = %iris_core_domain::observability::path_hash(name),
            "backend.localfs.mkdir"
        );
        fs::create_dir(&new_dir)
            .await
            .map_err(|e| Self::object_error(parent, "create directory", e))?;

        self.make_object_ref(&new_dir, Some(parent.key.stable_id.clone()))
    }

    async fn set_installed_file_mtime(
        &self,
        installed: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        use iris_platform_integration::file_times::{open_for_times, preserve_modified_time_of};
        reject_pinned_path_operation(installed)?;
        let path = self.resolve(installed)?;
        let expected = if self.network_mount {
            move_pin::native_file_id(installed).ok_or(BackendError::Unsupported {
                operation: "preserve mount timestamp without install identity",
            })?
        } else {
            &installed.key.stable_id
        }
        .clone();
        tokio::task::spawn_blocking(move || {
            let file = open_for_times(&path).map_err(|e| BackendError::Internal(Box::new(e)))?;
            if crate::localfs::staged_write::stable_id_from_opened_target(&path, &file)? != expected
            {
                return Err(conflict_for(&path.to_string_lossy()));
            }
            preserve_modified_time_of(&file, mtime)
                .map(|_| ())
                .map_err(|e| BackendError::Internal(Box::new(e)))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
    }

    async fn set_mtime(
        &self,
        object: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        reject_pinned_path_operation(object)?;
        let path = self.resolve(object)?;
        tokio::task::spawn_blocking(move || {
            iris_platform_integration::file_times::preserve_modified_time(&path, mtime)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
        .map(|_| ())
        .map_err(|e| Self::object_error(object, "set modification time", e))
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        Ok(self
            .copy_with_undo_guard(src, dst, options, None)
            .await?
            .ticket)
    }

    async fn copy_with_undo_guard(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<std::sync::Arc<dyn iris_core_domain::backend_adapter::CopyControl>>,
    ) -> Result<iris_core_domain::types::operation::CopyOutcome, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let src_path = self.resolve(src)?;
        let dst_path = self.resolve(dst)?;
        debug!(
            backend_id = %self.backend_id,
            src_path_hash = %iris_core_domain::observability::path_hash(&src.display_path),
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "backend.localfs.copy"
        );

        self.check_conflict_support(&options.on_conflict)?;
        let can_clone = self.can_clone;
        let copy_display = dst.display_path.clone();
        // The worker owns staging until copying and installation finish, even if the caller
        // cancels its future. No detached copy can outlive cleanup and recreate its paths.
        let (installed, id) = tokio::task::spawn_blocking(move || {
            if let Some(control) = &control {
                control.check_cancelled()?;
            }
            Self::early_conflict(&dst_path, &copy_display, &options.on_conflict)?;
            if matches!(options.on_conflict, ConflictResolution::Overwrite) {
                ensure_distinct_files(&src_path, &dst_path)
                    .map_err(|error| BackendError::Internal(Box::new(error)))?;
            }
            let mut source =
                std::fs::File::open(&src_path).map_err(|e| BackendError::Internal(Box::new(e)))?;
            let target = WriteDestination::prepare(
                &dst_path,
                &options.on_conflict,
                Some((&mut source, can_clone)),
                None,
            )?;
            let id = target.install_id(&options.on_conflict);
            // A clone can fall back to a long, blocking file copy. Only the
            // private stage has changed, so cancellation is still reversible.
            if let Some(control) = control {
                control.check_cancelled()?;
            }
            target
                .install(&dst_path, &options.on_conflict)
                .map(|path| (path, id))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        let destination = id
            .map(|id| {
                let mut object = self.make_object_ref(&installed, dst.parent_stable_id.clone())?;
                object.key.stable_id = id;
                Ok::<_, BackendError>(object)
            })
            .transpose()?;
        Ok(iris_core_domain::types::operation::CopyOutcome {
            ticket: self.next_ticket(OperationKind::Copy),
            destination,
            undo_guard: None,
        })
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(src)?;
        reject_pinned_path_operation(dst)?;
        let src_path = self.resolve(src)?;
        let dst_path = self.resolve(dst)?;
        debug!(
            backend_id = %self.backend_id,
            src_path_hash = %iris_core_domain::observability::path_hash(&src.display_path),
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "backend.localfs.move"
        );

        self.check_conflict_support(&options.on_conflict)?;
        let move_display = dst.display_path.clone();
        tokio::task::spawn_blocking(move || {
            Self::early_conflict(&dst_path, &move_display, &options.on_conflict)?;
            install_with_conflict(&src_path, &dst_path, &options.on_conflict)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;

        Ok(self.next_ticket(OperationKind::Move))
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        reject_pinned_path_operation(object)?;
        let path = self.resolve(object)?;
        debug!(
            backend_id = %self.backend_id,
            path_hash = %iris_core_domain::observability::path_hash(&object.display_path),
            mode = ?mode,
            "backend.localfs.delete"
        );

        match mode {
            DeleteMode::Trash if self.network_mount => {
                return Err(BackendError::Unsupported {
                    operation: "trash on NFS share",
                });
            }
            DeleteMode::Trash => {
                let trash_path = path.clone();
                tokio::task::spawn_blocking(move || {
                    iris_platform_integration::trash::trash_file(&trash_path)
                })
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            DeleteMode::Permanent => {
                // `symlink_metadata`: a link (even a dangling one) is removed itself, never the
                // directory it points to.
                let metadata = fs::symlink_metadata(&path)
                    .await
                    .map_err(|e| Self::object_error(object, "read metadata", e))?;
                let result = if metadata.is_dir() {
                    fs::remove_dir_all(&path).await
                } else {
                    match fs::remove_file(&path).await {
                        // Windows removes directory links and junctions with `remove_dir`.
                        Err(error) if cfg!(windows) && metadata.file_type().is_symlink() => {
                            fs::remove_dir(&path).await.map_err(|_| error)
                        }
                        result => result,
                    }
                };
                result.map_err(|e| Self::object_error(object, "delete", e))?;
            }
        }

        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return self.pinned_metadata(object, pin, level).await;
        }
        let path = self.resolve(object)?;
        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| Self::object_error(object, "read metadata", e))?;
        // Beyond L1 only the content type is guessed; EXIF and the like come from thumb-preview.
        Ok(metadata_result(&path, &metadata, level))
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if let Some(pin) = self.move_source_pin(object)? {
            return Ok(pin.stable_id.clone());
        }
        let path = self.resolve(object)?;
        get_stable_id(&path)
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "local move source belongs to a different backend",
            });
        }
        if self.network_mount {
            return Err(BackendError::Unsupported {
                operation: "pin immutable move source on NFS share",
            });
        }
        move_pin::selected_entry(&self.root, source)?;
        if let Some(pin) = local_move_pin(source) {
            // Idempotent re-pin: validate the live handle is still usable.
            require_move_source_pin(source, &self.backend_id)?;
            pin.try_clone_file()
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            return Ok(source.clone());
        }
        let root = self.root.clone();
        let relative = std::path::PathBuf::from(&source.display_path);
        let expected = move_pin::expected_file_id(source)?.cloned();
        let Some(expected_root) = self.pinned_root_id.clone() else {
            return Err(BackendError::Unsupported {
                operation: "pin immutable move source without trusted root identity",
            });
        };
        // Hold path creation and its owner on the same worker: a cancelled pin
        // future must not leak handles. `spawn_blocking` still runs to
        // completion after cancellation, and every acquired handle is closed by
        // Drop when the result is dropped.
        let expected_for_pin = expected.clone();
        let (ancestors, chain, file_handle, actual) = tokio::task::spawn_blocking(move || {
            move_pin::windows::pin_ntfs_regular_file_capture(
                &root,
                &relative,
                expected_for_pin.as_ref(),
                Some(&expected_root),
            )
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        // Regular-file enforcement already happened on the handle inside
        // `pin_ntfs_regular_file_capture` (reparse and directory bits,
        // component-wise final-path containment, optional expected-identity
        // comparison); no path-based re-check is done here. The pin owns
        // the handle-derived actual identity.
        let pin = move_pin::windows::create_pin(
            source.key.clone(),
            actual,
            ancestors,
            chain,
            file_handle,
        );
        Ok(pinned_context(source, pin))
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        require_move_source_pin(source, &self.backend_id)?;
        // Clone the Arc so the blocking worker owns the pin: cancellation of
        // this future cannot leave a detached task with a dangling borrow, and
        // Drop still closes the handle on every path.
        let owned = local_move_pin(source)
            .cloned()
            .ok_or(BackendError::Unsupported {
                operation: "local move source pin required",
            })?;
        tokio::task::spawn_blocking(move || move_pin::windows::mark_pinned_for_deletion(&owned))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(())
    }

    async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let pin = require_move_source_pin(source, &self.backend_id)?;
        // Idempotent: closing an already-released pin is a no-op. The file,
        // the retained chain and the retained ancestors close immediately so
        // a blocked root/component/ancestor rename proceeds while the pinned
        // ref stays alive.
        pin.release_all();
        Ok(())
    }

    fn capabilities(&self) -> CapabilitySet {
        let mut capabilities = localfs_capabilities(
            self.can_clone,
            self.network_mount,
            self.pinned_root_id.is_some(),
        );
        // A stream transport owns its own request window, even for large files.
        capabilities.can_range_write &= self.transport.is_none() && !self.network_mount;
        capabilities.can_trash &= !self.network_mount;
        capabilities
    }
}
