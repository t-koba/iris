use super::*;
use iris_core_domain::types::object::ObjectContext;

pub(super) type KnownRemotePaths = HashMap<BackendId, RemotePaths>;
pub(super) type RemoteChildren = HashSet<(String, StableId)>;

#[derive(Default)]
pub(super) struct RemotePaths {
    by_path: HashMap<String, HashMap<StableId, RemotePathEntry>>,
    by_parent: HashMap<StableId, RemoteChildren>,
    complete_parents: HashSet<StableId>,
    listing_tokens: HashMap<StableId, Arc<()>>,
}

struct RemotePathEntry {
    parent: StableId,
    context: Option<ObjectContext>,
}

pub(super) enum EmptyListingCache {
    Allow,
    Bypass,
}

/// Only the latest listing of a parent can publish an authoritative child set.
pub(super) struct RemoteListing<'a> {
    runtime: &'a AppRuntime,
    dir: &'a ObjectRef,
    token: Arc<()>,
}

impl<'a> RemoteListing<'a> {
    pub(super) fn begin(
        runtime: &'a AppRuntime,
        dir: &'a ObjectRef,
        path: &str,
        empty_cache: EmptyListingCache,
    ) -> Option<Self> {
        let ObjectKey {
            backend_id,
            stable_id,
        } = &dir.key;
        let mut known = runtime
            .known_remote_paths
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let paths = known.entry(backend_id.clone()).or_default();
        if matches!(empty_cache, EmptyListingCache::Allow)
            && paths.is_complete(stable_id)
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
    pub(super) context: Option<&'a ObjectContext>,
    pub(super) parent: &'a StableId,
    pub(super) parent_context: Option<&'a ObjectContext>,
    pub(super) grandparent: Option<&'a StableId>,
}

pub(super) struct RemoteChild<'a> {
    pub(super) id: &'a StableId,
    pub(super) context: Option<&'a ObjectContext>,
}

#[derive(Default)]
pub(super) struct RemoteMutation {
    pub(super) paths: Vec<(String, StableId, Option<String>)>,
    pub(super) snapshots: HashSet<StableId>,
}

impl RemotePaths {
    pub(super) fn paths(&self) -> impl Iterator<Item = &String> {
        self.by_path.keys()
    }

    pub(super) fn parent(&self, path: &str, id: &StableId) -> Option<&StableId> {
        Some(&self.by_path.get(path)?.get(id)?.parent)
    }

    pub(super) fn context(&self, path: &str, id: &StableId) -> Option<&ObjectContext> {
        self.by_path.get(path)?.get(id)?.context.as_ref()
    }

    pub(super) fn remember(
        &mut self,
        path: &str,
        id: &StableId,
        parent: &StableId,
        context: Option<&ObjectContext>,
    ) {
        self.remember_with_context(path, id, parent, context, false);
    }

    /// A fresh backend listing is authoritative, including when it reports no context.
    pub(super) fn remember_listed(
        &mut self,
        path: &str,
        id: &StableId,
        parent: &StableId,
        context: Option<&ObjectContext>,
    ) {
        self.remember_with_context(path, id, parent, context, true);
    }

    fn remember_with_context(
        &mut self,
        path: &str,
        id: &StableId,
        parent: &StableId,
        context: Option<&ObjectContext>,
        replace_context: bool,
    ) {
        if let Some(entry) = self
            .by_path
            .get_mut(path)
            .and_then(|ids| ids.get_mut(id))
            .filter(|entry| &entry.parent == parent)
        {
            // A cache or mutation observation without context cannot invalidate a live one.
            if replace_context || context.is_some() {
                entry.context = context.cloned();
            }
            return;
        }
        self.remove(path, id);
        self.complete_parents.remove(parent);
        self.by_path.entry(path.to_owned()).or_default().insert(
            id.clone(),
            RemotePathEntry {
                parent: parent.clone(),
                context: context.cloned(),
            },
        );
        self.by_parent
            .entry(parent.clone())
            .or_default()
            .insert((path.to_owned(), id.clone()));
    }

    fn remove(&mut self, path: &str, id: &StableId) {
        let Some(ids) = self.by_path.get_mut(path) else {
            return;
        };
        let Some(RemotePathEntry { parent, .. }) = ids.remove(id) else {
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

    /// A display path is only a constraint on a walk of exact parent/child edges.
    fn edge(&self, path: &str, id: &StableId) -> Option<&StableId> {
        self.parent(path, id).filter(|parent| {
            self.by_parent
                .get(*parent)
                .is_some_and(|children| children.contains(&(path.to_owned(), id.clone())))
        })
    }

    fn reaches_root(&self, root: &StableId, mut path: &str, start: &StableId) -> bool {
        let mut id = start.clone();
        while !path.is_empty() {
            let Some(parent) = self.edge(path, &id).cloned() else {
                return false;
            };
            id = parent;
            path = parent_path(path);
        }
        &id == root
    }

    /// Remember a path-addressed destination only when its parent chain is
    /// established to the backend root. Pending identities are never exact.
    pub(super) fn remember_destination_if_parent_known(
        &mut self,
        root: &StableId,
        dst: &ObjectRef,
    ) -> bool {
        if dst.display_path.is_empty() {
            return false;
        }
        if dst.key.stable_id.0.starts_with("pending:") {
            return false;
        }
        let Some(parent) = dst.parent_stable_id.as_ref() else {
            return false;
        };
        if !self.reaches_root(root, parent_path(&dst.display_path), parent) {
            return false;
        }
        self.remember(
            &dst.display_path,
            &dst.key.stable_id,
            parent,
            dst.context.as_ref(),
        );
        true
    }

    pub(super) fn reconcile_mutation(
        &mut self,
        root: &StableId,
        source: &ObjectRef,
        destination: Option<&ObjectRef>,
        preserves_id: bool,
    ) -> RemoteMutation {
        if source.display_path.is_empty() || &source.key.stable_id == root {
            return RemoteMutation::default();
        }
        let old = &source.display_path;
        let source_id = &source.key.stable_id;
        let observed_parent = self.edge(old, source_id);
        let source_parent = source.parent_stable_id.as_ref();
        let destination_parent = destination.and_then(|dst| dst.parent_stable_id.as_ref());
        let new = destination.filter(|dst| {
            preserves_id
                && !old.is_empty()
                && observed_parent.is_some()
                && source_parent.is_none_or(|parent| Some(parent) == observed_parent)
                && self.reaches_root(root, old, source_id)
                && !dst.display_path.is_empty()
                && destination_parent.is_some_and(|parent| {
                    self.reaches_root(root, parent_path(&dst.display_path), parent)
                })
        });
        let mut snapshots = [observed_parent, source_parent, destination_parent]
            .into_iter()
            .flatten()
            .cloned()
            .collect::<HashSet<_>>();
        let mut entries = Vec::new();
        let mut pending = vec![(old.clone(), source_id.clone())];
        while let Some((path, id)) = pending.pop() {
            snapshots.insert(id.clone());
            pending.extend(
                self.by_parent
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(|(child, child_id)| {
                        under_prefix(child, &path)
                            && parent_path(child) == path
                            && self.parent(child, child_id) == Some(&id)
                    })
                    .cloned(),
            );
            let new_binding = new.and_then(|dst| {
                let parent = if path == *old {
                    destination_parent
                } else {
                    self.parent(&path, &id)
                }?;
                Some((
                    format!("{}{}", dst.display_path, &path[old.len()..]),
                    parent.clone(),
                ))
            });
            self.remove(&path, &id);
            entries.push((path, id, new_binding));
        }
        for id in &snapshots {
            self.complete_parents.remove(id);
            self.listing_tokens.remove(id);
        }
        let paths = entries
            .into_iter()
            .map(|(old, id, binding)| {
                let new = binding.map(|(path, parent)| {
                    self.remember(&path, &id, &parent, None);
                    path
                });
                (old, id, new)
            })
            .collect();
        RemoteMutation { paths, snapshots }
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
        let mut parent_context = None;
        let mut grandparent = None;
        for (end, _) in path.match_indices('/') {
            let prefix = &path[..end];
            let child = self.unique_child(prefix, parent)?.ok_or_else(|| {
                format!(
                    "Remote path ancestor not found: {prefix}. Select an item from its listing."
                )
            })?;
            grandparent = Some(parent);
            parent = child.id;
            parent_context = child.context;
        }
        let child = self.unique_child(path, parent)?;
        Ok(RemotePathLookup {
            id: child.as_ref().map(|child| child.id),
            context: child.and_then(|child| child.context),
            parent,
            parent_context,
            grandparent,
        })
    }

    pub(super) fn unique_child(
        &self,
        path: &str,
        parent: &StableId,
    ) -> Result<Option<RemoteChild<'_>>, String> {
        if !self.is_complete(parent) {
            return Err(incomplete_listing(parent_path(path)));
        }
        let mut ids = self
            .by_path
            .get(path)
            .into_iter()
            .flatten()
            .filter(|(_, entry)| &entry.parent == parent);
        let child = ids.next();
        if ids.next().is_some() {
            return Err(format!(
                "Ambiguous remote path: {path}. Select the intended item from its listing."
            ));
        }
        Ok(child.map(|(id, entry)| RemoteChild {
            id,
            context: entry.context.as_ref(),
        }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef};

    fn object(
        backend: &BackendId,
        stable_id: &str,
        display_path: &str,
        parent: Option<&str>,
    ) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend.clone(),
                stable_id: StableId(stable_id.into()),
            },
            parent_stable_id: parent.map(|parent| StableId(parent.into())),
            display_path: display_path.into(),
        }
    }

    fn duplicate_folders() -> (BackendId, StableId, RemotePaths) {
        let backend = BackendId("test-duplicate".into());
        let root = StableId("root".into());
        let mut paths = RemotePaths::default();
        // Two folders share the display path "same"; each has a same-named child.
        paths.remember("same", &StableId("a".into()), &root, None);
        paths.remember("same", &StableId("b".into()), &root, None);
        paths.remember(
            "same/leaf",
            &StableId("a-child".into()),
            &StableId("a".into()),
            None,
        );
        paths.remember(
            "same/leaf",
            &StableId("b-child".into()),
            &StableId("b".into()),
            None,
        );
        (backend, root, paths)
    }

    #[test]
    fn authoritative_contextless_listing_clears_old_context() {
        let root = StableId("root".into());
        let child = StableId("child".into());
        let context = ObjectContext::new(String::from("stale key"));
        let mut paths = RemotePaths::default();
        paths.remember("file", &child, &root, Some(&context));
        paths.complete_parents.insert(root.clone());

        // An incomplete/cache-derived observation is not authoritative.
        paths.remember("file", &child, &root, None);
        assert!(paths
            .unique_child("file", &root)
            .unwrap()
            .unwrap()
            .context
            .is_some());

        // A new backend listing that omits context must not retain the stale value.
        paths.remember_listed("file", &child, &root, None);
        assert!(paths
            .unique_child("file", &root)
            .unwrap()
            .unwrap()
            .context
            .is_none());
    }

    #[test]
    fn stale_binding_prunes_context_for_the_whole_subtree() {
        let (backend, root, mut paths) = duplicate_folders();
        let root = object(&backend, &root.0, "", None);
        let a = StableId("a".into());
        let b = StableId("b".into());
        let payload = Arc::new(());
        let weak = Arc::downgrade(&payload);
        let context = ObjectContext::new(payload);
        paths.remember("same", &a, &root.key.stable_id, Some(&context));
        paths.remember("same/leaf", &StableId("a-child".into()), &a, Some(&context));
        drop(context);
        assert!(weak.upgrade().is_some());

        paths.complete_listing(&root, &HashSet::from([(String::from("same"), b.clone())]));
        assert_eq!(
            paths
                .unique_child("same", &root.key.stable_id)
                .unwrap()
                .unwrap()
                .id,
            &b
        );
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn escaped_separator_name_resolves_as_one_remote_path_component() {
        let backend = BackendId("test-escaped-name".into());
        let root = object(&backend, "root", "", None);
        let parent = object(&backend, "drive-folder", "Sales%2FEMEA", Some("root"));
        let child = object(
            &backend,
            "report",
            "Sales%2FEMEA/Report",
            Some("drive-folder"),
        );
        let mut paths = RemotePaths::default();
        paths.remember(
            &parent.display_path,
            &parent.key.stable_id,
            &root.key.stable_id,
            None,
        );
        paths.remember(
            &child.display_path,
            &child.key.stable_id,
            &parent.key.stable_id,
            None,
        );
        paths.complete_listing(
            &root,
            &HashSet::from([(parent.display_path.clone(), parent.key.stable_id.clone())]),
        );
        paths.complete_listing(
            &parent,
            &HashSet::from([(child.display_path.clone(), child.key.stable_id.clone())]),
        );

        let lookup = paths
            .lookup(&root.key.stable_id, &child.display_path)
            .unwrap();
        assert_eq!(lookup.id, Some(&child.key.stable_id));
        assert_eq!(lookup.parent, &parent.key.stable_id);
        assert_eq!(lookup.grandparent, Some(&root.key.stable_id));
    }

    #[test]
    fn preserving_rename_rebinds_only_the_exact_source_subtree() {
        let (backend, root, mut paths) = duplicate_folders();
        let src = object(&backend, "a", "same", Some("root"));
        let dst = object(&backend, "a", "renamed", Some("root"));
        // Simulate a stable-ID-preserving backend move.
        let mutation = paths.reconcile_mutation(&root, &src, Some(&dst), true);
        assert!(mutation.paths.iter().any(|(old, id, new)| {
            old == "same" && id.0 == "a" && new.as_deref() == Some("renamed")
        }));
        assert!(mutation.paths.iter().any(|(old, id, new)| {
            old == "same/leaf" && id.0 == "a-child" && new.as_deref() == Some("renamed/leaf")
        }));
        // The same-path sibling and its child stay bound.
        assert_eq!(
            paths.parent("same", &StableId("b".into())),
            Some(&StableId("root".into()))
        );
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        assert_eq!(
            paths.parent("renamed", &StableId("a".into())),
            Some(&StableId("root".into()))
        );
        assert_eq!(
            paths.parent("renamed/leaf", &StableId("a-child".into())),
            Some(&StableId("a".into()))
        );
        assert!(paths.parent("same", &StableId("a".into())).is_none());
        // Affected identities are invalidated without touching the sibling.
        assert!(mutation.snapshots.contains(&StableId("a".into())));
        assert!(mutation.snapshots.contains(&StableId("root".into())));
        assert!(!mutation.snapshots.contains(&StableId("b".into())));
    }

    #[test]
    fn path_addressed_move_retires_old_and_remembers_new_only_when_parent_known() {
        let (backend, root, mut paths) = duplicate_folders();
        let src = object(&backend, "a", "same", Some("root"));
        let dst = object(&backend, "a-new", "renamed", Some("root"));
        let mutation = paths.reconcile_mutation(&root, &src, Some(&dst), false);
        // No rebind for a changed identity.
        assert!(mutation.paths.iter().all(|(_, _, new)| new.is_none()));
        assert!(paths.parent("same", &StableId("a".into())).is_none());
        assert!(paths
            .parent("same/leaf", &StableId("a-child".into()))
            .is_none());
        // Sibling bindings survive the exact retire.
        assert_eq!(
            paths.parent("same", &StableId("b".into())),
            Some(&StableId("root".into()))
        );
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        // The new root is remembered only when its parent chain reaches the backend root.
        assert!(paths.remember_destination_if_parent_known(&root, &dst));
        assert_eq!(
            paths.parent("renamed", &StableId("a-new".into())),
            Some(&StableId("root".into()))
        );
        // An unknown parent never creates a binding.
        let orphan = object(&backend, "orphan-new", "orphan/renamed", Some("orphan"));
        assert!(!paths.remember_destination_if_parent_known(&root, &orphan));
        assert!(paths
            .parent("orphan/renamed", &StableId("orphan-new".into()))
            .is_none());
        // Pending identities are never remembered.
        let pending = object(&backend, "pending:test:same", "pending-path", Some("root"));
        assert!(!paths.remember_destination_if_parent_known(&root, &pending));
    }

    #[test]
    fn root_mutation_does_not_retire_backend_children() {
        let (backend, root, mut paths) = duplicate_folders();
        let source = object(&backend, "root", "", None);
        let destination = object(&backend, "root", "renamed", None);

        let mutation = paths.reconcile_mutation(&root, &source, Some(&destination), true);

        assert!(mutation.paths.is_empty());
        assert_eq!(paths.parent("same", &StableId("a".into())), Some(&root));
        assert_eq!(paths.parent("same", &StableId("b".into())), Some(&root));
    }

    #[test]
    fn uncertain_ancestry_invalidates_only_the_selected_subtree() {
        let (backend, root, mut paths) = duplicate_folders();
        // Source ancestry is unknown: no observed edge for this ID at this path.
        let unknown = object(&backend, "unknown", "same", Some("root"));
        let dst = object(&backend, "unknown", "renamed", Some("root"));
        let mutation = paths.reconcile_mutation(&root, &unknown, Some(&dst), true);
        assert!(mutation.paths.iter().all(|(_, _, new)| new.is_none()));
        // The selected unknown subtree is retired, but the proven sibling stays bound.
        assert_eq!(
            paths.parent("same", &StableId("b".into())),
            Some(&StableId("root".into()))
        );
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        // A proven source with an unproven destination parent also fails closed.
        let src = object(&backend, "a", "same", Some("root"));
        let orphan_dst = object(&backend, "a", "orphan/renamed", Some("orphan"));
        let mutation = paths.reconcile_mutation(&root, &src, Some(&orphan_dst), true);
        assert!(mutation.paths.iter().all(|(_, _, new)| new.is_none()));
        assert!(paths.parent("same", &StableId("a".into())).is_none());
        assert_eq!(
            paths.parent("same", &StableId("b".into())),
            Some(&StableId("root".into()))
        );
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
    }
}
