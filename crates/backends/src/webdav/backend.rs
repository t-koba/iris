//! The backend adapter trait implementation for the WebDAV adapter.

use super::*;

#[async_trait]
impl BackendAdapter for WebDavAdapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        let root = self.object("")?;
        if !self.propfind(&root, false).await?.0.is_dir {
            return Err(invalid_data("WebDAV base URL is not a collection"));
        }
        let probed = Arc::clone(&self.options_probed).lock_owned().await;
        if !*probed {
            self.options_probe(probed, self.credentials.get().await?)
                .await?;
        }
        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: "WebDAV".to_owned(),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        if cursor.is_some() {
            return Err(BackendError::Unsupported {
                operation: "WebDAV listing cursors",
            });
        }
        let (_, children) = self.propfind_for_access(dir, true).await?;
        let entries = children
            .into_iter()
            .map(|(path, meta)| {
                let object_ref = self.make_child(&path, dir);
                let name = path.segments.last().expect("validated child").name.clone();
                ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref,
                        name,
                        is_dir: meta.is_dir,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size: meta.size,
                    mtime: meta.mtime,
                    ctime: meta.ctime,
                })
            })
            .collect();
        Ok(ListPage {
            entries,
            next_cursor: None,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        Ok(self.propfind_for_access(object, false).await?.0)
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let path = self.object_path(object)?;
        let request = self.request("GET", &path).await?;
        stream::read(self, request, object, range, None).await
    }

    async fn read_with_etag(
        &self,
        object: &ObjectRef,
        etag: &str,
    ) -> Result<ReadHandle, BackendError> {
        if !is_strong_http_etag(etag) {
            return Err(invalid_input(
                "conditional WebDAV reads require a strong entity tag",
            ));
        }
        let path = self.object_path(object)?;
        let request = self
            .request("GET", &path)
            .await?
            .header(header::IF_MATCH, etag);
        stream::read(self, request, object, None, Some(etag)).await
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let (request, expected) = self.put_request(dst, on_conflict).await?;
        send(request.body(data), dst, "PUT", expected).await?;
        Ok(self.ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let (mut request, expected) = self.put_request(dst, on_conflict).await?;
        if let Some(length) = content_length {
            request = request.header(header::CONTENT_LENGTH, length);
        }
        let (body, done) = stream::upload_body(reader, content_length).await?;
        send(request.body(body), dst, "PUT", expected).await?;
        if !done.load(Relaxed) {
            return Err(invalid_data(
                "WebDAV server completed PUT before the upload ended",
            ));
        }
        Ok(self.ticket(OperationKind::Copy).into())
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        let mut path = self.child_path(parent, name)?;
        path.collection = true;
        let child = self.make_child(&path, parent);
        send(
            self.request("MKCOL", &path).await?,
            &child,
            "MKCOL",
            &[StatusCode::CREATED],
        )
        .await?;
        Ok(child)
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        if !matches!(mode, DeleteMode::Permanent) {
            return Err(BackendError::Unsupported {
                operation: "WebDAV trash",
            });
        }
        let path = self.mutable_path(object)?;
        send(
            self.request("DELETE", &path).await?,
            object,
            "DELETE",
            &[StatusCode::OK, StatusCode::NO_CONTENT],
        )
        .await?;
        Ok(self.ticket(OperationKind::Delete))
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.relocate(src, dst, options.on_conflict, OperationKind::Copy)
            .await
    }

    fn object_ref_for_child(
        &self,
        parent: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.child(parent, name).map(Some)
    }

    fn object_ref_for_relative_path(
        &self,
        relative_path: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.object(relative_path).map(Some)
    }

    fn rename_destination(
        &self,
        source: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        let mut path = self.mutable_path(source)?;
        path.segments.pop();
        path.segments.push(
            Segment::from_name(name).ok_or_else(|| invalid_input("invalid WebDAV child name"))?,
        );
        Ok(Some(self.make_object(&path)))
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.relocate(src, dst, options.on_conflict, OperationKind::Move)
            .await
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        _level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        self.stat(object).await
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        Ok(StableId(self.object_path(object)?.wire()))
    }

    fn capabilities(&self) -> CapabilitySet {
        // Optional features aren't inferred from the scheme alone. Use server advertisements
        // or successful operations; availability still varies by resource and permissions.
        let flags = self.observed.load(Relaxed);
        CapabilitySet {
            can_range_read: flags & RANGE != 0,
            can_rename: flags & MOVE != 0,
            can_server_side_copy: flags & COPY != 0,
            can_permanently_delete: true,
            can_etag: flags & ETAG != 0,
            ..CapabilitySet::default()
        }
    }
}
