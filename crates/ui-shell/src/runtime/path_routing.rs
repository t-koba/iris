use super::*;

pub(super) enum NamedPathResolution {
    NoMatch,
    Matched(String),
    Ambiguous,
}

enum DisplayBackendMatch {
    NoMatch,
    Unique(BackendId, usize),
    Ambiguous,
}

impl AppRuntime {
    pub(super) fn register_volume_backend(&self, volume: &MountedVolume) -> Option<BackendId> {
        let backend_id = match volume.kind {
            VolumeKind::Nfs => BackendId(format!("nfs:{}", volume.mount_path.display())),
            _ => return None,
        };

        let mut registered_backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if registered_backends
            .iter()
            .any(|backend| backend.root_path == volume.mount_path)
        {
            return Some(backend_id);
        }

        let adapter: Arc<dyn BackendAdapter> = match volume.kind {
            VolumeKind::Nfs => Arc::new(LocalFsAdapter::nfs_mount(
                volume.mount_path.clone(),
                backend_id.clone(),
            )),
            _ => return None,
        };

        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .register(backend_id.clone(), adapter);
        registered_backends.push(RegisteredBackend {
            oauth_client: None,
            oauth_token_revoker: None,
            backend_id: backend_id.clone(),
            root_path: volume.mount_path.clone(),
            kind: volume.kind,
            display_name: volume.name.clone(),
            root_stable_id: get_local_stable_id(&volume.mount_path)
                .unwrap_or_else(|_| StableId(volume.mount_path.to_string_lossy().to_string())),
        });
        Some(backend_id)
    }

    fn registered_route(&self, path: &Path) -> Option<ResolvedBackend> {
        let backend = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|backend| path.starts_with(&backend.root_path))
            .max_by_key(|backend| backend.root_path.as_os_str().len())
            .cloned()?;
        // A volume may have been ejected since selecting its root.
        let adapter = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend.backend_id)?;
        Some(ResolvedBackend {
            backend_id: backend.backend_id,
            root_path: backend.root_path,
            kind: backend.kind,
            root_stable_id: backend.root_stable_id,
            adapter,
        })
    }

    /// Classify a drive without constructing an adapter (which opens its root).
    #[cfg(windows)]
    pub(super) fn drive_route_id(&self, path: &Path) -> BackendId {
        self.registered_route(path)
            .map_or_else(|| local_backend_for_path(path).0, |route| route.backend_id)
    }

    pub(super) fn resolve_backend(&self, path: &Path) -> ResolvedBackend {
        if let Some(route) = self.registered_route(path) {
            return route;
        }
        #[cfg(windows)]
        let (backend_id, root_path) = local_backend_for_path(path);
        #[cfg(not(windows))]
        let (backend_id, root_path) = (BackendId("local".to_string()), default_local_root());

        let adapter = self.ensure_local_adapter(&backend_id, &root_path);
        ResolvedBackend {
            backend_id,
            root_path,
            kind: VolumeKind::Local,
            root_stable_id: StableId("root".to_string()),
            adapter,
        }
    }

    pub(super) fn object_ref_for_path(
        &self,
        path: &Path,
        resolved: &ResolvedBackend,
    ) -> Result<ObjectRef, String> {
        if self.parse_virtual_path(path).is_some() {
            let relative_path = self.relative_display_path(path, resolved)?;
            if relative_path.is_empty() {
                return Ok(ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: resolved.backend_id.clone(),
                        stable_id: resolved.root_stable_id.clone(),
                    },
                    parent_stable_id: None,
                    display_path: relative_path,
                });
            }

            let (parent_relative, name) = relative_path
                .rsplit_once('/')
                .unwrap_or(("", &relative_path));
            let (known_stable_id, parent_stable_id, grandparent_id, context, parent_context) = {
                let known = self
                    .known_remote_paths
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let paths = known
                    .get(&resolved.backend_id)
                    .ok_or_else(|| remote_paths::incomplete_listing(""))?;
                let matched = paths.lookup(&resolved.root_stable_id, &relative_path)?;
                (
                    matched.id.cloned(),
                    matched.parent.clone(),
                    matched.grandparent.cloned(),
                    matched.context.cloned(),
                    matched.parent_context.cloned(),
                )
            };
            // Only construct an uncached final name after proving its exact parent chain
            // and absence from that parent's complete listing (e.g. a new upload target).
            if known_stable_id.is_none() {
                let parent = ObjectRef {
                    context: parent_context,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: resolved.backend_id.clone(),
                        stable_id: parent_stable_id.clone(),
                    },
                    parent_stable_id: grandparent_id,
                    display_path: parent_relative.to_owned(),
                };
                let name = resolved
                    .adapter
                    .decode_path_component(name)
                    .map_err(|error| error.to_string())?;
                let mut object = resolved
                    .adapter
                    .object_ref_for_child(&parent, &name)
                    .map_err(|error| error.to_string())?;
                let from_exact_parent = object.is_some();
                if object.is_none() {
                    object = resolved
                        .adapter
                        .object_ref_for_relative_path(&relative_path)
                        .map_err(|error| error.to_string())?;
                }
                if let Some(mut object) = object {
                    if object.key.backend_id != resolved.backend_id {
                        return Err("backend resolved a path for another backend".to_string());
                    }
                    match object.parent_stable_id.as_ref() {
                        Some(actual_parent) if actual_parent != &parent_stable_id => {
                            return Err(
                                "backend resolved a path under a different parent identity"
                                    .to_string(),
                            );
                        }
                        Some(_) => {}
                        None if from_exact_parent => {
                            object.parent_stable_id = Some(parent_stable_id);
                        }
                        None => {
                            return Err(
                                "backend could not verify the path's parent identity".to_string()
                            );
                        }
                    }
                    object.display_path = relative_path;
                    return Ok(object);
                }
            }

            let stable_id = known_stable_id.unwrap_or_else(|| {
                StableId(format!(
                    "pending:{}:{}",
                    resolved.backend_id.0, relative_path
                ))
            });
            return Ok(ObjectRef {
                context,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: resolved.backend_id.clone(),
                    stable_id,
                },
                parent_stable_id: Some(parent_stable_id),
                display_path: relative_path,
            });
        }

        let relative = path
            .strip_prefix(&resolved.root_path)
            .map_err(|error| error.to_string())?;
        // Directory-entry key, consistent with LocalFS listings and L0 rows:
        // path-encoded so each name is distinct. No native identity is
        // attached here, so `pin_move_source` on such refs fails closed.
        let stable_id = StableId(iris_platform_integration::staging::encode_path(path));
        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: path.to_str().is_none(),
            key: ObjectKey {
                backend_id: resolved.backend_id.clone(),
                stable_id,
            },
            parent_stable_id: None,
            display_path: relative.to_string_lossy().to_string(),
        })
    }

    pub(super) fn same_backend(
        &self,
        src: &Path,
        src_resolved: &ResolvedBackend,
        dst: &Path,
        dst_resolved: &ResolvedBackend,
    ) -> bool {
        if src_resolved.backend_id != dst_resolved.backend_id {
            return false;
        }

        if src_resolved.kind != VolumeKind::Local {
            return true;
        }

        same_filesystem(src, dst)
    }

    pub fn dnd_operation_for_drop(
        &self,
        sources: &[ObjectRef],
        destination_dir: &Path,
        modifiers: iced::keyboard::Modifiers,
    ) -> DndOperation {
        self.dnd_operation_for_paths(
            &sources
                .iter()
                .map(|source| PathBuf::from(&source.display_path))
                .collect::<Vec<_>>(),
            destination_dir,
            modifiers,
        )
    }

    pub fn dnd_operation_for_paths(
        &self,
        source_paths: &[PathBuf],
        destination_dir: &Path,
        modifiers: iced::keyboard::Modifiers,
    ) -> DndOperation {
        if let Some(forced) = forced_dnd_operation(modifiers) {
            return forced;
        }

        let should_move = !source_paths.is_empty()
            && source_paths
                .iter()
                .all(|source| self.should_move_path_by_default_for_drop(source, destination_dir));

        if should_move {
            DndOperation::Move
        } else {
            DndOperation::Copy
        }
    }

    pub(super) fn should_move_path_by_default_for_drop(
        &self,
        source: &Path,
        destination_dir: &Path,
    ) -> bool {
        let src_resolved = self.resolve_backend(source);
        let dst_resolved = self.resolve_backend(destination_dir);

        self.same_backend(source, &src_resolved, destination_dir, &dst_resolved)
    }

    pub fn object_ref_for_drop_path(&self, path: &Path) -> Result<ObjectRef, String> {
        // Pending transfers use absolute UI paths, just like pane selections.
        // Only the adapter receives a path relative to its registered root.
        let mut source = self.object_ref_for_display_path(path, false)?;
        source
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        source.display_path = path.to_string_lossy().into_owned();
        Ok(source)
    }

    pub(super) fn source_object_ref(
        &self,
        source: &ObjectRef,
        resolved: &ResolvedBackend,
    ) -> Result<ObjectRef, String> {
        source
            .ensure_operable()
            .map_err(|error| error.to_string())?;
        if source.key.backend_id != resolved.backend_id {
            return Err("Object belongs to a different backend than its display path".to_string());
        }
        let path = Path::new(&source.display_path);
        Ok(ObjectRef {
            key: ObjectKey {
                backend_id: resolved.backend_id.clone(),
                stable_id: source.key.stable_id.clone(),
            },
            display_path: self.relative_display_path(path, resolved)?,
            ..source.clone()
        })
    }

    pub(super) fn ensure_local_adapter(
        &self,
        backend_id: &BackendId,
        root_path: &Path,
    ) -> Arc<dyn BackendAdapter> {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(adapter) = registry.get(backend_id) {
            return adapter;
        }

        drop(registry);
        let adapter = Arc::new(LocalFsAdapter::new(
            root_path.to_path_buf(),
            backend_id.clone(),
        ));
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = registry.get(backend_id) {
            return existing;
        }
        registry.register(backend_id.clone(), adapter.clone());
        adapter
    }

    pub(super) fn absolute_display_path(
        &self,
        backend_id: &BackendId,
        relative_path: &str,
    ) -> String {
        let root = virtual_root_path(backend_id).to_string_lossy().to_string();
        if relative_path.is_empty() {
            root
        } else {
            join_display_path(&root, relative_path)
        }
    }

    pub(super) fn parse_virtual_display_path(&self, path: &str) -> Option<(BackendId, String)> {
        self.parse_virtual_path(Path::new(path))
    }

    pub(super) fn resolve_display_named_virtual_path(&self, input: &str) -> NamedPathResolution {
        let registered_backends = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        let (backend_id, prefix_len) = match matching_display_backend(&registered_backends, input) {
            DisplayBackendMatch::NoMatch => return NamedPathResolution::NoMatch,
            DisplayBackendMatch::Ambiguous => return NamedPathResolution::Ambiguous,
            DisplayBackendMatch::Unique(backend_id, prefix_len) => (backend_id, prefix_len),
        };
        let relative = input[prefix_len..].trim_start_matches('/');
        NamedPathResolution::Matched(
            self.absolute_display_path(&backend_id, &normalize_relative_display_path(relative)),
        )
    }

    pub(super) fn parse_virtual_path(&self, path: &Path) -> Option<(BackendId, String)> {
        let mut components = path.components();
        let root = components.next()?;
        if root != std::path::Component::RootDir {
            return None;
        }
        let marker = components.next()?;
        if marker.as_os_str() != REMOTE_ROOT_MARKER {
            return None;
        }
        let backend_component = components.next()?;
        let backend_id = BackendId(backend_component.as_os_str().to_string_lossy().to_string());
        let relative = components
            .filter_map(|component| match component {
                std::path::Component::Normal(segment) => {
                    Some(segment.to_string_lossy().to_string())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        Some((backend_id, relative))
    }

    pub(super) fn relative_display_path(
        &self,
        path: &Path,
        resolved: &ResolvedBackend,
    ) -> Result<String, String> {
        if let Some((id, relative)) = self.parse_virtual_path(path) {
            if id != resolved.backend_id {
                return Err("Virtual path belongs to a disconnected backend".into());
            }
            return Ok(relative);
        }
        path.strip_prefix(&resolved.root_path)
            .map_err(|error| error.to_string())
            .map(|relative| relative.to_string_lossy().to_string())
    }

    pub(super) fn object_ref_for_display_path(
        &self,
        path: &Path,
        allow_root: bool,
    ) -> Result<ObjectRef, String> {
        let resolved = self.resolve_backend(path);
        let object = self.object_ref_for_path(path, &resolved)?;
        if !allow_root && object.display_path.is_empty() {
            return Err(format!(
                "{} cannot target backend root directly",
                path.display()
            ));
        }
        Ok(object)
    }
}

fn matching_display_backend(backends: &[RegisteredBackend], input: &str) -> DisplayBackendMatch {
    let mut best: Option<(BackendId, usize, bool)> = None;
    for backend in backends {
        let name;
        let prefix = if is_shared_drive_backend_id(&backend.backend_id) {
            name = shared_drive_display_name(&backend.display_name);
            name.as_str()
        } else {
            backend.display_name.as_str()
        };
        if input != prefix
            && !input
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            continue;
        }
        match &mut best {
            Some((_, length, ambiguous)) if prefix.len() == *length => *ambiguous = true,
            Some((id, length, ambiguous)) if prefix.len() > *length => {
                *id = backend.backend_id.clone();
                *length = prefix.len();
                *ambiguous = false;
            }
            None => best = Some((backend.backend_id.clone(), prefix.len(), false)),
            _ => {}
        }
    }
    let Some((backend_id, length, ambiguous)) = best else {
        return DisplayBackendMatch::NoMatch;
    };
    if ambiguous {
        DisplayBackendMatch::Ambiguous
    } else {
        DisplayBackendMatch::Unique(backend_id, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn named_backend(backend_id: &str, display_name: &str) -> RegisteredBackend {
        let backend_id = BackendId(backend_id.to_owned());
        RegisteredBackend {
            root_path: virtual_root_path(&backend_id),
            backend_id,
            kind: VolumeKind::OtherNetwork,
            root_stable_id: StableId("root".into()),
            display_name: display_name.to_owned(),
            oauth_client: None,
            oauth_token_revoker: None,
        }
    }

    #[test]
    fn named_virtual_paths_fail_closed_when_best_prefix_is_ambiguous() {
        let label = shared_drive_display_name("Team account");
        let first = named_backend(
            "google-drive-shared:0123456789abcdef0123456789abcdef",
            "Team account",
        );
        let second = named_backend(
            "google-drive-shared:fedcba9876543210fedcba9876543210",
            "Team account",
        );
        assert!(matches!(
            matching_display_backend(&[first.clone(), second.clone()], &label),
            DisplayBackendMatch::Ambiguous
        ));
        assert!(matches!(
            matching_display_backend(
                std::slice::from_ref(&first),
                &format!("{label}/Shared folder")
            ),
            DisplayBackendMatch::Unique(id, length) if id == first.backend_id && length == label.len()
        ));

        assert!(matches!(
            matching_display_backend(&[first, second], &format!("{label}/Shared folder")),
            DisplayBackendMatch::Ambiguous
        ));
        assert!(matches!(
            matching_display_backend(&[], &label),
            DisplayBackendMatch::NoMatch
        ));
    }

    /// A file to drag and a destination folder on the same file system.
    fn drag_fixture() -> (tempfile::TempDir, ObjectRef, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_path = temp.path().join("src.txt");
        let dst_dir = temp.path().join("dst");
        fs::write(&src_path, b"drag-source").expect("write source");
        fs::create_dir(&dst_dir).expect("create dest");
        let source = crate::test_support::local_object_ref(&src_path.to_string_lossy());
        (temp, source, dst_dir)
    }

    #[test]
    fn source_object_ref_rejects_backend_mismatch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("source.txt");
        fs::write(&path, b"source").expect("write source");
        let runtime = app_runtime();
        let source = crate::test_support::local_object_ref(&path.to_string_lossy());
        let resolved = runtime.resolve_backend(&path);
        let mut mismatched = source;
        mismatched.key.backend_id = BackendId("other-backend".to_string());

        let error = runtime
            .source_object_ref(&mismatched, &resolved)
            .expect_err("identity mismatch must fail closed");

        assert!(error.contains("different backend"));
    }

    #[test]
    fn dnd_operation_defaults_to_move_on_same_filesystem() {
        let (_temp, source, dst_dir) = drag_fixture();

        let operation = app_runtime().dnd_operation_for_drop(
            &[source],
            &dst_dir,
            iced::keyboard::Modifiers::default(),
        );

        assert_eq!(operation, DndOperation::Move);
    }

    #[test]
    fn dnd_operation_honors_copy_override_modifier() {
        let (_temp, source, dst_dir) = drag_fixture();

        #[cfg(target_os = "macos")]
        let modifiers = iced::keyboard::Modifiers::ALT;
        #[cfg(not(target_os = "macos"))]
        let modifiers = iced::keyboard::Modifiers::CTRL;

        let operation = app_runtime().dnd_operation_for_drop(&[source], &dst_dir, modifiers);

        assert_eq!(operation, DndOperation::Copy);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dnd_operation_honors_alias_modifier_combo_on_macos() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_path = temp.path().join("src.txt");
        let dst_dir = temp.path().join("dst");
        fs::write(&src_path, b"drag-source").expect("write source");
        fs::create_dir(&dst_dir).expect("create dest");

        let operation = app_runtime().dnd_operation_for_paths(
            &[src_path],
            &dst_dir,
            iced::keyboard::Modifiers::ALT | iced::keyboard::Modifiers::LOGO,
        );

        assert_eq!(operation, DndOperation::Link);
    }

    #[test]
    fn source_object_ref_preserves_listing_context_for_pin() {
        use iris_core_domain::types::object::ObjectContext;
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("source.txt");
        fs::write(&path, b"source").expect("write source");
        let runtime = app_runtime();
        let mut source = crate::test_support::local_object_ref(&path.to_string_lossy());
        let resolved = runtime.resolve_backend(&path);
        source.key.backend_id = resolved.backend_id.clone();
        source.context = Some(ObjectContext::new("synthetic native identity".to_string()));
        let routed = runtime
            .source_object_ref(&source, &resolved)
            .expect("route source");
        assert_eq!(routed.key, source.key);
        let context = routed.context.as_ref().expect("context must survive");
        assert_eq!(
            context.downcast_ref::<String>().map(String::as_str),
            Some("synthetic native identity")
        );
        // Ad-hoc local refs carry path-encoded entry keys and no native
        // context, so pinning them fails closed.
        let ad_hoc = runtime
            .object_ref_for_path(&path, &resolved)
            .expect("ad-hoc ref");
        assert!(ad_hoc.context.is_none());
        assert_eq!(
            ad_hoc.key.stable_id,
            StableId(iris_platform_integration::staging::encode_path(&path))
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dnd_operation_honors_shortcut_modifier_on_windows() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_path = temp.path().join("src.txt");
        let dst_dir = temp.path().join("dst");
        fs::write(&src_path, b"drag-source").expect("write source");
        fs::create_dir(&dst_dir).expect("create dest");

        let operation = app_runtime().dnd_operation_for_paths(
            &[src_path],
            &dst_dir,
            iced::keyboard::Modifiers::ALT,
        );

        assert_eq!(operation, DndOperation::Link);
    }
}
