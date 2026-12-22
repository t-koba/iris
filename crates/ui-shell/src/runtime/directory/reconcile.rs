//! Catalog and cache reconciliation after file and directory mutations.

use super::*;

impl AppRuntime {
    pub(in crate::runtime) fn rebind_local_display_path_prefix(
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
        let _ = self.catalog().rebind_display_path_prefix(
            &backend_id.0,
            old_display_path,
            new_display_path,
        );
    }

    pub(in crate::runtime) fn purge_local_display_path_prefix(
        &self,
        backend_id: &BackendId,
        display_path: &str,
    ) {
        self.clear_negative_path_prefix(backend_id, display_path);
        self.clear_parent_empty_cache(backend_id, display_path);
        let removed_stable_ids = self
            .catalog()
            .delete_objects_by_display_path_prefix(&backend_id.0, display_path)
            .unwrap_or_default();
        for stable_id in removed_stable_ids {
            if let Some(cache) = &self.session_cache {
                let _ = cache.remove_prefix(&format!("thumb:{}:{}:", backend_id.0, stable_id));
            }
        }
    }

    pub(in crate::runtime) fn reconcile_remote_mutation(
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
            let catalog = self.catalog();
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
        let catalog = self.catalog();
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
    pub(in crate::runtime) fn retire_remote_source_and_remember_destination(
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
    pub(in crate::runtime) fn remember_remote_destination_if_known(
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

    pub(in crate::runtime) fn reconcile_remote_deletion(
        &self,
        resolved: &ResolvedBackend,
        src_ref: &ObjectRef,
    ) {
        self.reconcile_remote_mutation(resolved, src_ref, None, false);
    }

    pub(in crate::runtime) fn reconcile_copy_delete_move(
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

    pub(in crate::runtime) fn invalidate_transfer_path(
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
