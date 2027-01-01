use super::*;

impl AppRuntime {
    /// Creates the destination directory and returns its exact object. A create-only WebDAV
    /// transfer uses MKCOL without rechecking for an existing collection: it must reject an
    /// occupied path rather than merge into a collection that appeared after preflight.
    pub(super) async fn create_transfer_directory(
        &self,
        resolved: &ResolvedBackend,
        path: &Path,
        resolution: &ConflictResolution,
        guidance: &BackendErrorGuidance,
    ) -> Result<Option<ObjectRef>, String> {
        let create_only = matches!(resolution, ConflictResolution::Fail);
        if !self.is_virtual_display_path(&path.to_string_lossy()) {
            if create_only {
                // mkdir itself rejects any entry that won the race, including a folder.
                return create_local_directory_if_missing(resolved, path).await;
            }
            // Check the entry itself at each level, including mounted shares. A
            // cached stat of the target cannot authorize writing children here.
            match tokio::fs::symlink_metadata(path).await {
                Ok(meta) if meta.is_dir() && !redirecting_directory(path, &meta) => {
                    return Ok(None)
                }
                Ok(_) => return Err(guidance.unsafe_merge.clone()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            return create_local_directory_if_missing(resolved, path).await;
        }
        if !(create_only && resolved.is_webdav()) && self.path_exists(path, guidance).await? {
            if create_only {
                return Err(guidance.conflict.clone());
            }
            return Ok(None);
        }

        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent", path.display()))?;
        let parent_ref = self.object_ref_for_display_path(parent, true)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{} has no final component", path.display()))?;
        let name = resolved
            .adapter
            .decode_path_component(name)
            .map_err(|error| error.to_string())?;
        let created = resolved
            .adapter
            .mkdir(&parent_ref, &name)
            .await
            .map_err(|error| error.to_string())?;
        if is_google_drive_backend_id(&resolved.backend_id) {
            require_exact_drive_creation(resolved, path, Some(&created))?;
        }
        self.remember_remote_object(&created, &created.display_path);
        Ok(Some(created))
    }

    pub(super) async fn verify_directory_copy(
        &self,
        src: &ObjectRef,
        src_resolved: &ResolvedBackend,
        dst: &ObjectRef,
        dst_resolved: &ResolvedBackend,
        high_risk_path: bool,
        control: &TransferControl,
    ) -> Result<(), String> {
        let src_children = self
            .list_directory_children(src, src_resolved, Some(control))
            .await?;
        let dst_children = self
            .list_directory_children(dst, dst_resolved, Some(control))
            .await?;
        if src_children.len() != dst_children.len() {
            return Err(format!(
                "verify failed: directory child count mismatch src={} dst={}",
                src.display_path, dst.display_path
            ));
        }

        // Name strings are safe keys only after all local names round-trip.
        for entry in src_children.iter().chain(&dst_children) {
            entry
                .object_ref
                .ensure_operable()
                .map_err(|error| error.to_string())?;
        }
        let dst_by_name = dst_children
            .into_iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect::<HashMap<_, _>>();

        for src_child in src_children {
            let Some(dst_child) = dst_by_name.get(&src_child.name) else {
                return Err(format!(
                    "verify failed: missing destination child '{}' under {}",
                    src_child.name, dst.display_path
                ));
            };
            if src_child.is_dir != dst_child.is_dir {
                return Err(format!(
                    "verify failed: type mismatch for child '{}' src={} dst={}",
                    src_child.name, src.display_path, dst.display_path
                ));
            }
            if src_child.is_dir {
                Box::pin(self.verify_directory_copy(
                    &src_child.object_ref,
                    src_resolved,
                    &dst_child.object_ref,
                    dst_resolved,
                    high_risk_path,
                    control,
                ))
                .await?;
            } else {
                let src_ref = self.source_object_ref(&src_child.object_ref, src_resolved)?;
                let dst_ref = self.source_object_ref(&dst_child.object_ref, dst_resolved)?;
                verify_object_copy(
                    src_resolved.adapter.as_ref(),
                    &src_ref,
                    dst_resolved.adapter.as_ref(),
                    &dst_ref,
                    high_risk_path,
                )
                .await?;
            }
        }

        Ok(())
    }
}

/// Accept only a create receipt for an exact object on this Drive, never a path-derived ID.
pub(super) fn require_exact_drive_creation<'a>(
    resolved: &ResolvedBackend,
    path: &Path,
    created: Option<&'a ObjectRef>,
) -> Result<&'a ObjectRef, String> {
    created
        .filter(|object| {
            let id = &object.key.stable_id;
            object.key.backend_id == resolved.backend_id
                && id != &resolved.root_stable_id
                && object.parent_stable_id.as_ref() != Some(id)
                && id.0 != "root"
                && !id.0.is_empty()
                && !id.0.starts_with("pending:")
        })
        .ok_or_else(|| {
            format!(
                "Could not establish rollback ownership for created Drive object {}: no exact ID returned",
                path.display()
            )
        })
}

/// Runs VerifyLight and escalates to VerifyStrong when required or inconclusive.
pub(super) async fn verify_object_copy(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    high_risk_path: bool,
) -> Result<Option<[u8; 32]>, String> {
    iris_transfer::verify::verify_copy(src_backend, src, dst_backend, dst, false, high_risk_path)
        .await
        .map_err(|error| error.to_string())?
}
