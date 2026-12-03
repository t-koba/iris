use super::*;

pub(super) type KnownRemotePaths = HashMap<BackendId, RemotePaths>;
pub(super) type RemoteChildren = HashSet<(String, StableId)>;

#[derive(Default)]
pub(super) struct RemotePaths {
    by_path: HashMap<String, HashMap<StableId, StableId>>,
    by_parent: HashMap<StableId, RemoteChildren>,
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

    pub(super) fn reconcile(&mut self, parent: &ObjectRef, seen: &RemoteChildren) {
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

    pub(super) fn lookup(
        &self,
        resolved: &ResolvedBackend,
        path: &str,
    ) -> Result<Option<(&StableId, &StableId)>, String> {
        let Some(ids) = self.by_path.get(path) else {
            return Ok(None);
        };
        let mut valid = ids
            .iter()
            .filter(|(_, parent)| self.has_parent_chain(resolved, path, parent));
        let first = valid.next();
        if valid.next().is_some() {
            return Err(format!(
                "Ambiguous remote path: {path}. Select the intended item from its listing."
            ));
        }
        Ok(first)
    }

    fn has_parent_chain(
        &self,
        resolved: &ResolvedBackend,
        mut path: &str,
        parent: &StableId,
    ) -> bool {
        let mut parent = parent.clone();
        loop {
            let prefix = parent_path(path);
            if prefix.is_empty() {
                return parent == resolved.root_stable_id;
            }
            parent = if let Some(ids) = self.by_path.get(prefix) {
                let Some(id) = ids.get(&parent) else {
                    return false;
                };
                id.clone()
            } else {
                // A path-addressed adapter can establish the identity of an uncached prefix.
                // Never use this fallback to override a conflicting cached prefix.
                let Ok(Some(reference)) = resolved.adapter.object_ref_for_relative_path(prefix)
                else {
                    return false;
                };
                if reference.key.backend_id != resolved.backend_id {
                    return false;
                }
                if reference.key.stable_id != parent
                    && !resolved
                        .adapter
                        .object_ref_for_relative_path(path)
                        .is_ok_and(|object| {
                            object.is_some_and(|object| {
                                object.key.backend_id == resolved.backend_id
                                    && object.parent_stable_id.as_ref() == Some(&parent)
                            })
                        })
                {
                    return false;
                }
                let Some(parent) = reference.parent_stable_id else {
                    return false;
                };
                parent
            };
            path = prefix;
        }
    }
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
