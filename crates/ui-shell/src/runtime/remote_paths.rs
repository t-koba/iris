use super::*;

pub(super) type KnownRemotePaths = HashMap<BackendId, RemotePaths>;
pub(super) type RemoteChildren = HashSet<(String, StableId)>;

#[derive(Default)]
pub(super) struct RemotePaths {
    by_path: HashMap<String, HashMap<StableId, StableId>>,
    by_parent: HashMap<StableId, RemoteChildren>,
    complete_parents: HashSet<StableId>,
    listing_tokens: HashMap<StableId, Arc<()>>,
}

/// Only the latest listing of a parent can publish an authoritative child set.
pub(super) struct RemoteListing<'a> {
    runtime: &'a AppRuntime,
    dir: &'a ObjectRef,
    token: Arc<()>,
}

impl<'a> RemoteListing<'a> {
    pub(super) fn begin(runtime: &'a AppRuntime, dir: &'a ObjectRef, path: &str) -> Option<Self> {
        let ObjectKey {
            backend_id,
            stable_id,
        } = &dir.key;
        let mut known = runtime
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let paths = known.entry(backend_id.clone()).or_default();
        if paths.is_complete(stable_id)
            && !paths.by_parent.contains_key(stable_id)
            && runtime.negative_cache_contains(
                backend_id,
                path,
                NegativeCacheKind::EmptyDirectory(stable_id.clone()),
            )
        {
            return None;
        }
        let token = paths.begin_listing(stable_id);
        Some(Self {
            runtime,
            dir,
            token,
        })
    }

    pub(super) fn complete(self, path: &str, seen: &RemoteChildren) {
        self.with_current(|paths| {
            paths.complete_listing(self.dir, seen);
            // Publish the empty hint under the same lock as the identity set.
            if seen.is_empty() {
                self.runtime.remember_negative_path(
                    &self.dir.key.backend_id,
                    path,
                    NegativeCacheKind::EmptyDirectory(self.dir.key.stable_id.clone()),
                );
            }
        });
    }

    fn with_current(&self, update: impl FnOnce(&mut RemotePaths)) {
        let mut known = self
            .runtime
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(paths) = known.get_mut(&self.dir.key.backend_id).filter(|paths| {
            paths
                .listing_tokens
                .get(&self.dir.key.stable_id)
                .is_some_and(|current| Arc::ptr_eq(current, &self.token))
        }) {
            update(paths);
        }
    }
}

impl Drop for RemoteListing<'_> {
    fn drop(&mut self) {
        self.with_current(|paths| {
            paths.listing_tokens.remove(&self.dir.key.stable_id);
        });
    }
}

pub(super) struct RemotePathLookup<'a> {
    pub(super) id: Option<&'a StableId>,
    pub(super) parent: &'a StableId,
    pub(super) grandparent: Option<&'a StableId>,
}

impl RemotePaths {
    pub(super) fn paths(&self) -> impl Iterator<Item = &String> {
        self.by_path.keys()
    }

    pub(super) fn parent(&self, path: &str, id: &StableId) -> Option<&StableId> {
        self.by_path.get(path)?.get(id)
    }

    pub(super) fn remember(&mut self, path: &str, id: &StableId, parent: &StableId) {
        if self.parent(path, id) == Some(parent) {
            return;
        }
        self.remove(path, id);
        self.complete_parents.remove(parent);
        self.by_path
            .entry(path.to_owned())
            .or_default()
            .insert(id.clone(), parent.clone());
        self.by_parent
            .entry(parent.clone())
            .or_default()
            .insert((path.to_owned(), id.clone()));
    }

    fn remove(&mut self, path: &str, id: &StableId) {
        let Some(ids) = self.by_path.get_mut(path) else {
            return;
        };
        let Some(parent) = ids.remove(id) else {
            return;
        };
        self.complete_parents.remove(&parent);
        self.complete_parents.remove(id);
        if ids.is_empty() {
            self.by_path.remove(path);
        }
        if let Some(children) = self.by_parent.get_mut(&parent) {
            children.remove(&(path.to_owned(), id.clone()));
            if children.is_empty() {
                self.by_parent.remove(&parent);
            }
        }
    }

    fn complete_listing(&mut self, parent: &ObjectRef, seen: &RemoteChildren) {
        let mut stale = self
            .by_parent
            .get(&parent.key.stable_id)
            .into_iter()
            .flatten()
            .filter(|child| under_prefix(&child.0, &parent.display_path) && !seen.contains(*child))
            .cloned()
            .collect::<Vec<_>>();
        while let Some((path, id)) = stale.pop() {
            self.remove(&path, &id);
            stale.extend(
                self.by_parent
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(|(child_path, _)| under_prefix(child_path, &path))
                    .cloned(),
            );
        }
        // A concurrent cache change or an entry without this parent can leave an
        // observed child out of the identity index even though the cursor reached EOF.
        let parent_id = &parent.key.stable_id;
        if seen
            .iter()
            .all(|(path, id)| self.parent(path, id) == Some(parent_id))
        {
            self.complete_parents.insert(parent_id.clone());
        } else {
            self.complete_parents.remove(parent_id);
        }
    }

    pub(super) fn rebind_prefix(&mut self, old: &str, new: &str, new_parent: Option<&StableId>) {
        let changes_parent = parent_path(old) != parent_path(new);
        if changes_parent && new_parent.is_none() {
            self.forget_prefix(old);
            return;
        }
        for (path, id) in self.entries_with_prefix(old) {
            let parent = if path == old && changes_parent {
                new_parent
            } else {
                self.parent(&path, &id)
            }
            .cloned();
            self.remove(&path, &id);
            if let Some(parent) = parent {
                self.remember(&format!("{new}{}", &path[old.len()..]), &id, &parent);
            }
        }
    }

    pub(super) fn forget_prefix(&mut self, prefix: &str) {
        for (path, id) in self.entries_with_prefix(prefix) {
            self.remove(&path, &id);
        }
    }

    fn entries_with_prefix(&self, prefix: &str) -> Vec<(String, StableId)> {
        self.by_path
            .iter()
            .filter(|(path, _)| path.as_str() == prefix || under_prefix(path, prefix))
            .flat_map(|(path, ids)| ids.keys().map(|id| (path.clone(), id.clone())))
            .collect()
    }

    fn begin_listing(&mut self, parent: &StableId) -> Arc<()> {
        self.complete_parents.remove(parent);
        let token = Arc::new(());
        self.listing_tokens.insert(parent.clone(), token.clone());
        token
    }

    #[cfg(test)]
    pub(super) fn has_listing_token(&self, parent: &StableId) -> bool {
        self.listing_tokens.contains_key(parent)
    }

    pub(super) fn is_complete(&self, parent: &StableId) -> bool {
        self.complete_parents.contains(parent)
    }

    pub(super) fn lookup<'a>(
        &'a self,
        root: &'a StableId,
        path: &str,
    ) -> Result<RemotePathLookup<'a>, String> {
        let mut parent = root;
        let mut grandparent = None;
        for (end, _) in path.match_indices('/') {
            let prefix = &path[..end];
            let id = self.unique_child(prefix, parent)?.ok_or_else(|| {
                format!(
                    "Remote path ancestor not found: {prefix}. Select an item from its listing."
                )
            })?;
            grandparent = Some(parent);
            parent = id;
        }
        Ok(RemotePathLookup {
            id: self.unique_child(path, parent)?,
            parent,
            grandparent,
        })
    }

    fn unique_child(&self, path: &str, parent: &StableId) -> Result<Option<&StableId>, String> {
        if !self.is_complete(parent) {
            return Err(incomplete_listing(parent_path(path)));
        }
        let mut ids = self
            .by_path
            .get(path)
            .into_iter()
            .flatten()
            .filter_map(|(id, listed_parent)| (listed_parent == parent).then_some(id));
        let id = ids.next();
        if ids.next().is_some() {
            return Err(format!(
                "Ambiguous remote path: {path}. Select the intended item from its listing."
            ));
        }
        Ok(id)
    }
}

pub(super) fn incomplete_listing(directory: &str) -> String {
    let directory = if directory.is_empty() {
        "the backend root"
    } else {
        directory
    };
    format!("Incomplete remote listing for {directory}. Open or refresh that directory first.")
}

pub(super) fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn under_prefix(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        !path.is_empty()
    } else {
        path.strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
    }
}
