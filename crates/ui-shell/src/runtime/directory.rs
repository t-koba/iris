use super::{remote_paths::EmptyListingCache, *};
use crate::state::{local_breadcrumbs, BreadcrumbSegment, DirectoryTarget};
use iris_backends::localfs::adapter::metadata_result;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

mod object_io;
mod reconcile;

const STAT_OBJECT_CONCURRENCY: usize = 16;

/// Navigation targets are strings. A lossy name can select another directory.
pub(crate) fn navigation_path(path: PathBuf) -> Option<String> {
    path.into_os_string().into_string().ok()
}

pub(crate) fn home_or_root() -> String {
    dirs_next::home_dir()
        .and_then(navigation_path)
        .unwrap_or_else(|| "/".into())
}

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
            .catalog()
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
            .catalog()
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
            pending: Vec::new(),
            backend_id: backend_id.clone(),
            dir_stable_id: dir_stable_id.clone(),
            generation,
            catalog: Arc::clone(&self.catalog),
            completed: false,
        })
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

        if trimmed == "~" || trimmed.starts_with("~/") {
            let home = navigation_path(dirs_next::home_dir()?)?;
            let rest = trimmed[1..].trim_start_matches('/');
            if Path::new(rest).has_root()
                || matches!(
                    Path::new(rest).components().next(),
                    Some(std::path::Component::Prefix(_))
                )
            {
                return None;
            }
            return Some(normalize_local_path(&PathBuf::from(home).join(rest)));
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
        if let Ok(paths) =
            self.catalog()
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

    pub(crate) fn cache_list_entry_metadata<'a>(
        &self,
        entries: impl Iterator<Item = &'a iris_core_domain::types::list::ListEntry>,
    ) {
        let cached: Vec<_> = entries
            .map(|entry| {
                let object = &entry.object_ref;
                if let Some((_, relative_path)) =
                    self.parse_virtual_display_path(&object.display_path)
                {
                    self.remember_remote_object(object, &relative_path);
                }
                cached_object(entry, None)
            })
            .collect();
        if !cached.is_empty() {
            let _ = self.catalog().upsert_objects(&cached);
        }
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
        let _ = self.catalog().upsert_snapshot(&snapshot);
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
            .catalog()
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
}

fn component_path_suffix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

fn cached_object(
    entry: &iris_core_domain::types::list::ListEntry,
    content_type: Option<String>,
) -> CachedObject {
    let object = &entry.object_ref;
    CachedObject {
        backend_id: object.key.backend_id.0.clone(),
        stable_id: object.key.stable_id.0.clone(),
        display_path: object.display_path.clone(),
        size: if entry.is_dir && entry.is_type_known {
            None
        } else {
            entry.size
        },
        mtime: entry.mtime,
        content_type,
        etag: None,
        cached_level: MetadataLevel::L1,
        last_accessed: SystemTime::now(),
    }
}

impl DirectorySnapshotWrite {
    pub(crate) fn push(&mut self, entry: &iris_core_domain::types::list::ListEntry) -> bool {
        self.pending.push(CachedDirectoryEntry {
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
        });
        self.pending.len() < DIRECTORY_BATCH_LIMIT || self.flush()
    }

    fn flush(&mut self) -> bool {
        if self.pending.is_empty() {
            return true;
        }
        let ok = self
            .catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_snapshot_entries(
                &self.backend_id.0,
                &self.dir_stable_id.0,
                self.generation,
                &self.pending,
            )
            .is_ok();
        self.pending.clear();
        ok
    }

    pub(crate) fn complete(mut self) -> bool {
        self.completed = self.flush()
            && self
                .catalog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .complete_snapshot_generation(
                    &self.backend_id.0,
                    &self.dir_stable_id.0,
                    self.generation,
                )
                .is_ok();
        self.completed
    }
}

fn stat_local_path_sync(path: &Path) -> Result<MetadataResult, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    Ok(metadata_result(path, &metadata, MetadataLevel::L1))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod duplicate_folders_tests;
