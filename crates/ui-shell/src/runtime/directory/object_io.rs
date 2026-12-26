use super::*;

impl AppRuntime {
    pub(crate) async fn read_directory_entries(
        &self,
        path: &str,
        show_hidden: bool,
        limit: Option<usize>,
        guidance: &BackendErrorGuidance,
    ) -> Result<Vec<iris_core_domain::types::list::ListEntry>, String> {
        let dir = self
            .resolve_remote_directory_path(path, guidance, false)
            .await?;
        self.read_directory_object(&dir, show_hidden, limit, guidance)
            .await
    }

    /// Refresh only an incomplete destination parent before resolving a transfer by path.
    pub(in crate::runtime) async fn ensure_transfer_destination_listing(
        &self,
        parent: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let dir = self
            .resolve_remote_directory_path(parent, guidance, false)
            .await?;
        self.ensure_remote_listing(&dir, guidance).await
    }

    async fn ensure_remote_listing(
        &self,
        dir: &ObjectRef,
        guidance: &BackendErrorGuidance,
    ) -> Result<(), String> {
        let complete = self
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&dir.key.backend_id)
            .is_some_and(|paths| paths.is_complete(&dir.key.stable_id));
        if !complete {
            self.read_directory_object(dir, true, None, guidance)
                .await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn remote_directory_target(&self, path: &str) -> Result<ObjectRef, String> {
        let (backend_id, _) = self
            .parse_virtual_display_path(path)
            .ok_or_else(|| format!("{path} is not a virtual backend path"))?;
        let mut object = self.object_ref_for_display_path(Path::new(path), true)?;
        if object.key.backend_id != backend_id {
            return Err(format!("Backend is not connected: {backend_id}"));
        }
        object.display_path = path.to_owned();
        Ok(object)
    }

    /// Resolve typed navigation using fresh, complete listings of the exact parents.
    pub(crate) async fn resolve_typed_remote_directory(
        &self,
        path: &str,
        guidance: &BackendErrorGuidance,
    ) -> Result<ObjectRef, String> {
        self.resolve_remote_directory_path(path, guidance, true)
            .await
    }

    pub(in crate::runtime) async fn resolve_remote_directory_path(
        &self,
        path: &str,
        guidance: &BackendErrorGuidance,
        refresh_ancestors: bool,
    ) -> Result<ObjectRef, String> {
        let (backend_id, relative) = self
            .parse_virtual_display_path(path)
            .ok_or_else(|| format!("{path} is not a virtual backend path"))?;
        let disconnected = || format!("Backend is not connected: {backend_id}");
        let root = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|backend| backend.backend_id == backend_id)
            .map(|backend| backend.root_stable_id.clone())
            .ok_or_else(disconnected)?;
        if self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend_id)
            .is_none()
        {
            return Err(disconnected());
        }
        let mut dir = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: root.clone(),
            },
            parent_stable_id: None,
            display_path: self.absolute_display_path(&backend_id, ""),
            context: None,
            local_path_is_lossy: false,
        };
        for prefix in relative
            .match_indices('/')
            .map(|(end, _)| &relative[..end])
            .chain(std::iter::once(relative.as_str()))
            .filter(|prefix| !prefix.is_empty())
        {
            let parent = &dir.key.stable_id;
            if refresh_ancestors {
                self.list_directory_object(&dir, true, None, guidance, EmptyListingCache::Bypass)
                    .await?;
            } else {
                self.ensure_remote_listing(&dir, guidance).await?;
            }
            let known = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let paths = known.get(&backend_id).ok_or_else(|| {
                remote_paths::incomplete_listing(remote_paths::parent_path(prefix))
            })?;
            // Even a successful fetch may not have published an authoritative listing.
            let child = paths
                .unique_child(prefix, parent)?
                .ok_or_else(|| format!("Remote path not found: {prefix}"))?;
            dir.parent_stable_id =
                Some(std::mem::replace(&mut dir.key.stable_id, child.id.clone()));
            dir.context = child.context.cloned();
            dir.display_path = self.absolute_display_path(&backend_id, prefix);
        }
        if !relative.is_empty() {
            // An earlier ancestor may have been invalidated while a deeper listing was in flight.
            let known = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let paths = known
                .get(&backend_id)
                .ok_or_else(|| remote_paths::incomplete_listing(""))?;
            let matched = paths.lookup(&root, &relative)?;
            if matched.id != Some(&dir.key.stable_id)
                || Some(matched.parent) != dir.parent_stable_id.as_ref()
            {
                return Err(format!("Remote path changed while opening: {relative}"));
            }
            dir.context = matched.context.cloned();
        }
        dir.display_path = path.to_owned();
        Ok(dir)
    }

    pub(crate) async fn stream_directory_object(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
        guidance: &BackendErrorGuidance,
        sender: mpsc::Sender<Vec<iris_core_domain::types::list::ListEntry>>,
        first_batch_limit: usize,
        batch_limit: usize,
    ) -> Result<(), String> {
        let empty_cache = if self.drive_directory_needs_revalidation(object) {
            EmptyListingCache::Bypass
        } else {
            EmptyListingCache::Allow
        };
        self.list_directory_object_inner(
            object,
            show_hidden,
            None,
            guidance,
            empty_cache,
            Some(DirectoryBatchSender::new(
                sender,
                first_batch_limit,
                batch_limit,
            )),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn refresh_directory_object(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
        guidance: &BackendErrorGuidance,
    ) -> Result<Vec<iris_core_domain::types::list::ListEntry>, String> {
        self.list_directory_object(
            object,
            show_hidden,
            None,
            guidance,
            EmptyListingCache::Bypass,
        )
        .await
    }

    pub(crate) async fn read_directory_object(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
        limit: Option<usize>,
        guidance: &BackendErrorGuidance,
    ) -> Result<Vec<iris_core_domain::types::list::ListEntry>, String> {
        // A folder-shortcut snapshot cannot establish that the alias still opens;
        // ordinary Drive folders keep the empty-hint fast path.
        let empty_cache = if self.drive_directory_needs_revalidation(object) {
            EmptyListingCache::Bypass
        } else {
            EmptyListingCache::Allow
        };
        self.list_directory_object(object, show_hidden, limit, guidance, empty_cache)
            .await
    }

    pub(in crate::runtime) async fn list_directory_object(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
        limit: Option<usize>,
        guidance: &BackendErrorGuidance,
        empty_cache: EmptyListingCache,
    ) -> Result<Vec<iris_core_domain::types::list::ListEntry>, String> {
        self.list_directory_object_inner(object, show_hidden, limit, guidance, empty_cache, None)
            .await
    }

    async fn list_directory_object_inner(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
        limit: Option<usize>,
        guidance: &BackendErrorGuidance,
        empty_cache: EmptyListingCache,
        mut stream: Option<DirectoryBatchSender>,
    ) -> Result<Vec<iris_core_domain::types::list::ListEntry>, String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let ObjectKey {
            backend_id,
            stable_id,
        } = &object.key;
        let adapter = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(backend_id)
            .ok_or_else(|| format!("Backend is not connected: {backend_id}"))?;
        let path = &object.display_path;
        let (_, relative) = self
            .parse_virtual_display_path(path)
            .filter(|(id, _)| id == backend_id)
            .ok_or_else(|| "Invalid backend directory display path".to_owned())?;
        let dir = ObjectRef {
            display_path: relative,
            ..object.clone()
        };
        let Some(listing) = remote_paths::RemoteListing::begin(self, &dir, path, empty_cache)
        else {
            return Ok(Vec::new());
        };
        let mut snapshot_write = self.begin_directory_snapshot(backend_id, stable_id);
        let mut entries = Vec::new();
        let mut cursor = None;
        let mut listed_count = 0usize;
        let mut seen = limit.is_none().then(remote_paths::RemoteChildren::new);

        loop {
            let page = adapter
                .list_names(&dir, cursor.clone())
                .await
                .map_err(|error| guidance.format_backend(error))?;
            let mut snapshot_page = Vec::with_capacity(page.entries.len());
            let mut metadata_page = Vec::with_capacity(page.entries.len());
            for listed_entry in page.entries {
                listed_count += 1;
                let mut entry =
                    iris_core_domain::types::list::ListEntry::from_listed_entry(listed_entry);
                let full_path =
                    self.absolute_display_path(backend_id, &entry.object_ref.display_path);
                if let Some(seen) = &mut seen {
                    seen.insert((
                        entry.object_ref.display_path.clone(),
                        entry.object_ref.key.stable_id.clone(),
                    ));
                }
                self.remember_listed_remote_object(
                    &entry.object_ref,
                    &entry.object_ref.display_path,
                );
                entry.object_ref.display_path = full_path.clone();
                if !entry.metadata_pending() {
                    metadata_page.push(CachedObject {
                        backend_id: entry.object_ref.key.backend_id.0.clone(),
                        stable_id: entry.object_ref.key.stable_id.0.clone(),
                        display_path: entry.object_ref.display_path.clone(),
                        size: if entry.is_dir && entry.is_type_known {
                            None
                        } else {
                            entry.size
                        },
                        mtime: entry.mtime,
                        content_type: mime_guess::from_path(&entry.name)
                            .first()
                            .map(|mime| mime.to_string()),
                        etag: None,
                        cached_level: MetadataLevel::L1,
                        last_accessed: SystemTime::now(),
                    });
                }
                let hidden = entry.name.starts_with('.');
                snapshot_page.push(entry.clone());
                if !show_hidden && hidden {
                    continue;
                }
                if let Some(stream) = &mut stream {
                    if !stream.push(entry).await {
                        return Ok(Vec::new());
                    }
                } else {
                    entries.push(entry);
                }
                if limit.is_some_and(|max| entries.len() >= max) {
                    if !metadata_page.is_empty() {
                        let _ = self.catalog().upsert_objects(&metadata_page);
                    }
                    return Ok(entries);
                }
            }

            if !metadata_page.is_empty() {
                let _ = self.catalog().upsert_objects(&metadata_page);
            }

            if snapshot_write
                .as_ref()
                .is_some_and(|write| !self.append_directory_snapshot_entries(write, &snapshot_page))
            {
                snapshot_write = None;
            }

            if let Some(stream) = &mut stream {
                if !stream.flush().await {
                    return Ok(Vec::new());
                }
            }

            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }

        // A cursor reaching EOF, without a caller limit, is the only evidence of absence.
        if let Some(seen) = seen {
            listing.complete(path, &seen);
        }
        if listed_count != 0 {
            self.clear_negative_path(backend_id, path);
        }
        if let Some(write) = snapshot_write {
            let _ = self.complete_directory_snapshot(write);
        }

        Ok(entries)
    }

    pub(crate) async fn stat_object(
        &self,
        object: &ObjectRef,
        guidance: &BackendErrorGuidance,
    ) -> Result<MetadataResult, String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            let metadata = tokio::fs::metadata(path)
                .await
                .map_err(|error| error.to_string())?;
            return Ok(metadata_result(path, &metadata, MetadataLevel::L1));
        }

        let source = self.source_object_ref(object, &resolved)?;
        resolved
            .adapter
            .stat(&source)
            .await
            .map_err(|error| guidance.format_backend(error))
    }

    pub(crate) async fn stat_objects(
        &self,
        objects: Vec<ObjectRef>,
        guidance: &BackendErrorGuidance,
    ) -> Vec<(ObjectRef, Result<MetadataResult, String>)> {
        if objects.is_empty() {
            return Vec::new();
        }

        let mut updates = Vec::with_capacity(objects.len());
        let mut local_jobs = Vec::new();
        let mut remote_jobs = Vec::new();

        for object in objects {
            if let Err(error) = object.ensure_operable() {
                updates.push((object, Err(error.to_string())));
                continue;
            }
            let path = PathBuf::from(&object.display_path);
            let resolved = self.resolve_backend(&path);
            if resolved.kind == VolumeKind::Local
                && !self.is_virtual_display_path(&object.display_path)
            {
                local_jobs.push((object, path));
                continue;
            }

            match self.source_object_ref(&object, &resolved) {
                Ok(source) => remote_jobs.push((object, resolved.adapter.clone(), source)),
                Err(error) => updates.push((object, Err(error))),
            }
        }

        if !local_jobs.is_empty() {
            let fallback_objects = local_jobs
                .iter()
                .map(|(object, _)| object.clone())
                .collect::<Vec<_>>();
            match tokio::task::spawn_blocking(move || {
                local_jobs
                    .into_iter()
                    .map(|(object, path)| (object, stat_local_path_sync(&path)))
                    .collect::<Vec<_>>()
            })
            .await
            {
                Ok(results) => updates.extend(results),
                Err(error) => {
                    let message = error.to_string();
                    updates.extend(
                        fallback_objects
                            .into_iter()
                            .map(|object| (object, Err(message.clone()))),
                    );
                }
            }
        }

        let mut remote_iter = remote_jobs.into_iter();
        let mut tasks = JoinSet::new();
        for _ in 0..STAT_OBJECT_CONCURRENCY {
            let Some((object, adapter, source)) = remote_iter.next() else {
                break;
            };
            tasks.spawn(async move {
                let result = adapter.stat(&source).await;
                (object, result)
            });
        }

        while let Some(joined) = tasks.join_next().await {
            if let Ok((object, result)) = joined {
                updates.push((
                    object,
                    result.map_err(|error| guidance.format_backend(error)),
                ));
            }

            let Some((object, adapter, source)) = remote_iter.next() else {
                continue;
            };
            tasks.spawn(async move {
                let result = adapter.stat(&source).await;
                (object, result)
            });
        }

        updates
    }

    pub async fn read_object_prefix(
        &self,
        object: &ObjectRef,
        max_len: usize,
    ) -> Result<Vec<u8>, String> {
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            return tokio::task::spawn_blocking({
                let path = path.to_path_buf();
                move || {
                    let mut file = iris_thumb_preview::io::open_media(&path)
                        .map_err(|error| error.to_string())?;
                    let mut buf = vec![0u8; max_len];
                    let read = file.read(&mut buf).map_err(|error| error.to_string())?;
                    buf.truncate(read);
                    Ok(buf)
                }
            })
            .await
            .map_err(|error| error.to_string())?;
        }

        let source = self.source_object_ref(object, &resolved)?;
        let mut handle = resolved
            .adapter
            .read(
                &source,
                Some(ByteRange {
                    offset: 0,
                    length: Some(max_len as u64),
                }),
            )
            .await
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        handle
            .stream
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        Ok(bytes)
    }

    pub async fn extract_image_metadata(
        &self,
        object: &ObjectRef,
    ) -> Result<ImageMetadata, String> {
        object
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.kind == VolumeKind::Local && path.exists() {
            let path = path.to_path_buf();
            return tokio::task::spawn_blocking(move || {
                Ok(iris_thumb_preview::metadata::extract_image_metadata_from_path(&path))
            })
            .await
            .map_err(|error| error.to_string())?;
        }

        let object_ref = self.source_object_ref(object, &resolved)?;
        iris_thumb_preview::metadata::extract_image_metadata_from_backend(
            resolved.adapter.clone(),
            object_ref,
        )
        .await
        .map_err(|error| error.to_string())
    }
}
