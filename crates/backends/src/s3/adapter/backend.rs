//! The backend adapter trait implementation for the S3 adapter.

use super::*;

#[async_trait]
impl BackendAdapter for S3Adapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        // Check that the bucket exists.
        self.client()
            .await?
            .head_bucket()
            .bucket(&self.config.bucket)
            .send()
            .await
            .map_err(|e| {
                BackendError::Network(NetworkErrorDetail {
                    message: format!("S3 bucket access failed: {}", e),
                    is_timeout: false,
                })
            })?;

        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: format!("S3: s3://{}", self.config.bucket),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let prefix = if dir.display_path.is_empty() {
            self.config.prefix.clone().unwrap_or_default()
        } else {
            let key = self.object_key(dir);
            if key.ends_with('/') {
                key
            } else {
                format!("{}/", key)
            }
        };

        let page_size = if cursor.is_none() {
            LIST_OBJECTS_INITIAL_PAGE_SIZE
        } else {
            LIST_OBJECTS_PAGE_SIZE
        };
        let mut request = self
            .client()
            .await?
            .list_objects_v2()
            .bucket(&self.config.bucket)
            .prefix(&prefix)
            .delimiter("/")
            .encoding_type(EncodingType::Url)
            .max_keys(page_size);

        if let Some(c) = cursor {
            request = request.continuation_token(c.0);
        }

        let response = request.send().await.map_err(|e| {
            BackendError::Network(NetworkErrorDetail {
                message: format!("S3 list failed: {}", e),
                is_timeout: false,
            })
        })?;

        let url_encoded = response.encoding_type() == Some(&EncodingType::Url);
        let mut entries = Vec::new();

        for cp in response.common_prefixes() {
            if let Some(p) = cp.prefix() {
                let decoded = self.list_key(p, url_encoded)?;
                let p = decoded.as_ref();
                let name = p
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(p)
                    .to_string();
                let display_path = self.display_path_from_key(p)?;

                entries.push(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: ObjectRef {
                            context: None,
                            local_path_is_lossy: false,
                            key: ObjectKey {
                                backend_id: self.backend_id.clone(),
                                stable_id: StableId(p.to_string()),
                            },
                            parent_stable_id: Some(dir.key.stable_id.clone()),
                            display_path,
                        },
                        name,
                        is_dir: true,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size: None,
                    mtime: None,
                    ctime: None,
                }));
            }
        }

        for obj in response.contents() {
            if let Some(key) = obj.key() {
                let decoded = self.list_key(key, url_encoded)?;
                let key = decoded.as_ref();
                // Skip the prefix itself.
                if key == prefix {
                    continue;
                }

                let name = key.rsplit('/').next().unwrap_or(key).to_string();
                let display_path = self.display_path_from_key(key)?;
                let size = obj.size().and_then(|size| u64::try_from(size).ok());

                entries.push(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: ObjectRef {
                            context: size.map(|size| ObjectContext::new(ObjectSizeHint(size))),
                            local_path_is_lossy: false,
                            key: ObjectKey {
                                backend_id: self.backend_id.clone(),
                                stable_id: StableId(key.to_string()),
                            },
                            parent_stable_id: Some(dir.key.stable_id.clone()),
                            display_path,
                        },
                        name,
                        is_dir: false,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size,
                    mtime: obj.last_modified().and_then(|t| {
                        let secs = t.secs();
                        let nanos = t.subsec_nanos();
                        std::time::SystemTime::UNIX_EPOCH
                            .checked_add(std::time::Duration::new(secs as u64, nanos))
                    }),
                    ctime: None,
                }));
            }
        }

        let next_cursor = response
            .next_continuation_token()
            .map(|t| ListCursor(t.to_string()));

        Ok(ListPage {
            entries,
            next_cursor,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let key = self.object_key(object);

        let version = self.pinned_revision(object, &key)?;
        let response = self.head_key(&key, version).await?;
        self.verify_source_version("move", version, response.version_id())?;

        let mtime = response.last_modified().and_then(|t| {
            let secs = t.secs();
            let nanos = t.subsec_nanos();
            std::time::SystemTime::UNIX_EPOCH
                .checked_add(std::time::Duration::new(secs as u64, nanos))
        });

        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: response.content_length().map(|l| l as u64),
            mtime,
            ctime: None,
            content_type: response.content_type().map(|s| s.to_string()),
            etag: response.e_tag().map(|s| s.to_string()),
        })
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let key = self.object_key(object);
        let version = self.pinned_revision(object, &key)?;

        let mut request = self
            .client()
            .await?
            .get_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .set_version_id(version.map(str::to_owned));

        if self.config.endpoint_url.is_none()
            && range
                .as_ref()
                .and_then(|range| range.length)
                .is_some_and(|length| length > SINGLE_GET_MAX_BYTES)
        {
            return Err(BackendError::Unsupported {
                operation: S3_GET_SIZE_LIMIT,
            });
        }

        if let Some(ref r) = range {
            let range_str = match r.length {
                Some(len) => {
                    let end = len
                        .checked_sub(1)
                        .and_then(|last| r.offset.checked_add(last))
                        .ok_or(BackendError::Unsupported {
                            operation: "invalid S3 read range",
                        })?;
                    format!("bytes={}-{}", r.offset, end)
                }
                None => format!("bytes={}-", r.offset),
            };
            request = request.range(range_str);
        }

        let response = request.send().await.map_err(|e| {
            BackendError::Network(NetworkErrorDetail {
                message: format!("S3 get failed: {}", e),
                is_timeout: false,
            })
        })?;

        self.verify_source_version("move", version, response.version_id())?;
        let content_length = response
            .content_length()
            .and_then(|length| u64::try_from(length).ok());
        // Check before returning the stream so strong verification never reads an oversized
        // response; ranges remain capped by the same per-request service limit.
        if self.config.endpoint_url.is_none() {
            match content_length {
                Some(size) if size <= SINGLE_GET_MAX_BYTES => {}
                Some(_) => {
                    return Err(BackendError::Unsupported {
                        operation: S3_GET_SIZE_LIMIT,
                    });
                }
                None => {
                    return Err(BackendError::Unsupported {
                        operation: S3_GET_SIZE_UNKNOWN,
                    });
                }
            }
        }
        let body = response.body.into_async_read();

        Ok(ReadHandle {
            stream: Box::pin(body),
            content_length,
            content_range: range,
        })
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if self.config.endpoint_url.is_some() {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_CUSTOM_ENDPOINT,
            });
        }
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "S3 move source belongs to a different backend",
            });
        }
        let key = self.object_key(source);
        if self.move_version(source, &key)?.is_some() {
            // This adapter can create MoveSourceVersion only after validating the exact version's
            // size, so an existing pin already satisfies the verification limit.
            return Ok(source.clone());
        }
        let response = self.head_key(&key, None).await?;
        let id = response
            .version_id()
            .filter(|id| !id.is_empty() && *id != "null" && response.delete_marker() != Some(true))
            .ok_or(BackendError::Unsupported {
                operation: S3_MOVE_VERSION_REQUIRED,
            })?;
        let size = response
            .content_length()
            .and_then(|length| u64::try_from(length).ok())
            .filter(|_| response.delete_marker() != Some(true))
            .ok_or_else(|| self.network_error("move", "invalid source length or delete marker"))?;
        if size > SINGLE_GET_MAX_BYTES {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_VERIFY_SIZE_LIMIT,
            });
        }
        Ok(ObjectRef {
            context: Some(ObjectContext::new(MoveSourceVersion {
                object: source.key.clone(),
                bucket: self.config.bucket.clone(),
                key,
                id: id.to_owned(),
            })),
            ..source.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let key = self.object_key(source);
        let version = self
            .move_version(source, &key)?
            .ok_or(BackendError::Unsupported {
                operation: S3_MOVE_VERSION_REQUIRED,
            })?;
        self.delete_key(&key, Some(version)).await
    }

    async fn release_move_source_pin(&self, _source: &ObjectRef) -> Result<(), BackendError> {
        // S3's version binding is an in-memory token, not a held remote resource.
        Ok(())
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let requested_key = self.object_key(dst);
        let final_key = self
            .resolve_write_key(requested_key.clone(), &on_conflict)
            .await?;
        if data.len() <= SINGLE_PART_UPLOAD_MAX_BYTES {
            self.put_object_bytes(&requested_key, &final_key, data, &on_conflict)
                .await?;
        } else {
            self.upload_buffered_multipart(&requested_key, final_key, data, &on_conflict)
                .await?;
        }

        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let requested_key = self.object_key(dst);
        let final_key = self
            .resolve_write_key(requested_key.clone(), &on_conflict)
            .await?;
        let (final_key, etag) = self
            .upload_from_reader(
                &requested_key,
                &final_key,
                reader,
                content_length,
                &on_conflict,
            )
            .await?;
        let destination = self.pinned_destination_ref(dst, &final_key, None)?;
        Ok(WriteOutcome {
            ticket: self.next_ticket(OperationKind::Copy),
            destination: Some(destination),
            stable_id: None,
            etag,
        })
    }

    fn multipart_part_size(&self) -> Option<u64> {
        Some(MULTIPART_CHUNK_BYTES as u64)
    }

    async fn create_multipart_upload(
        &self,
        dst: &ObjectRef,
        on_conflict: ConflictResolution,
    ) -> Result<MultipartUploadSession, BackendError> {
        let requested_key = self.object_key(dst);
        let key = self.resolve_write_key(requested_key, &on_conflict).await?;
        let response = self
            .client()
            .await?
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
            .map_err(|error| self.network_error("create_multipart_upload", error))?;
        let upload_id = response
            .upload_id()
            .map(str::to_string)
            .ok_or_else(|| self.network_error("create_multipart_upload", "missing upload id"))?;

        Ok(MultipartUploadSession {
            destination: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: self.backend_id.clone(),
                    stable_id: StableId(upload_id.clone()),
                },
                parent_stable_id: dst.parent_stable_id.clone(),
                display_path: key,
            },
            upload_id,
        })
    }

    async fn list_multipart_parts(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<Vec<MultipartPart>, BackendError> {
        let mut marker = None;
        let mut parts = Vec::new();
        loop {
            let response = self
                .client()
                .await?
                .list_parts()
                .bucket(&self.config.bucket)
                .key(&session.destination.display_path)
                .upload_id(&session.upload_id)
                .set_part_number_marker(marker)
                .send()
                .await
                .map_err(|error| {
                    if error
                        .as_service_error()
                        .is_some_and(|service| service.meta().code() == Some("NoSuchUpload"))
                    {
                        BackendError::NotFound {
                            object: Box::new(session.destination.clone()),
                        }
                    } else {
                        self.network_error("list_parts", error)
                    }
                })?;
            for part in response.parts() {
                let (Some(part_number), Some(etag), Some(size)) =
                    (part.part_number(), part.e_tag(), part.size())
                else {
                    continue;
                };
                let Ok(size) = u64::try_from(size) else {
                    continue;
                };
                parts.push(MultipartPart {
                    part_number,
                    etag: etag.to_string(),
                    size,
                });
            }
            if !response.is_truncated().unwrap_or(false) {
                break;
            }
            marker = response.next_part_number_marker().map(str::to_string);
            if marker.is_none() {
                return Err(self.network_error("list_parts", "truncated response missing marker"));
            }
        }
        Ok(parts)
    }

    async fn upload_multipart_part(
        &self,
        session: &MultipartUploadSession,
        part_number: i32,
        data: Arc<[u8]>,
    ) -> Result<MultipartPart, BackendError> {
        let size = data.len() as u64;
        let response = self
            .client()
            .await?
            .upload_part()
            .bucket(&self.config.bucket)
            .key(&session.destination.display_path)
            .upload_id(&session.upload_id)
            .part_number(part_number)
            .body(aws_sdk_s3::primitives::ByteStream::from(
                bytes::Bytes::from_owner(data),
            ))
            .send()
            .await
            .map_err(|error| self.network_error("upload_part", error))?;
        let etag = response
            .e_tag()
            .map(str::to_string)
            .ok_or_else(|| self.network_error("upload_part", "missing ETag"))?;
        Ok(MultipartPart {
            part_number,
            etag,
            size,
        })
    }

    async fn complete_multipart_upload(
        &self,
        session: &MultipartUploadSession,
        parts: Vec<MultipartPart>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let completed = parts
            .into_iter()
            .map(|part| {
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(part.part_number)
                    .e_tag(part.etag)
                    .build()
            })
            .collect();
        self.complete_multipart_upload_by_key(
            &session.destination.display_path,
            &session.upload_id,
            completed,
            &on_conflict,
        )
        .await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn abort_multipart_upload(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<(), BackendError> {
        if session.destination.key.backend_id != self.backend_id || session.upload_id.is_empty() {
            return Err(BackendError::Unsupported {
                operation: "unbound S3 upload",
            });
        }
        self.display_path_from_key(&session.destination.display_path)?;
        let result = self
            .client()
            .await?
            .abort_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&session.destination.display_path)
            .upload_id(&session.upload_id)
            .send()
            .await;
        match result {
            Ok(_) => Ok(()),
            // Retrying cleanup after a crash that happened after a successful
            // remote abort but before the local tombstone removal must not
            // retain the record forever. Only the definitive already-absent
            // upload error is idempotent success; every other service,
            // permission, or transport failure stays retryable.
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|service| service.is_no_such_upload()) =>
            {
                Ok(())
            }
            Err(error) => Err(self.network_error("abort_multipart_upload", error)),
        }
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        // Directories are empty objects whose key ends with a slash.
        let parent_key = self.object_key(parent);
        let dir_key = if parent_key.is_empty() {
            format!("{}/", name)
        } else {
            format!("{}{}/", parent_key.trim_end_matches('/'), name)
        };

        self.client()
            .await?
            .put_object()
            .bucket(&self.config.bucket)
            .key(&dir_key)
            .body(aws_sdk_s3::primitives::ByteStream::from_static(b""))
            .send()
            .await
            .map_err(|e| {
                BackendError::Network(NetworkErrorDetail {
                    message: format!("S3 mkdir failed: {}", e),
                    is_timeout: false,
                })
            })?;

        let display_path = self.display_path_from_key(&dir_key)?;

        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(dir_key),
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
        self.copy_with_control(src, dst, options, None).await
    }

    async fn copy_with_control(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<OperationTicket, BackendError> {
        // Single shared implementation: ordinary and pinned-Move copies stay in
        // lockstep on destination resolution, cancellation, conflict retries,
        // and multipart semantics. The committed destination version is ignored
        // here; only the pinned-Move hook exposes it.
        self.copy_object_shared(src, dst, &options, control)
            .await
            .map(|_| self.next_ticket(OperationKind::Copy))
    }

    async fn copy_with_undo_guard(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<CopyOutcome, BackendError> {
        let (key, version) = self
            .copy_object_shared(src, dst, &options, control.as_deref())
            .await?;
        let display_path = self.display_path_from_key(&key)?;
        let destination = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(key.clone()),
            },
            parent_stable_id: dst.parent_stable_id.clone(),
            display_path,
        };
        let undo_guard = version.map(|revision| CopyUndoGuard {
            object: destination.key.clone(),
            revision,
        });
        Ok(CopyOutcome {
            ticket: self.next_ticket(OperationKind::Copy),
            destination: Some(destination),
            undo_guard,
        })
    }

    async fn copy_pinned_move(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<Option<ObjectRef>, BackendError> {
        check_copy_cancelled(control)?;
        let src_key = self.object_key(src);
        if self.move_version(src, &src_key)?.is_none() {
            return Ok(None);
        }
        if dst.key.backend_id != self.backend_id {
            return Ok(None);
        }
        // Delegate to the shared copy so an S3 pinned source is copied exactly
        // once with the same behavior as an ordinary copy. The returned ref is
        // pinned only when the same Copy/CompleteMultipart response yields a
        // usable version id; otherwise it stays unpinned so verification falls
        // back to streaming. No later HEAD is consulted for the revision.
        let (final_key, version) = self.copy_object_shared(src, dst, &options, control).await?;
        Ok(Some(self.pinned_destination_ref(
            dst,
            &final_key,
            version.as_deref(),
        )?))
    }

    async fn pinned_move_checksum_evidence(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
        let src_key = self.object_key(src);
        let Some(src_version) = self.move_version(src, &src_key)? else {
            return Ok(None);
        };
        let src_version = src_version.to_owned();
        let dst_key = self.object_key(dst);
        let Some(dst_version) = self.destination_version(dst, &dst_key)? else {
            return Ok(None);
        };
        let dst_version = dst_version.to_owned();
        if src.key.backend_id != self.backend_id || dst.key.backend_id != self.backend_id {
            return Ok(None);
        }
        let src_output = match self.get_object_attributes(&src_key, &src_version).await {
            Ok(output) => output,
            Err(_) => return Ok(None),
        };
        if src_output.version_id() != Some(src_version.as_str()) {
            return Err(self.network_error(
                "verify",
                "response did not identify the pinned source version",
            ));
        }
        let dst_output = match self.get_object_attributes(&dst_key, &dst_version).await {
            Ok(output) => output,
            Err(_) => return Ok(None),
        };
        if dst_output.version_id() != Some(dst_version.as_str()) {
            return Err(self.network_error(
                "verify",
                "response did not identify the pinned destination version",
            ));
        }
        if src_output.delete_marker() == Some(true) || dst_output.delete_marker() == Some(true) {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned revision is a delete marker",
            ))));
        }
        let source = Self::validated_pinned_checksum(&src_output);
        let destination = Self::validated_pinned_checksum(&dst_output);
        match (source, destination) {
            (None, None) => Ok(None),
            (Some(src_proof), Some(dst_proof)) => {
                if src_proof == dst_proof {
                    return Ok(Some(PinnedMoveChecksumEvidence {
                        source: Some(src_proof),
                        destination: Some(dst_proof),
                    }));
                }
                Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "pinned checksum mismatch",
                ))))
            }
            (src_only, dst_only) => Ok(Some(PinnedMoveChecksumEvidence {
                source: src_only,
                destination: dst_only,
            })),
        }
    }

    async fn verify_pinned_move_destination_current(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<(), BackendError> {
        if dst.key.backend_id != self.backend_id {
            return Ok(());
        }
        let src_key = self.object_key(src);
        if self.move_version(src, &src_key)?.is_none() {
            return Ok(());
        }
        let dst_key = self.object_key(dst);
        let Some(expected) = self.destination_version(dst, &dst_key)? else {
            return Err(BackendError::Unsupported {
                operation: "S3 pinned move destination version is required before source deletion",
            });
        };
        let expected = expected.to_owned();
        if expected.is_empty() || expected == "null" {
            return Err(self.network_error(
                "verify_destination",
                "pinned destination version is missing",
            ));
        }
        let current = self
            .head_key(&dst_key, None)
            .await
            .map_err(|error| self.network_error("verify_destination", error))?;
        if current.delete_marker() == Some(true) {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned destination is a delete marker",
            ))));
        }
        match current.version_id() {
            Some(actual) if actual == expected => Ok(()),
            _ => Err(self.network_error(
                "verify_destination",
                "response did not identify the pinned destination version",
            )),
        }
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        _options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        let _ = (src, dst);
        Err(BackendError::Unsupported {
            operation: "direct move on S3 without verify",
        })
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        match mode {
            DeleteMode::Trash => {
                return Err(BackendError::Unsupported {
                    operation: "trash on S3",
                });
            }
            DeleteMode::Permanent => {
                let key = self.object_key(object);
                if self.move_version(object, &key)?.is_some() {
                    return Err(BackendError::Unsupported {
                        operation: "delete a pinned S3 move source only by its exact version",
                    });
                }
                self.delete_key(&key, None).await?;
            }
        }

        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn delete_copy_revision(&self, guard: &CopyUndoGuard) -> Result<(), BackendError> {
        if guard.object.backend_id != self.backend_id
            || guard.revision.is_empty()
            || guard.revision == "null"
        {
            return Err(BackendError::Unsupported {
                operation: "invalid S3 copied revision guard",
            });
        }
        self.delete_key(&guard.object.stable_id.0, Some(&guard.revision))
            .await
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
        // S3 has no rename-stable file id. Use the exact object key so this
        // agrees with list_names; an ETag is version metadata and is shared
        // between distinct objects with identical content.
        Ok(StableId(self.object_key(object)))
    }

    fn capabilities(&self) -> CapabilitySet {
        s3_capabilities(self.config.endpoint_url.is_none())
    }
}
