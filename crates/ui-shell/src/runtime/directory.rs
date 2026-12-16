use super::{remote_paths::EmptyListingCache, *};
use crate::state::{local_breadcrumbs, BreadcrumbSegment, DirectoryTarget};
use iris_backends::localfs::adapter::metadata_result;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const STAT_OBJECT_CONCURRENCY: usize = 16;

fn drive_child_path_prefix(path: &str) -> String {
    format!("{}/", path.trim_end_matches('/'))
}

struct DirectoryBatchSender {
    sender: mpsc::Sender<Vec<iris_core_domain::types::list::ListEntry>>,
    batch: Vec<iris_core_domain::types::list::ListEntry>,
    first_limit: usize,
    batch_limit: usize,
    first_sent: bool,
}

impl DirectoryBatchSender {
    fn new(
        sender: mpsc::Sender<Vec<iris_core_domain::types::list::ListEntry>>,
        first_limit: usize,
        batch_limit: usize,
    ) -> Self {
        let first_limit = first_limit.max(1);
        let batch_limit = batch_limit.max(1);
        Self {
            sender,
            batch: Vec::with_capacity(first_limit),
            first_limit,
            batch_limit,
            first_sent: false,
        }
    }

    async fn push(&mut self, entry: iris_core_domain::types::list::ListEntry) -> bool {
        self.batch.push(entry);
        let limit = if self.first_sent {
            self.batch_limit
        } else {
            self.first_limit
        };
        self.batch.len() < limit || self.flush().await
    }

    async fn flush(&mut self) -> bool {
        if self.batch.is_empty() {
            return true;
        }
        let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(self.batch_limit));
        if self.sender.send(batch).await.is_err() {
            return false;
        }
        self.first_sent = true;
        true
    }
}

/// `/Users/me` -> `/`, `Users`, `me`; `C:\\Users` -> `C:`, `Users` (the drive and its root are
/// one crumb).
impl AppRuntime {
    pub(crate) fn cached_directory_entries(
        &self,
        path: &str,
        show_hidden: bool,
    ) -> Vec<iris_core_domain::types::list::ListEntry> {
        let backend_id = self.backend_id_for_path(Path::new(path));
        let dir_stable_id = self.stable_id_for_path(Path::new(path));
        if dir_stable_id.0.starts_with("pending:") {
            return Vec::new();
        }
        self.cached_entries_for_key(
            &ObjectKey {
                backend_id,
                stable_id: dir_stable_id,
            },
            show_hidden,
        )
    }

    pub(crate) fn cached_entries_for_key(
        &self,
        key: &ObjectKey,
        show_hidden: bool,
    ) -> Vec<iris_core_domain::types::list::ListEntry> {
        self.cached_entries_for_key_with_prefix(key, show_hidden, None)
    }

    fn cached_entries_for_key_with_prefix(
        &self,
        key: &ObjectKey,
        show_hidden: bool,
        path_prefix: Option<&str>,
    ) -> Vec<iris_core_domain::types::list::ListEntry> {
        let ObjectKey {
            backend_id,
            stable_id: dir_stable_id,
        } = key;
        let cached = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot_entries(&backend_id.0, &dir_stable_id.0)
            .ok()
            .flatten()
            .unwrap_or_default();
        cached
            .into_iter()
            .filter(|entry| show_hidden || !entry.name.starts_with('.'))
            .filter(|entry| path_prefix.is_none_or(|prefix| entry.display_path.starts_with(prefix)))
            .map(|entry| iris_core_domain::types::list::ListEntry {
                object_ref: ObjectRef {
                    context: entry
                        .size
                        .filter(|_| backend_id.0.starts_with("s3:"))
                        .map(|size| {
                            iris_core_domain::types::object::ObjectContext::new(
                                iris_core_domain::types::object::ObjectSizeHint(size),
                            )
                        }),
                    local_path_is_lossy: entry.local_path_is_lossy,
                    key: ObjectKey {
                        backend_id: backend_id.clone(),
                        stable_id: StableId(entry.stable_id),
                    },
                    parent_stable_id: Some(dir_stable_id.clone()),
                    display_path: entry.display_path,
                },
                sort_name_key: iris_core_domain::types::list::ListEntry::sort_name_key_for(
                    &entry.name,
                ),
                sort_extension_key:
                    iris_core_domain::types::list::ListEntry::sort_extension_key_for(&entry.name),
                name: entry.name,
                is_dir: entry.is_dir,
                is_type_known: entry.is_type_known,
                metadata_level: entry.metadata_level,
                size: entry.size,
                mtime: entry.mtime,
                ctime: entry.ctime,
                is_symlink: entry.is_symlink,
                symlink_target: entry.symlink_target,
                is_inaccessible: entry.is_inaccessible,
                annotation: None,
            })
            .inspect(|entry| {
                if let Some((_, relative)) =
                    self.parse_virtual_display_path(&entry.object_ref.display_path)
                {
                    self.remember_remote_object(&entry.object_ref, &relative);
                }
            })
            .collect()
    }

    pub(crate) fn begin_directory_snapshot_for_path(
        &self,
        path: &str,
    ) -> Option<DirectorySnapshotWrite> {
        let backend_id = self.backend_id_for_path(Path::new(path));
        let dir_stable_id = self.stable_id_for_path(Path::new(path));
        if dir_stable_id.0.starts_with("pending:") {
            return None;
        }
        self.begin_directory_snapshot(&backend_id, &dir_stable_id)
    }

    fn begin_directory_snapshot(
        &self,
        backend_id: &BackendId,
        dir_stable_id: &StableId,
    ) -> Option<DirectorySnapshotWrite> {
        let generation = match self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, &dir_stable_id.0)
        {
            Ok(generation) => generation,
            Err(error) => {
                tracing::warn!(
                    backend_id = backend_id.0,
                    dir_stable_id_hash = %iris_core_domain::observability::path_hash(&dir_stable_id.0),
                    "failed to begin directory snapshot generation: {error}"
                );
                return None;
            }
        };
        Some(DirectorySnapshotWrite {
            backend_id: backend_id.clone(),
            dir_stable_id: dir_stable_id.clone(),
            generation,
            catalog: Arc::clone(&self.catalog),
            completed: false,
        })
    }

    pub(crate) fn append_directory_snapshot_entries(
        &self,
        write: &DirectorySnapshotWrite,
        entries: &[iris_core_domain::types::list::ListEntry],
    ) -> bool {
        let cached = entries
            .iter()
            .map(|entry| CachedDirectoryEntry {
                local_path_is_lossy: entry.object_ref.local_path_is_lossy,
                stable_id: entry.object_ref.key.stable_id.0.clone(),
                display_path: entry.object_ref.display_path.clone(),
                name: entry.name.clone(),
                is_dir: entry.is_dir,
                is_type_known: entry.is_type_known,
                metadata_level: entry.metadata_level,
                size: entry.size,
                mtime: entry.mtime,
                ctime: entry.ctime,
                is_symlink: entry.is_symlink,
                symlink_target: entry.symlink_target.clone(),
                is_inaccessible: entry.is_inaccessible,
            })
            .collect::<Vec<_>>();
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(
                &write.backend_id.0,
                &write.dir_stable_id.0,
                write.generation,
                &cached,
            )
            .is_ok()
    }

    pub(crate) fn complete_directory_snapshot(&self, mut write: DirectorySnapshotWrite) -> bool {
        let completed = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(
                &write.backend_id.0,
                &write.dir_stable_id.0,
                write.generation,
            )
            .is_ok();
        write.completed = completed;
        completed
    }

    pub fn backend_id_for_path(&self, path: &Path) -> BackendId {
        self.resolve_backend(path).backend_id
    }

    pub fn is_virtual_display_path(&self, path: &str) -> bool {
        self.parse_virtual_display_path(path).is_some()
    }

    pub fn format_display_path(&self, path: &str) -> String {
        if let Some((backend_id, relative_path)) = self.parse_virtual_display_path(path) {
            let backend_name = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .find(|backend| backend.backend_id == backend_id)
                .map(|backend| backend.display_name.clone())
                .unwrap_or_else(|| backend_id.0);
            if relative_path.is_empty() {
                backend_name
            } else {
                format!("{}/{}", backend_name, relative_path)
            }
        } else {
            path.to_string()
        }
    }

    pub fn resolve_navigation_input(&self, input: &str, current_path: &str) -> Option<String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }

        if let Some((backend_id, relative_path)) = self.parse_virtual_display_path(trimmed) {
            return Some(self.absolute_display_path(
                &backend_id,
                &normalize_relative_display_path(&relative_path),
            ));
        }

        if let Some(expanded_home) = expand_home_path(trimmed) {
            return Some(normalize_local_path(Path::new(&expanded_home)));
        }

        if Path::new(trimmed).is_absolute() {
            return Some(normalize_local_path(Path::new(trimmed)));
        }

        if !self.is_virtual_display_path(current_path) {
            let local_candidate = normalize_local_path(&PathBuf::from(current_path).join(trimmed));
            if Path::new(&local_candidate).exists() {
                return Some(local_candidate);
            }
        }

        match self.resolve_display_named_virtual_path(trimmed) {
            super::path_routing::NamedPathResolution::Matched(path) => return Some(path),
            super::path_routing::NamedPathResolution::Ambiguous => return None,
            super::path_routing::NamedPathResolution::NoMatch => {}
        }

        if let Some((backend_id, current_relative)) = self.parse_virtual_display_path(current_path)
        {
            let joined = if current_relative.is_empty() {
                trimmed.to_string()
            } else {
                join_display_path(&current_relative, trimmed)
            };
            return Some(
                self.absolute_display_path(&backend_id, &normalize_relative_display_path(&joined)),
            );
        }

        Some(normalize_local_path(
            &PathBuf::from(current_path).join(trimmed),
        ))
    }

    pub fn path_completion_candidates(
        &self,
        input: &str,
        current_path: &str,
        limit: usize,
    ) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }

        let trimmed = input.trim();
        let mut candidates = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let query = trimmed.to_lowercase();

        let registered_backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for backend in registered_backends {
            if !query.is_empty()
                && backend.display_name.to_lowercase().contains(&query)
                && seen.insert(backend.display_name.clone())
            {
                candidates.push(backend.display_name);
                if candidates.len() >= limit {
                    return candidates;
                }
            }
        }

        let prefix = if trimmed.is_empty() {
            current_path.to_string()
        } else {
            self.resolve_navigation_input(trimmed, current_path)
                .unwrap_or_else(|| current_path.to_string())
        };
        let backend_id = self.backend_id_for_path(Path::new(&prefix));
        if let Ok(paths) = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .list_object_display_paths_by_prefix(&backend_id.0, &prefix, limit)
        {
            for path in paths {
                let display_path = self.format_display_path(&path);
                if seen.insert(display_path.clone()) {
                    candidates.push(display_path);
                    if candidates.len() >= limit {
                        return candidates;
                    }
                }
            }
        }

        if let Some((backend_id, _)) = self.parse_virtual_display_path(&prefix) {
            let known_paths = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&backend_id)
                .into_iter()
                .flat_map(remote_paths::RemotePaths::paths)
                .cloned()
                .collect::<Vec<_>>();
            for relative in known_paths {
                let path = self.absolute_display_path(&backend_id, &relative);
                if !path.starts_with(&prefix) {
                    continue;
                }
                let display_path = self.format_display_path(&path);
                if seen.insert(display_path.clone()) {
                    candidates.push(display_path);
                    if candidates.len() >= limit {
                        return candidates;
                    }
                }
            }
        }

        candidates
    }

    pub fn breadcrumbs_for_directory(&self, target: &DirectoryTarget) -> Vec<BreadcrumbSegment> {
        let path = target.display_path();
        if let Some((backend_id, relative_path)) = self.parse_virtual_display_path(path) {
            let backend_name = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .find(|backend| backend.backend_id == backend_id)
                .map(|backend| backend.display_name.clone())
                .unwrap_or_else(|| backend_id.0.clone());
            let root_path = virtual_root_path(&backend_id).to_string_lossy().to_string();
            let mut segments = vec![BreadcrumbSegment {
                name: backend_name,
                target: root_path.clone().into(),
            }];
            let mut current = root_path;
            for part in relative_path.split('/').filter(|part| !part.is_empty()) {
                current = join_display_path(&current, part);
                segments.push(BreadcrumbSegment {
                    name: part.to_string(),
                    target: current.clone().into(),
                });
            }
            if let DirectoryTarget::Object(object) = target {
                let known = self
                    .known_remote_paths
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let mut object = object.clone();
                for segment in segments.iter_mut().rev() {
                    let parent = object.parent_stable_id.clone();
                    segment.target = DirectoryTarget::Object(object.clone());
                    let Some(parent) = parent else { break };
                    let Some((_, relative)) = self.parse_virtual_display_path(&object.display_path)
                    else {
                        break;
                    };
                    let relative = relative
                        .rsplit_once('/')
                        .map_or_else(String::new, |(prefix, _)| prefix.to_owned());
                    let parent_stable_id = known
                        .get(&backend_id)
                        .and_then(|paths| paths.parent(&relative, &parent))
                        .cloned();
                    let context = known
                        .get(&backend_id)
                        .and_then(|paths| paths.context(&relative, &parent))
                        .cloned();
                    object = Arc::new(ObjectRef {
                        key: ObjectKey {
                            backend_id: backend_id.clone(),
                            stable_id: parent,
                        },
                        display_path: self.absolute_display_path(&backend_id, &relative),
                        parent_stable_id,
                        context,
                        local_path_is_lossy: false,
                    });
                }
            }
            return segments;
        }

        local_breadcrumbs(Path::new(path))
    }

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
    pub(super) async fn ensure_transfer_destination_listing(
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

    pub(super) async fn resolve_remote_directory_path(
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

    pub(super) async fn list_directory_object(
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
                        let _ = self
                            .catalog
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .upsert_objects(&metadata_page);
                    }
                    return Ok(entries);
                }
            }

            if !metadata_page.is_empty() {
                let _ = self
                    .catalog
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .upsert_objects(&metadata_page);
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
                    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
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

    pub fn stable_id_for_path(&self, path: &Path) -> StableId {
        if let Some((backend_id, relative_path)) = self.parse_virtual_path(path) {
            if relative_path.is_empty() {
                return self
                    .registered_backends
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .iter()
                    .find(|backend| backend.backend_id == backend_id)
                    .map(|backend| backend.root_stable_id.clone())
                    .unwrap_or_else(|| StableId(format!("root:{}", backend_id.0)));
            }
            let resolved = self.resolve_backend(path);
            if let Some(stable_id) = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&backend_id)
                .and_then(|paths| paths.lookup(&resolved.root_stable_id, &relative_path).ok())
                .and_then(|matched| matched.id.cloned())
            {
                return stable_id;
            }
            return StableId(format!("pending:{}:{}", backend_id.0, relative_path));
        }
        get_local_stable_id(path).unwrap_or_else(|_| StableId(path.to_string_lossy().to_string()))
    }

    pub fn cache_list_entry_metadata(
        &self,
        object: &ObjectRef,
        size: Option<u64>,
        mtime: Option<SystemTime>,
        content_type: Option<String>,
    ) {
        if let Some((_, relative_path)) = self.parse_virtual_display_path(&object.display_path) {
            self.remember_remote_object(object, &relative_path);
        }

        let cached = CachedObject {
            backend_id: object.key.backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            display_path: object.display_path.clone(),
            size,
            mtime,
            content_type,
            etag: None,
            cached_level: MetadataLevel::L1,
            last_accessed: SystemTime::now(),
        };
        let _ = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upsert_object(&cached);
    }

    pub(super) fn record_directory_snapshot(
        &self,
        backend_id: &BackendId,
        dir_stable_id: &StableId,
        item_count: usize,
        is_complete: bool,
    ) {
        let snapshot = DirectorySnapshot {
            backend_id: backend_id.0.clone(),
            dir_stable_id: dir_stable_id.0.clone(),
            generation: 0,
            item_count: item_count as u64,
            snapshot_at: SystemTime::now(),
            is_complete,
        };
        let _ = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upsert_snapshot(&snapshot);
    }

    pub(crate) fn has_recent_complete_directory_snapshot(&self, key: &ObjectKey) -> bool {
        let ObjectKey {
            backend_id,
            stable_id,
        } = key;
        if stable_id.0.starts_with("pending:") {
            return false;
        }

        let snapshot = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot(&backend_id.0, &stable_id.0)
            .ok()
            .flatten();
        let Some(snapshot) = snapshot else {
            return false;
        };
        snapshot.is_complete
            && snapshot
                .snapshot_at
                .elapsed()
                .is_ok_and(|age| age <= DIRECTORY_SNAPSHOT_FAST_PATH_TTL)
    }

    pub(super) fn snapshot_entry_kind(&self, object: &ObjectRef) -> Option<(bool, bool)> {
        let parent = object.parent_stable_id.as_ref()?;
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .snapshot_entry_kind(
                &object.key.backend_id.0,
                &parent.0,
                &object.key.stable_id.0,
                &object.display_path,
            )
            .ok()
            .flatten()
    }

    /// A Drive folder shortcut is identified by its exact parent snapshot row
    /// (`is_symlink && is_dir`). Unknown routes revalidate rather than trust a snapshot.
    pub(crate) fn drive_directory_needs_revalidation(&self, object: &ObjectRef) -> bool {
        is_google_drive_backend_id(&object.key.backend_id)
            && object.parent_stable_id.is_some()
            && self
                .snapshot_entry_kind(object)
                .is_none_or(|(is_dir, is_symlink)| is_dir && is_symlink)
    }

    /// A physical Drive folder keeps one snapshot per stable ID, but that folder can
    /// appear under several logical paths through different shortcut aliases. Only
    /// rows stored under the current logical prefix may be reused.
    fn drive_snapshot_prefix_matches(&self, object: &ObjectRef) -> bool {
        let prefix = drive_child_path_prefix(&object.display_path);
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot_entries(&object.key.backend_id.0, &object.key.stable_id.0)
            .ok()
            .flatten()
            .is_some_and(|entries| {
                entries
                    .iter()
                    .all(|entry| entry.display_path.starts_with(&prefix))
            })
    }

    /// Narrow Drive fast path: ordinary folders reuse a recent snapshot only when
    /// its rows still live under the current logical path, while folder shortcuts
    /// always revalidate so a retargeted or trashed target cannot hide behind cache.
    pub(crate) fn has_recent_complete_directory_snapshot_for_object(
        &self,
        object: &ObjectRef,
    ) -> bool {
        if !self.has_recent_complete_directory_snapshot(&object.key) {
            return false;
        }
        if !is_google_drive_backend_id(&object.key.backend_id) {
            return true;
        }
        if self.drive_directory_needs_revalidation(object) {
            return false;
        }
        self.drive_snapshot_prefix_matches(object)
    }

    /// Narrow Drive head cache: never show a shortcut's stale target contents, and
    /// never show rows stored under a different logical prefix for a physical folder.
    pub(crate) fn cached_entries_for_object(
        &self,
        object: &ObjectRef,
        show_hidden: bool,
    ) -> Vec<iris_core_domain::types::list::ListEntry> {
        let is_drive = is_google_drive_backend_id(&object.key.backend_id);
        if is_drive && self.drive_directory_needs_revalidation(object) {
            return Vec::new();
        }
        let prefix = is_drive.then(|| drive_child_path_prefix(&object.display_path));
        self.cached_entries_for_key_with_prefix(&object.key, show_hidden, prefix.as_deref())
    }

    pub(super) fn rebind_local_display_path_prefix(
        &self,
        backend_id: &BackendId,
        old_display_path: &str,
        new_display_path: &str,
    ) {
        self.clear_negative_path_prefix(backend_id, old_display_path);
        self.clear_negative_path_prefix(backend_id, new_display_path);
        self.remember_negative_path(backend_id, old_display_path, NegativeCacheKind::MissingPath);
        self.clear_parent_empty_cache(backend_id, old_display_path);
        self.clear_parent_empty_cache(backend_id, new_display_path);
        let _ = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .rebind_display_path_prefix(&backend_id.0, old_display_path, new_display_path);
    }

    pub(super) fn purge_local_display_path_prefix(
        &self,
        backend_id: &BackendId,
        display_path: &str,
    ) {
        self.clear_negative_path_prefix(backend_id, display_path);
        self.clear_parent_empty_cache(backend_id, display_path);
        let removed_stable_ids = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .delete_objects_by_display_path_prefix(&backend_id.0, display_path)
            .unwrap_or_default();
        for stable_id in removed_stable_ids {
            if let Some(cache) = &self.session_cache {
                let _ = cache.remove_prefix(&format!("thumb:{}:{}:", backend_id.0, stable_id));
            }
        }
    }

    pub(super) fn reconcile_remote_mutation(
        &self,
        resolved: &ResolvedBackend,
        source: &ObjectRef,
        destination: Option<&ObjectRef>,
        preserves_id: bool,
    ) {
        let backend = &source.key.backend_id;
        if backend != &resolved.backend_id {
            tracing::error!(
                backend_id = %backend.0,
                resolved_backend_id = %resolved.backend_id.0,
                "cannot reconcile a remote mutation against another backend"
            );
            return;
        }
        let destination = destination.filter(|dst| &dst.key.backend_id == backend);
        let mutation = {
            let mut known = self
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            known
                .entry(backend.clone())
                .or_default()
                .reconcile_mutation(&resolved.root_stable_id, source, destination, preserves_id)
        };
        let absolute = |relative: &str| self.absolute_display_path(backend, relative);
        let old_absolute = absolute(&source.display_path);
        let persisted_subtree = {
            let catalog = self
                .catalog
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match catalog.cached_subtree(&backend.0, &source.key.stable_id.0) {
                Ok(subtree) => subtree,
                Err(error) => {
                    tracing::warn!(
                        backend_id = %backend.0,
                        stable_id_hash = %iris_core_domain::observability::path_hash(&source.key.stable_id.0),
                        "failed to inspect persisted remote descendants: {error}"
                    );
                    Vec::new()
                }
            }
        };
        let persisted_ids = persisted_subtree
            .iter()
            .map(|(id, _)| StableId(id.clone()))
            .collect::<HashSet<_>>();
        let mut affected_ids = mutation.snapshots.clone();
        affected_ids.extend(persisted_ids.iter().cloned());
        self.invalidate_remote_negative_paths(
            backend,
            &old_absolute,
            destination
                .map(|dst| absolute(&dst.display_path))
                .as_deref(),
            &affected_ids,
        );

        let tracked_ids = mutation
            .paths
            .iter()
            .map(|(_, id, _)| id.clone())
            .collect::<HashSet<_>>();
        let new_root_absolute = mutation
            .paths
            .iter()
            .find(|(old, id, _)| old == &source.display_path && id == &source.key.stable_id)
            .and_then(|(_, _, new)| new.as_deref())
            .map(absolute);
        // A committed listing preserves exact parent identity after RemotePaths has
        // forgotten its in-memory descendants. Rebind only cached rows under this
        // source's old path; unproven moves retire those exact rows instead.
        let catalog = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (id, old_path) in &persisted_subtree {
            let stable_id = StableId(id.clone());
            if tracked_ids.contains(&stable_id) {
                continue;
            }
            let Some(old_path) = old_path else {
                continue;
            };
            let Some(suffix) = component_path_suffix(old_path, &old_absolute) else {
                continue;
            };
            let new_path = new_root_absolute
                .as_ref()
                .map(|new| format!("{new}{suffix}"));
            if catalog
                .reconcile_object_path(&backend.0, id, old_path, new_path.as_deref())
                .unwrap_or_default()
            {
                if let Some(cache) = &self.session_cache {
                    let _ = cache.remove_prefix(&format!("thumb:{}:{}:", backend.0, id));
                }
            }
        }
        let mut snapshot_ids = mutation.snapshots.clone();
        snapshot_ids.extend(persisted_ids);
        let _ =
            catalog.invalidate_snapshots(&backend.0, snapshot_ids.iter().map(|id| id.0.as_str()));
        for (old, id, new) in mutation.paths {
            if catalog
                .reconcile_object_path(
                    &backend.0,
                    &id.0,
                    &absolute(&old),
                    new.as_deref().map(absolute).as_deref(),
                )
                .unwrap_or_default()
            {
                if let Some(cache) = &self.session_cache {
                    let _ = cache.remove_prefix(&format!("thumb:{}:{}:", backend.0, id.0));
                }
            }
        }
    }

    /// Retire the exact old subtree for a path-addressed move/rename whose identity
    /// changed, then remember the new root only when its parent chain is proven.
    pub(super) fn retire_remote_source_and_remember_destination(
        &self,
        resolved: &ResolvedBackend,
        src_ref: &ObjectRef,
        dst_ref: &ObjectRef,
    ) {
        self.reconcile_remote_mutation(resolved, src_ref, Some(dst_ref), false);
        self.remember_remote_destination_if_known(resolved, dst_ref);
    }

    /// Remember an exact destination only when its parent chain reaches the backend
    /// root. Pending identities are never exact and stay undiscovered.
    pub(super) fn remember_remote_destination_if_known(
        &self,
        resolved: &ResolvedBackend,
        dst_ref: &ObjectRef,
    ) -> bool {
        if dst_ref.key.backend_id != resolved.backend_id {
            return false;
        }
        let mut known = self
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let paths = known.entry(resolved.backend_id.clone()).or_default();
        paths.remember_destination_if_parent_known(&resolved.root_stable_id, dst_ref)
    }

    pub(super) fn reconcile_remote_deletion(
        &self,
        resolved: &ResolvedBackend,
        src_ref: &ObjectRef,
    ) {
        self.reconcile_remote_mutation(resolved, src_ref, None, false);
    }

    pub(super) fn reconcile_copy_delete_move(
        &self,
        src: &Path,
        src_resolved: &ResolvedBackend,
        src_ref: &ObjectRef,
        dst: &Path,
        dst_resolved: &ResolvedBackend,
        dst_ref: &ObjectRef,
    ) {
        if src_ref.key == dst_ref.key && src == dst {
            return;
        }

        // The pre-copy destination ref identifies only what may have been replaced.
        self.invalidate_transfer_path(src, src_resolved, src_ref);
        self.invalidate_transfer_path(dst, dst_resolved, dst_ref);
    }

    pub(super) fn invalidate_transfer_path(
        &self,
        path: &Path,
        resolved: &ResolvedBackend,
        object: &ObjectRef,
    ) {
        if self.parse_virtual_path(path).is_some() {
            self.reconcile_remote_deletion(resolved, object);
        } else {
            self.purge_local_display_path_prefix(&resolved.backend_id, &path.to_string_lossy());
        }
    }
}

fn component_path_suffix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

fn stat_local_path_sync(path: &Path) -> Result<MetadataResult, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    Ok(metadata_result(path, &metadata, MetadataLevel::L1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_breadcrumbs_preserve_ancestor_object_context() {
        use iris_core_domain::types::object::ObjectContext;

        let runtime = AppRuntime::initialize();
        let backend_id = BackendId("breadcrumb-drive".into());
        let root_id = StableId("root".into());
        let folder_id = StableId("folder".into());
        let child_id = StableId("child".into());
        let folder_context = ObjectContext::new(String::from("folder-resource-key"));
        let child_context = ObjectContext::new(String::from("child-resource-key"));
        {
            let mut known = runtime
                .known_remote_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let paths = known.entry(backend_id.clone()).or_default();
            paths.remember_listed("folder", &folder_id, &root_id, Some(&folder_context));
            paths.remember_listed("folder/child", &child_id, &folder_id, Some(&child_context));
        }
        let child = Arc::new(ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: child_id,
            },
            parent_stable_id: Some(folder_id),
            display_path: runtime.absolute_display_path(&backend_id, "folder/child"),
            local_path_is_lossy: false,
            context: Some(child_context),
        });

        let breadcrumbs = runtime.breadcrumbs_for_directory(&DirectoryTarget::Object(child));
        let DirectoryTarget::Object(folder) = &breadcrumbs[1].target else {
            panic!("remote folder breadcrumb should have an exact object reference");
        };
        assert_eq!(
            folder
                .context
                .as_ref()
                .and_then(|context| context.downcast_ref::<String>())
                .map(String::as_str),
            Some("folder-resource-key")
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_breadcrumbs_start_at_the_root() {
        assert_eq!(
            local_breadcrumbs(Path::new("/Users/me"))
                .into_iter()
                .map(|segment| (segment.name, segment.target.display_path().to_owned()))
                .collect::<Vec<_>>(),
            vec![
                ("/".to_string(), "/".to_string()),
                ("Users".to_string(), "/Users".to_string()),
                ("me".to_string(), "/Users/me".to_string()),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn local_breadcrumbs_start_at_the_drive() {
        assert_eq!(
            local_breadcrumbs(Path::new(r"C:\Users"))
                .into_iter()
                .map(|segment| (segment.name, segment.target.display_path().to_owned()))
                .collect::<Vec<_>>(),
            vec![
                ("C:".to_string(), r"C:\".to_string()),
                ("Users".to_string(), r"C:\Users".to_string()),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn local_breadcrumbs_merges_root_into_the_drive_crumb() {
        assert_eq!(
            local_breadcrumbs(Path::new(r"C:\"))
                .into_iter()
                .map(|segment| (segment.name, segment.target.display_path().to_owned()))
                .collect::<Vec<_>>(),
            vec![("C:".to_string(), r"C:\".to_string())]
        );
    }

    #[test]
    fn stat_local_path_sync_reports_file_and_directory_kind() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file_path = temp.path().join("file.txt");
        let dir_path = temp.path().join("folder");
        std::fs::write(&file_path, b"contents").expect("write file");
        std::fs::create_dir(&dir_path).expect("create dir");

        let file_metadata = stat_local_path_sync(&file_path).expect("file metadata");
        assert!(!file_metadata.is_dir);
        assert_eq!(file_metadata.size, Some(8));
        assert_eq!(file_metadata.level, MetadataLevel::L1);

        let dir_metadata = stat_local_path_sync(&dir_path).expect("dir metadata");
        assert!(dir_metadata.is_dir);
        assert_eq!(dir_metadata.size, None);
        assert_eq!(dir_metadata.level, MetadataLevel::L1);
    }

    #[test]
    fn record_directory_snapshot_persists_complete_item_count() {
        let runtime = AppRuntime::initialize();
        let backend_id = BackendId("snapshot-test".to_string());
        let stable_id = StableId(format!(
            "dir-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));

        runtime.record_directory_snapshot(&backend_id, &stable_id, 7, true);

        let snapshot = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot(&backend_id.0, &stable_id.0)
            .expect("load snapshot")
            .expect("snapshot exists");
        assert_eq!(snapshot.item_count, 7);
        assert!(snapshot.is_complete);
    }

    #[test]
    fn cancelled_snapshot_write_reclaims_its_staging_rows() {
        let runtime = AppRuntime::initialize();
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_string_lossy().to_string();
        let backend_id = runtime.backend_id_for_path(temp.path());
        let parent_stable_id = runtime.stable_id_for_path(temp.path());
        let entry = iris_core_domain::types::list::ListEntry {
            object_ref: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId("pending-id".to_string()),
                },
                parent_stable_id: Some(parent_stable_id.clone()),
                display_path: temp
                    .path()
                    .join("pending.txt")
                    .to_string_lossy()
                    .to_string(),
            },
            sort_name_key: iris_core_domain::types::list::ListEntry::sort_name_key_for(
                "pending.txt",
            ),
            sort_extension_key: iris_core_domain::types::list::ListEntry::sort_extension_key_for(
                "pending.txt",
            ),
            name: "pending.txt".to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: Some(1),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
            annotation: None,
        };
        let write = runtime
            .begin_directory_snapshot_for_path(&root)
            .expect("snapshot generation");
        let generation = write.generation;
        assert!(runtime.append_directory_snapshot_entries(&write, &[entry]));
        drop(write);

        // Generations come from a durable counter and are never reused. A cancelled write
        // leaves no committed listing behind, and the next write still gets a fresh number.
        assert!(runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot_entries(&backend_id.0, &parent_stable_id.0)
            .expect("catalog read")
            .is_none_or(|entries| entries.is_empty()));
        let next = runtime
            .begin_directory_snapshot_for_path(&root)
            .expect("next snapshot generation");
        assert!(next.generation > generation);
        drop(next);
    }

    #[test]
    fn cached_s3_entries_restore_size_hints_into_object_context() {
        let runtime = AppRuntime::initialize();
        let backend_id = BackendId("s3:test".into());
        let parent_stable_id = StableId("root".into());
        let key = ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: parent_stable_id.clone(),
        };
        let mut entry = iris_core_domain::types::list::ListEntry::new(
            ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId("source".into()),
                },
                parent_stable_id: Some(parent_stable_id.clone()),
                display_path: "/synthetic/source.txt".into(),
            },
            "source.txt".into(),
            false,
        );
        entry.metadata_level = MetadataLevel::L1;
        entry.size = Some(12);
        let write = runtime
            .begin_directory_snapshot(&backend_id, &parent_stable_id)
            .expect("snapshot generation");
        assert!(runtime.append_directory_snapshot_entries(&write, &[entry]));
        assert!(runtime.complete_directory_snapshot(write));

        let cached_entries = runtime.cached_entries_for_key(&key, true);
        let [cached] = cached_entries.as_slice() else {
            panic!("expected one cached entry");
        };
        assert_eq!(
            cached
                .object_ref
                .context
                .as_ref()
                .and_then(|context| {
                    context.downcast_ref::<iris_core_domain::types::object::ObjectSizeHint>()
                })
                .map(|hint| hint.0),
            Some(12)
        );
    }

    #[test]
    fn cached_directory_entries_restore_completed_generation_and_filter_hidden_items() {
        let runtime = AppRuntime::initialize();
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_string_lossy().to_string();
        let backend_id = runtime.backend_id_for_path(temp.path());
        let parent_stable_id = runtime.stable_id_for_path(temp.path());
        let entry = |name: &str, stable_id: &str| iris_core_domain::types::list::ListEntry {
            object_ref: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId(stable_id.to_string()),
                },
                parent_stable_id: Some(parent_stable_id.clone()),
                display_path: temp.path().join(name).to_string_lossy().to_string(),
            },
            sort_name_key: iris_core_domain::types::list::ListEntry::sort_name_key_for(name),
            sort_extension_key: iris_core_domain::types::list::ListEntry::sort_extension_key_for(
                name,
            ),
            name: name.to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: Some(12),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
            annotation: None,
        };
        let entries = vec![
            entry("visible.txt", "visible-id"),
            entry(".hidden", "hidden-id"),
        ];
        let write = runtime
            .begin_directory_snapshot_for_path(&root)
            .expect("snapshot generation");
        assert!(runtime.append_directory_snapshot_entries(&write, &entries));
        assert!(runtime.complete_directory_snapshot(write));
        let key = ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: parent_stable_id.clone(),
        };
        assert!(runtime.has_recent_complete_directory_snapshot(&key));

        let visible = runtime.cached_directory_entries(&root, false);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");
        assert_eq!(visible[0].size, Some(12));
        assert!(visible[0].object_ref.context.is_none());

        let all = runtime.cached_directory_entries(&root, true);
        assert_eq!(all.len(), 2);

        let mut snapshot = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_snapshot(&backend_id.0, &parent_stable_id.0)
            .expect("load snapshot")
            .expect("snapshot exists");
        snapshot.snapshot_at =
            SystemTime::now() - DIRECTORY_SNAPSHOT_FAST_PATH_TTL - Duration::from_secs(1);
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upsert_snapshot(&snapshot)
            .expect("age snapshot");
        assert!(!runtime.has_recent_complete_directory_snapshot(&key));
    }

    #[test]
    fn drive_ordinary_snapshot_fast_path_reuses_matching_prefix() {
        use iris_catalog::repository::CachedDirectoryEntry;

        let runtime = AppRuntime::initialize();
        let backend_id = BackendId("google-drive:test".to_string());
        let folder = StableId("folder-id".to_string());
        let empty = StableId("empty-id".to_string());
        let parent_row = |stable_id: &str, path: &str, name: &str| CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: stable_id.to_string(),
            display_path: path.to_string(),
            name: name.to_string(),
            is_dir: true,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        let root_rows = [
            parent_row("folder-id", "/Drive/Folder", "Folder"),
            parent_row("empty-id", "/Drive/Empty", "Empty"),
        ];
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, "root")
            .expect("begin root snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(&backend_id.0, "root", generation, &root_rows)
            .expect("append root folders");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, "root", generation)
            .expect("complete root snapshot");
        let folder_object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: folder.clone(),
            },
            parent_stable_id: Some(StableId("root".to_string())),
            display_path: "/Drive/Folder".to_string(),
            context: None,
            local_path_is_lossy: false,
        };
        let child = CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "child-id".to_string(),
            display_path: "/Drive/Folder/Child.txt".to_string(),
            name: "Child.txt".to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: Some(1),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, &folder.0)
            .expect("begin folder snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(&backend_id.0, &folder.0, generation, &[child])
            .expect("append folder child");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, &folder.0, generation)
            .expect("complete folder snapshot");
        assert!(!runtime.drive_directory_needs_revalidation(&folder_object));
        assert!(runtime.has_recent_complete_directory_snapshot_for_object(&folder_object));
        let cached = runtime.cached_entries_for_object(&folder_object, true);
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].name, "Child.txt");

        // An ordinary empty folder keeps the fast path: no rows to mismatch and no
        // alias to force revalidation.
        let empty_object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: empty.clone(),
            },
            parent_stable_id: Some(StableId("root".to_string())),
            display_path: "/Drive/Empty".to_string(),
            context: None,
            local_path_is_lossy: false,
        };
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, &empty.0)
            .expect("begin empty snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, &empty.0, generation)
            .expect("complete empty snapshot");
        assert!(!runtime.drive_directory_needs_revalidation(&empty_object));
        assert!(runtime.has_recent_complete_directory_snapshot_for_object(&empty_object));
        assert!(runtime
            .cached_entries_for_object(&empty_object, true)
            .is_empty());
    }

    #[test]
    fn drive_shortcut_alias_bypasses_stale_snapshot_and_prefix_mismatch_revalidates() {
        use iris_catalog::repository::CachedDirectoryEntry;

        let runtime = AppRuntime::initialize();
        let backend_id = BackendId("google-drive:test".to_string());
        // The parent snapshot holds the exact alias row (`is_symlink && is_dir`).
        let alias_row = CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "alias-id".to_string(),
            display_path: "/Drive/Alias".to_string(),
            name: "Alias".to_string(),
            is_dir: true,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: true,
            symlink_target: None,
            is_inaccessible: false,
        };
        let physical_row = CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "physical-id".to_string(),
            display_path: "/Drive/Folder".to_string(),
            name: "Folder".to_string(),
            is_dir: true,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: None,
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, "root")
            .expect("begin parent snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(
                &backend_id.0,
                "root",
                generation,
                &[alias_row, physical_row],
            )
            .expect("append parent rows");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, "root", generation)
            .expect("complete parent snapshot");
        // The alias target contents are stale as soon as the shortcut retargets.
        let stale_child = CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "child-id".to_string(),
            display_path: "/Drive/Alias/Child.txt".to_string(),
            name: "Child.txt".to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: Some(1),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, "alias-id")
            .expect("begin alias snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(&backend_id.0, "alias-id", generation, &[stale_child])
            .expect("append stale child");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, "alias-id", generation)
            .expect("complete alias snapshot");
        let alias_object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("alias-id".to_string()),
            },
            parent_stable_id: Some(StableId("root".to_string())),
            display_path: "/Drive/Alias".to_string(),
            context: None,
            local_path_is_lossy: false,
        };
        assert!(runtime.drive_directory_needs_revalidation(&alias_object));
        assert!(!runtime.has_recent_complete_directory_snapshot_for_object(&alias_object));
        assert!(runtime
            .cached_entries_for_object(&alias_object, true)
            .is_empty());

        // A physical folder reached through another alias must not reuse rows stored
        // under a different logical prefix.
        let mismatched_child = CachedDirectoryEntry {
            local_path_is_lossy: false,
            stable_id: "other-child".to_string(),
            display_path: "/Drive/Other/Child.txt".to_string(),
            name: "Child.txt".to_string(),
            is_dir: false,
            is_type_known: true,
            metadata_level: MetadataLevel::L1,
            size: Some(1),
            mtime: None,
            ctime: None,
            is_symlink: false,
            symlink_target: None,
            is_inaccessible: false,
        };
        let generation = runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .begin_snapshot_generation(&backend_id.0, "physical-id")
            .expect("begin physical snapshot");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .append_snapshot_entries(
                &backend_id.0,
                "physical-id",
                generation,
                &[mismatched_child],
            )
            .expect("append mismatched child");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .complete_snapshot_generation(&backend_id.0, "physical-id", generation)
            .expect("complete physical snapshot");
        let physical_object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("physical-id".to_string()),
            },
            parent_stable_id: Some(StableId("root".to_string())),
            display_path: "/Drive/Folder".to_string(),
            context: None,
            local_path_is_lossy: false,
        };
        assert!(!runtime.drive_directory_needs_revalidation(&physical_object));
        assert!(!runtime.has_recent_complete_directory_snapshot_for_object(&physical_object));
        assert!(runtime
            .cached_entries_for_object(&physical_object, true)
            .is_empty());
        assert!(!runtime
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend_id)
            .is_some_and(|paths| paths.paths().any(|path| path == "/Drive/Other/Child.txt")));
    }

    #[test]
    fn path_completion_candidates_include_catalog_prefix_matches() {
        let runtime = AppRuntime::initialize();
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let root = format!("/tmp/iris-path-completion-{unique}");
        let child = format!("{root}/child");
        runtime
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upsert_object(&CachedObject {
                backend_id: "local".to_string(),
                stable_id: format!("path-completion-{unique}"),
                display_path: child.clone(),
                size: None,
                mtime: None,
                content_type: None,
                etag: None,
                cached_level: MetadataLevel::L1,
                last_accessed: SystemTime::now(),
            })
            .expect("catalog object insert");

        let candidates = runtime.path_completion_candidates(&format!("{root}/ch"), &root, 8);

        assert!(candidates.contains(&child));
    }
}

#[cfg(test)]
mod duplicate_folders_tests;
