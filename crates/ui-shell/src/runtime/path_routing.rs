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

/// Returns the path relative to a backend root without rewriting the path used
/// for I/O. Windows drive/verbatim prefixes and registered SMB drive aliases
/// are resolved here, while I/O continues through the mount's original root.
pub(super) fn root_relative_path(path: &Path, root: &Path) -> Result<std::path::PathBuf, String> {
    iris_platform_integration::path::strip_path_prefix(path, root)
        .map_err(|error| error.to_string())
}

fn root_prefix_matches(path: &Path, root: &Path) -> bool {
    iris_platform_integration::path::path_starts_with_root(path, root)
}

fn root_prefix_matches_with_alias(path: &Path, root: &Path, remote_root: Option<&Path>) -> bool {
    root_prefix_matches(path, root)
        || remote_root.is_some_and(|remote_root| root_prefix_matches(path, remote_root))
}

fn root_match_length(path: &Path, root: &Path, remote_root: Option<&Path>) -> Option<usize> {
    if !root_prefix_matches_with_alias(path, root, remote_root) {
        return None;
    }
    [Some(root), remote_root]
        .into_iter()
        .flatten()
        .filter(|candidate| root_prefix_matches(path, candidate))
        .map(|candidate| candidate.as_os_str().len())
        .max()
}

fn root_relative_path_with_alias(
    path: &Path,
    root: &Path,
    remote_root: Option<&Path>,
) -> Result<std::path::PathBuf, String> {
    match root_relative_path(path, root) {
        Ok(relative) => Ok(relative),
        Err(root_error) => remote_root
            .and_then(|remote_root| root_relative_path(path, remote_root).ok())
            .ok_or(root_error),
    }
}

pub(super) fn root_relative_path_for_backend(
    path: &Path,
    resolved: &ResolvedBackend,
) -> Result<std::path::PathBuf, String> {
    root_relative_path_with_alias(path, &resolved.root_path, resolved.remote_root.as_deref())
}

fn smb_remote_root(volume: &MountedVolume) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if volume.kind != VolumeKind::Smb {
            return None;
        }
        let remote = volume.remote.as_ref()?;
        let valid_component = |value: &str| {
            !value.is_empty()
                && value != "."
                && value != ".."
                && !value
                    .chars()
                    .any(|character| matches!(character, '\\' | '/' | '\0'))
        };
        if !valid_component(&remote.server) {
            return None;
        }
        let path: Vec<_> = remote.remote_path.split('/').collect();
        if path.is_empty() || path.iter().any(|part| !valid_component(part)) {
            return None;
        }
        Some(PathBuf::from(format!(
            "\\\\{}\\{}\\",
            remote.server,
            path.join("\\")
        )))
    }
    #[cfg(not(windows))]
    {
        let _ = volume;
        None
    }
}

impl AppRuntime {
    pub(super) fn register_volume_backend(&self, volume: &MountedVolume) -> Option<BackendId> {
        let protocol = match volume.kind {
            VolumeKind::Smb => "smb",
            VolumeKind::Nfs => "nfs",
            _ => return None,
        };
        let backend_id = BackendId(format!("{protocol}:{}", volume.mount_path.to_str()?));

        loop {
            let mut registered_backends = self
                .registered_backends
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = registered_backends
                .iter_mut()
                .find(|backend| backend.root_path == volume.mount_path)
            {
                if existing.kind == volume.kind {
                    existing.remote_root = smb_remote_root(volume);
                    return Some(existing.backend_id.clone());
                }
                drop(registered_backends);
                self.unregister_mount(&volume.mount_path);
                continue;
            }

            let adapter = Arc::new(LocalFsAdapter::network_mount(
                volume.mount_path.clone(),
                backend_id.clone(),
            ));
            self.registry
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .register(backend_id.clone(), adapter);
            registered_backends.push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id: backend_id.clone(),
                root_path: volume.mount_path.clone(),
                remote_root: smb_remote_root(volume),
                kind: volume.kind,
                display_name: volume.name.clone(),
                // Like local disks, mount routes need no inode at registration.
                // Resolve actual file identities on access, never stat a potentially
                // offline server under the registry lock on the UI thread.
                root_stable_id: StableId("root".into()),
            });
            return Some(backend_id);
        }
    }

    fn registered_route(&self, path: &Path) -> Option<ResolvedBackend> {
        let backend = self
            .registered_backends
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter_map(|backend| {
                root_match_length(path, &backend.root_path, backend.remote_root.as_deref())
                    .map(|length| (backend, length))
            })
            .max_by_key(|(_, length)| *length)
            .map(|(backend, _)| backend.clone())?;
        // A volume may have been ejected since selecting its root.
        let adapter = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&backend.backend_id)?;
        Some(ResolvedBackend {
            backend_id: backend.backend_id,
            root_path: backend.root_path,
            remote_root: backend.remote_root,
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
            remote_root: None,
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

        let relative = root_relative_path_for_backend(path, resolved)?;
        // Match LocalFS keys against the path the adapter resolves beneath its
        // registered root; display aliases (for example mapped UNC paths) are
        // not the physical path used for directory-entry identity.
        let backend_path = resolved.root_path.join(&relative);
        let stable_id = StableId(iris_platform_integration::staging::encode_path(
            &backend_path,
        ));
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

    pub fn dnd_operation_for_paths(
        &self,
        source_paths: impl IntoIterator<Item = impl AsRef<Path>>,
        destination_dir: &Path,
        modifiers: iced::keyboard::Modifiers,
    ) -> DndOperation {
        if let Some(forced) = forced_dnd_operation(modifiers) {
            return forced;
        }
        let mut sources = source_paths.into_iter().peekable();
        if sources.peek().is_none() {
            return DndOperation::Copy;
        }
        let dst = self.resolve_backend(destination_dir);
        // A drop targets an existing directory, not a prospective filename.
        // Probe it once per selection. Follow the folder, but not dragged links.
        #[cfg(unix)]
        let device = (dst.kind == VolumeKind::Local).then(|| std::fs::metadata(destination_dir));
        let should_move = sources.all(|source| {
            let path = source.as_ref();
            let src = self.resolve_backend(path);
            #[cfg(unix)]
            if let Some(target) = &device {
                use std::os::unix::fs::MetadataExt;
                return src.backend_id == dst.backend_id
                    && target.as_ref().is_ok_and(|dir| {
                        dir.is_dir()
                            && path
                                .symlink_metadata()
                                .is_ok_and(|entry| entry.dev() == dir.dev())
                    });
            }
            self.same_backend(path, &src, destination_dir, &dst)
        });
        if should_move {
            DndOperation::Move
        } else {
            DndOperation::Copy
        }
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
        root_relative_path_for_backend(path, resolved)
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

    #[cfg(windows)]
    #[test]
    fn canonicalized_unc_paths_match_only_the_registered_smb_root() {
        let drive_root = Path::new("Z:\\");
        let share_root = Path::new("\\\\server\\share\\");
        let mapped_subfolder = MountedVolume {
            name: "Z:".into(),
            mount_path: PathBuf::from("Z:\\"),
            ejectable: true,
            kind: VolumeKind::Smb,
            remote: Some(iris_platform_integration::mount::RemoteMountInfo {
                server: "server".into(),
                remote_path: "share/folder".into(),
                username: None,
            }),
        };
        let subfolder_root = smb_remote_root(&mapped_subfolder).unwrap();
        assert_eq!(subfolder_root, PathBuf::from("\\\\server\\share\\folder\\"));
        let canonical = Path::new("\\\\?\\UNC\\SERVER\\SHARE\\folder\\child.bin");
        assert_eq!(
            root_relative_path_with_alias(canonical, drive_root, Some(share_root)).unwrap(),
            Path::new("folder\\child.bin")
        );
        assert_eq!(
            root_relative_path_with_alias(canonical, drive_root, Some(subfolder_root.as_path()))
                .unwrap(),
            Path::new("child.bin")
        );
        assert!(root_match_length(canonical, drive_root, Some(share_root)).is_some());
        assert!(root_match_length(canonical, drive_root, Some(subfolder_root.as_path())).is_some());

        for unrelated_share in [
            Path::new("\\\\?\\UNC\\other-server\\share\\folder\\child.bin"),
            Path::new("\\\\?\\UNC\\server\\other-share\\folder\\child.bin"),
        ] {
            assert!(
                root_relative_path_with_alias(unrelated_share, drive_root, Some(share_root))
                    .is_err()
            );
            assert!(root_match_length(unrelated_share, drive_root, Some(share_root)).is_none());
            assert!(root_relative_path_with_alias(
                unrelated_share,
                drive_root,
                Some(subfolder_root.as_path())
            )
            .is_err());
            assert!(
                root_match_length(unrelated_share, drive_root, Some(subfolder_root.as_path()))
                    .is_none()
            );
        }

        let sibling = Path::new("\\\\?\\UNC\\server\\share\\folderish\\file");
        assert_eq!(
            root_relative_path_with_alias(sibling, drive_root, Some(share_root)).unwrap(),
            Path::new("folderish\\file")
        );
        assert!(root_match_length(sibling, drive_root, Some(share_root)).is_some());
        assert!(
            root_relative_path_with_alias(sibling, drive_root, Some(subfolder_root.as_path()))
                .is_err()
        );
        assert!(root_match_length(sibling, drive_root, Some(subfolder_root.as_path())).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn canonicalized_drive_paths_match_only_the_same_registered_root() {
        let root = Path::new(r"Z:\");
        let canonical = Path::new(r"\\?\Z:\folder\child.bin");
        assert!(root_prefix_matches(canonical, root));
        assert_eq!(
            root_relative_path(canonical, root).unwrap(),
            Path::new(r"folder\child.bin")
        );
        let other_drive = Path::new(r"\\?\Y:\folder");
        assert!(!root_prefix_matches(other_drive, root));
        assert!(root_relative_path(other_drive, root).is_err());

        let nested_root = Path::new(r"Z:\share");
        let sibling = Path::new(r"\\?\Z:\shared\file");
        assert!(!root_prefix_matches(sibling, nested_root));
        assert!(root_relative_path(sibling, nested_root).is_err());
    }

    fn named_backend(backend_id: &str, display_name: &str) -> RegisteredBackend {
        let backend_id = BackendId(backend_id.to_owned());
        RegisteredBackend {
            root_path: virtual_root_path(&backend_id),
            remote_root: None,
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

        let operation = app_runtime().dnd_operation_for_paths(
            [&source.display_path],
            &dst_dir,
            iced::keyboard::Modifiers::default(),
        );

        assert_eq!(operation, DndOperation::Move);
    }

    #[cfg(unix)]
    #[test]
    fn drag_classifies_the_link_itself_and_requires_a_known_target_volume() {
        let (temp, _, dst) = drag_fixture();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        let operation = |target: &Path| {
            app_runtime().dnd_operation_for_paths(
                [&link],
                target,
                iced::keyboard::Modifiers::default(),
            )
        };
        assert_eq!(operation(&dst), DndOperation::Move);
        fs::remove_dir(&dst).unwrap();
        assert_eq!(operation(&dst), DndOperation::Copy);
    }

    #[test]
    fn dnd_operation_honors_copy_override_modifier() {
        let (_temp, source, dst_dir) = drag_fixture();

        #[cfg(target_os = "macos")]
        let modifiers = iced::keyboard::Modifiers::ALT;
        #[cfg(not(target_os = "macos"))]
        let modifiers = iced::keyboard::Modifiers::CTRL;

        let operation =
            app_runtime().dnd_operation_for_paths([&source.display_path], &dst_dir, modifiers);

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
            [src_path],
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
            [src_path],
            &dst_dir,
            iced::keyboard::Modifiers::ALT,
        );

        assert_eq!(operation, DndOperation::Link);
    }
}
