use super::*;
use crate::messages::{DirectoryMessage, Message, NavigationMessage, PaneMessage};
use crate::state::{AppState, PaneLoadState};
use crate::update::update;
use async_trait::async_trait;
use iced::{
    futures::{poll, StreamExt},
    Task,
};
use iris_core_domain::types::{
    capability::CapabilitySet,
    list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
    object::ObjectContext,
    operation::OperationTicket,
    progress::ByteRange,
    read_handle::ReadHandle,
    session::BackendSession,
};

#[derive(Clone, Default)]
enum RootListing {
    #[default]
    Both,
    SurvivorOnly,
    EmptySurvivor,
    Paused(Arc<tokio::sync::Notify>),
    PauseSecondPage(Arc<tokio::sync::Notify>),
    FailSecondPage,
    Renamed,
    Empty,
}

#[derive(Default)]
struct DuplicateFolders(Mutex<RootListing>);

impl DuplicateFolders {
    fn register(self: &Arc<Self>, runtime: &AppRuntime) -> PathBuf {
        self.register_as(runtime, "test-duplicate-folders")
    }

    fn register_as(self: &Arc<Self>, runtime: &AppRuntime, id: &str) -> PathBuf {
        let backend_id = BackendId(id.into());
        let root = virtual_root_path(&backend_id);
        runtime
            .registry
            .lock()
            .unwrap()
            .register(backend_id.clone(), self.clone());
        runtime
            .registered_backends
            .lock()
            .unwrap()
            .push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id,
                root_path: root.clone(),
                remote_root: None,
                kind: VolumeKind::OtherNetwork,
                display_name: "Duplicate folders test".into(),
                root_stable_id: StableId("root".into()),
            });
        root
    }
}

#[async_trait]
impl BackendAdapter for DuplicateFolders {
    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let (children, more): (&[(&str, &str)], bool) = match dir.key.stable_id.0.as_str() {
            "root" => {
                let listing = self.0.lock().unwrap().clone();
                match (listing, cursor.is_some()) {
                    (RootListing::Both, false) => (&[("a", "same")], true),
                    (RootListing::Both, true) => (&[("a", "same"), ("b", "same")], false),
                    (RootListing::SurvivorOnly | RootListing::EmptySurvivor, false) => {
                        (&[("b", "same")], false)
                    }
                    (RootListing::Paused(resume), false) => {
                        resume.notified().await;
                        (&[("a", "same")], false)
                    }
                    (RootListing::PauseSecondPage(_), false) => (&[("a", "alpha")], true),
                    (RootListing::PauseSecondPage(resume), true) => {
                        resume.notified().await;
                        (&[("b", "beta")], false)
                    }
                    (RootListing::FailSecondPage, false) => (&[("b", "same")], true),
                    (RootListing::FailSecondPage, true) => {
                        return Err(BackendError::PermissionDenied {
                            object: Box::new(dir.clone()),
                            operation: "list second page",
                        });
                    }
                    (RootListing::Renamed, false) => (&[("b", "renamed")], false),
                    (RootListing::Empty, false) => (&[], false),
                    _ => panic!("unexpected cursor: {cursor:?}"),
                }
            }
            "a" => (&[("a-child", "leaf")], false),
            "b" if matches!(*self.0.lock().unwrap(), RootListing::EmptySurvivor) => (&[], false),
            "b" => (&[("b-child", "leaf")], false),
            "a-child" => (&[("a-grandchild", "deep")], false),
            "a-grandchild" | "b-child" => (&[], false),
            id => panic!("unexpected directory ID: {id}"),
        };
        Ok(ListPage {
            entries: children
                .iter()
                .map(|&(id, name)| {
                    ListedEntry::NameOnly(EntryNameOnly {
                        object_ref: ObjectRef {
                            key: ObjectKey {
                                backend_id: dir.key.backend_id.clone(),
                                stable_id: StableId(id.into()),
                            },
                            display_path: if dir.display_path.is_empty() {
                                name.into()
                            } else {
                                format!("{}/{name}", dir.display_path)
                            },
                            parent_stable_id: Some(dir.key.stable_id.clone()),
                            context: Some(ObjectContext::new(id)),
                            local_path_is_lossy: false,
                        },
                        name: name.into(),
                        is_dir: true,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    })
                })
                .collect(),
            next_cursor: more.then(|| ListCursor("next".into())),
        })
    }

    fn object_ref_for_child(
        &self,
        parent: &ObjectRef,
        name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        if name == "absent" {
            assert_eq!(
                parent
                    .context
                    .as_ref()
                    .and_then(ObjectContext::downcast_ref),
                Some(&"b"),
            );
        }
        Ok(
            (parent.key.stable_id.0 == "b" && matches!(name, "leaf" | "absent")).then(|| {
                ObjectRef {
                    key: ObjectKey {
                        backend_id: parent.key.backend_id.clone(),
                        stable_id: StableId("b-child".into()),
                    },
                    display_path: format!("{}/{name}", parent.display_path),
                    parent_stable_id: Some(parent.key.stable_id.clone()),
                    context: None,
                    local_path_is_lossy: false,
                }
            }),
        )
    }

    fn object_ref_for_relative_path(
        &self,
        relative_path: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok(
            matches!(relative_path, "same/leaf" | "missing/leaf").then(|| ObjectRef {
                key: ObjectKey {
                    backend_id: BackendId("test-duplicate-folders".into()),
                    stable_id: StableId("a-child".into()),
                },
                display_path: relative_path.into(),
                parent_stable_id: Some(StableId("a".into())),
                context: None,
                local_path_is_lossy: false,
            }),
        )
    }

    async fn connect(&self) -> Result<BackendSession, BackendError> {
        unreachable!()
    }
    async fn stat(&self, _: &ObjectRef) -> Result<MetadataResult, BackendError> {
        unreachable!()
    }
    async fn read(&self, _: &ObjectRef, _: Option<ByteRange>) -> Result<ReadHandle, BackendError> {
        unreachable!()
    }
    async fn write_object(
        &self,
        _: &ObjectRef,
        _: Vec<u8>,
        _: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!()
    }
    async fn mkdir(&self, _: &ObjectRef, _: &str) -> Result<ObjectRef, BackendError> {
        unreachable!()
    }
    async fn copy(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!()
    }
    async fn move_object(
        &self,
        _: &ObjectRef,
        _: &ObjectRef,
        _: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        unreachable!()
    }
    async fn delete(&self, _: &ObjectRef, _: DeleteMode) -> Result<OperationTicket, BackendError> {
        unreachable!()
    }
    async fn get_metadata(
        &self,
        _: &ObjectRef,
        _: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        unreachable!()
    }
    async fn get_stable_id(&self, _: &ObjectRef) -> Result<StableId, BackendError> {
        unreachable!()
    }
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::default()
    }
}

async fn collect(task: Task<Message>) -> Vec<Message> {
    let Some(mut stream) = iced_runtime::task::into_stream(task) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            messages.push(message);
        }
    }
    messages
}

async fn dispatch(state: &mut AppState, message: Message) {
    for result in collect(update(state, message)).await {
        let resolved = matches!(
            result,
            Message::Pane(_, PaneMessage::RemotePathResolved { .. })
        );
        let next = update(state, result);
        if resolved {
            for listing in collect(next).await {
                let _ = update(state, listing);
            }
        }
    }
}

mod listings;
mod typed_paths;

#[tokio::test]
async fn duplicate_rename_preserves_sibling_binding_and_catalog() {
    use iris_catalog::repository::{CachedObject, DirectorySnapshot};
    use iris_core_domain::types::metadata::MetadataLevel;

    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let (backend_id, _) = runtime.parse_virtual_path(&root).unwrap();
    let resolved = runtime.resolve_backend(&root);
    let root_id = StableId("root".into());

    let relative_object = |stable_id: &str, relative: &str, parent: Option<&str>| ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId(stable_id.into()),
        },
        parent_stable_id: parent.map(|parent| StableId(parent.into())),
        display_path: relative.into(),
    };
    let absolute = |relative: &str| runtime.absolute_display_path(&backend_id, relative);

    // Two folders share "same"; each has a same-named child.
    for (id, relative, parent) in [
        ("a", "same", Some("root")),
        ("b", "same", Some("root")),
        ("a-child", "same/leaf", Some("a")),
        ("b-child", "same/leaf", Some("b")),
    ] {
        let object = relative_object(id, relative, parent);
        runtime.remember_remote_object(&object, relative);
        runtime
            .catalog
            .lock()
            .unwrap()
            .upsert_object(&CachedObject {
                backend_id: backend_id.0.clone(),
                stable_id: id.into(),
                display_path: absolute(relative),
                size: None,
                mtime: None,
                content_type: None,
                etag: None,
                cached_level: MetadataLevel::L1,
                last_accessed: std::time::SystemTime::now(),
            })
            .unwrap();
    }
    for dir_id in ["root", "a", "b", "a-child", "b-child"] {
        runtime
            .catalog
            .lock()
            .unwrap()
            .upsert_snapshot(&DirectorySnapshot {
                backend_id: backend_id.0.clone(),
                dir_stable_id: dir_id.into(),
                generation: 1,
                item_count: 1,
                snapshot_at: std::time::SystemTime::now(),
                is_complete: true,
            })
            .unwrap();
    }

    // Stable-ID-preserving rename of A must rebind only its exact subtree.
    let src = relative_object("a", "same", Some("root"));
    let dst = relative_object("a", "renamed", Some("root"));
    runtime.reconcile_remote_mutation(&resolved, &src, Some(&dst), true);

    {
        let known = runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&backend_id];
        assert_eq!(paths.parent("same", &StableId("b".into())), Some(&root_id));
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        assert_eq!(
            paths.parent("renamed", &StableId("a".into())),
            Some(&root_id)
        );
        assert_eq!(
            paths.parent("renamed/leaf", &StableId("a-child".into())),
            Some(&StableId("a".into()))
        );
        assert!(paths.parent("same", &StableId("a".into())).is_none());
    }
    assert!(!runtime.negative_cache_contains(
        &backend_id,
        &absolute("same"),
        crate::runtime::NegativeCacheKind::MissingPath,
    ));
    {
        let catalog = runtime.catalog.lock().unwrap();
        assert_eq!(
            catalog
                .get_object(&backend_id.0, "a")
                .unwrap()
                .unwrap()
                .display_path,
            absolute("renamed")
        );
        assert_eq!(
            catalog
                .get_object(&backend_id.0, "a-child")
                .unwrap()
                .unwrap()
                .display_path,
            absolute("renamed/leaf")
        );
        assert_eq!(
            catalog
                .get_object(&backend_id.0, "b")
                .unwrap()
                .unwrap()
                .display_path,
            absolute("same")
        );
        assert_eq!(
            catalog
                .get_object(&backend_id.0, "b-child")
                .unwrap()
                .unwrap()
                .display_path,
            absolute("same/leaf")
        );
        // Affected identities are retired without prefix-clobbering the sibling.
        assert!(catalog.get_snapshot(&backend_id.0, "a").unwrap().is_none());
        assert!(catalog
            .get_snapshot(&backend_id.0, "root")
            .unwrap()
            .is_none());
        assert!(catalog.get_snapshot(&backend_id.0, "b").unwrap().is_some());
    }

    // Path-addressed move with a changed identity retires only the old subtree,
    // then remembers the new root when its parent is proven.
    let src = relative_object("b", "same", Some("root"));
    let dst = relative_object("b-new", "renamed-b", Some("root"));
    runtime.retire_remote_source_and_remember_destination(&resolved, &src, &dst);
    {
        let known = runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&backend_id];
        assert!(paths.parent("same", &StableId("b".into())).is_none());
        assert!(paths
            .parent("same/leaf", &StableId("b-child".into()))
            .is_none());
        assert_eq!(
            paths.parent("renamed-b", &StableId("b-new".into())),
            Some(&root_id)
        );
        // Earlier rename of A is untouched.
        assert_eq!(
            paths.parent("renamed", &StableId("a".into())),
            Some(&root_id)
        );
    }
    {
        let catalog = runtime.catalog.lock().unwrap();
        assert!(catalog.get_object(&backend_id.0, "b").unwrap().is_none());
        assert!(catalog
            .get_object(&backend_id.0, "b-child")
            .unwrap()
            .is_none());
        assert_eq!(
            catalog
                .get_object(&backend_id.0, "a")
                .unwrap()
                .unwrap()
                .display_path,
            absolute("renamed")
        );
    }
}

#[tokio::test]
async fn duplicate_mutation_with_unknown_ancestry_fails_closed() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let (backend_id, _) = runtime.parse_virtual_path(&root).unwrap();
    let resolved = runtime.resolve_backend(&root);
    let root_id = StableId("root".into());

    let relative_object = |stable_id: &str, relative: &str, parent: Option<&str>| ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId(stable_id.into()),
        },
        parent_stable_id: parent.map(|parent| StableId(parent.into())),
        display_path: relative.into(),
    };
    for (id, relative, parent) in [
        ("a", "same", Some("root")),
        ("b", "same", Some("root")),
        ("a-child", "same/leaf", Some("a")),
        ("b-child", "same/leaf", Some("b")),
    ] {
        runtime.remember_remote_object(&relative_object(id, relative, parent), relative);
    }

    // Unknown source identity: no observed edge for this ID at this path.
    let unknown = relative_object("unknown", "same", Some("root"));
    let dst = relative_object("unknown", "renamed", Some("root"));
    runtime.reconcile_remote_mutation(&resolved, &unknown, Some(&dst), true);
    {
        let known = runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&backend_id];
        assert_eq!(paths.parent("same", &StableId("b".into())), Some(&root_id));
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        assert!(paths
            .parent("renamed", &StableId("unknown".into()))
            .is_none());
    }

    // Proven source with an unproven destination parent also fails closed.
    let src = relative_object("a", "same", Some("root"));
    let orphan_dst = relative_object("a", "orphan/renamed", Some("orphan"));
    runtime.reconcile_remote_mutation(&resolved, &src, Some(&orphan_dst), true);
    {
        let known = runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&backend_id];
        assert!(paths.parent("same", &StableId("a".into())).is_none());
        assert_eq!(paths.parent("same", &StableId("b".into())), Some(&root_id));
        assert_eq!(
            paths.parent("same/leaf", &StableId("b-child".into())),
            Some(&StableId("b".into()))
        );
        assert!(paths
            .parent("orphan/renamed", &StableId("a".into()))
            .is_none());
    }
}

// Two remote identities share a path; their descendants also share a path.
const MOVE_CACHE_PATHS: [(&str, &str, &str); 4] = [
    ("target", "same", "root"),
    ("target-child", "same/leaf", "target"),
    ("sibling", "same", "root"),
    ("sibling-child", "same/leaf", "sibling"),
];

fn seed_move_cache(runtime: &AppRuntime, resolved: &ResolvedBackend) -> ObjectRef {
    let backend = &resolved.backend_id;
    let objects = MOVE_CACHE_PATHS.map(|(id, relative, parent)| {
        let mut object = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend.clone(),
                stable_id: StableId(id.into()),
            },
            parent_stable_id: Some(StableId(parent.into())),
            display_path: runtime.absolute_display_path(backend, relative),
        };
        runtime.cache_list_entry_metadata(std::iter::once(
            &iris_core_domain::types::list::ListEntry::new(object.clone(), relative.into(), true),
        ));
        runtime.record_directory_snapshot(backend, &object.key.stable_id, 0, true);
        runtime.remember_negative_path(
            backend,
            &object.display_path,
            NegativeCacheKind::EmptyDirectory(object.key.stable_id.clone()),
        );
        object.display_path = relative.into();
        object
    });
    runtime.record_directory_snapshot(backend, &resolved.root_stable_id, 2, true);
    runtime.remember_negative_path(
        backend,
        &runtime.absolute_display_path(backend, "same/missing"),
        NegativeCacheKind::MissingPath,
    );
    let [target, ..] = objects;
    target
}

fn assert_move_cache(runtime: &AppRuntime, resolved: &ResolvedBackend, invalidated: bool) {
    let backend = &resolved.backend_id;
    let known = runtime.known_remote_paths.lock().unwrap();
    let catalog = runtime.catalog.lock().unwrap();
    assert_eq!(
        catalog.get_snapshot(&backend.0, "root").unwrap().is_none(),
        invalidated
    );
    for (id, relative, parent) in MOVE_CACHE_PATHS {
        let gone = invalidated && matches!(id, "target" | "target-child");
        assert_eq!(
            catalog.get_snapshot(&backend.0, id).unwrap().is_none(),
            gone,
            "snapshot {id}"
        );
        assert_eq!(
            catalog.get_object(&backend.0, id).unwrap().is_none(),
            gone,
            "object {id}"
        );
        assert_eq!(
            known[backend].parent(relative, &StableId(id.into())),
            (!gone).then_some(&StableId(parent.into())),
            "binding {id}",
        );
        assert_eq!(
            runtime.negative_cache_contains(
                backend,
                &runtime.absolute_display_path(backend, relative),
                NegativeCacheKind::EmptyDirectory(StableId(id.into())),
            ),
            !gone,
            "empty-directory cache {id}",
        );
    }
    assert_eq!(
        runtime.negative_cache_contains(
            backend,
            &runtime.absolute_display_path(backend, "same/missing"),
            NegativeCacheKind::MissingPath,
        ),
        !invalidated,
    );
}

#[test]
fn copy_delete_move_invalidates_exact_caches_on_both_backends() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let src = adapter
        .register_as(&runtime, "test-copy-delete-source")
        .join("same");
    let dst = adapter
        .register_as(&runtime, "test-copy-delete-dest")
        .join("same");
    let src_resolved = runtime.resolve_backend(&src);
    let dst_resolved = runtime.resolve_backend(&dst);
    let src_ref = seed_move_cache(&runtime, &src_resolved);
    let dst_ref = seed_move_cache(&runtime, &dst_resolved);

    runtime.reconcile_copy_delete_move(
        &src,
        &src_resolved,
        &src_ref,
        &dst,
        &dst_resolved,
        &dst_ref,
    );

    assert_move_cache(&runtime, &src_resolved, true);
    assert_move_cache(&runtime, &dst_resolved, true);
}

#[test]
fn copy_delete_move_same_key_and_path_leaves_both_siblings_cached() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let path = Arc::new(DuplicateFolders::default())
        .register(&runtime)
        .join("same");
    let resolved = runtime.resolve_backend(&path);
    let object = seed_move_cache(&runtime, &resolved);

    runtime.reconcile_copy_delete_move(&path, &resolved, &object, &path, &resolved, &object);

    assert_move_cache(&runtime, &resolved, false);
}

fn seed_snapshot(
    catalog: &mut iris_catalog::repository::CatalogRepository,
    backend_id: &str,
    directory_id: &str,
    entries: &[iris_catalog::repository::CachedDirectoryEntry],
) {
    let generation = catalog
        .begin_snapshot_generation(backend_id, directory_id)
        .unwrap();
    catalog
        .append_snapshot_entries(backend_id, directory_id, generation, entries)
        .unwrap();
    catalog
        .complete_snapshot_generation(backend_id, directory_id, generation)
        .unwrap();
}

fn cached_entry(
    stable_id: &str,
    display_path: String,
    name: &str,
    is_dir: bool,
) -> iris_catalog::repository::CachedDirectoryEntry {
    iris_catalog::repository::CachedDirectoryEntry {
        local_path_is_lossy: false,
        stable_id: stable_id.into(),
        display_path,
        name: name.into(),
        is_dir,
        is_type_known: true,
        metadata_level: iris_core_domain::types::metadata::MetadataLevel::L1,
        size: None,
        mtime: None,
        ctime: None,
        is_symlink: false,
        symlink_target: None,
        is_inaccessible: false,
    }
}

fn cold_remote_runtime(temp: &tempfile::TempDir) -> (Arc<AppRuntime>, PathBuf, BackendId) {
    use iris_catalog::repository::{CachedObject, CatalogRepository, ThumbnailEntry};
    use iris_core_domain::types::{metadata::MetadataLevel, thumbnail::ImageFormat};

    let first = AppRuntime::initialize_in(temp.path());
    let first_adapter = Arc::new(DuplicateFolders::default());
    let root = first_adapter.register(&first);
    let (backend_id, _) = first.parse_virtual_path(&root).unwrap();
    let catalog_path = temp.path().join("persisted-catalog.sqlite3");
    let thumbnail_cache_dir = first.cache_dir("thumbnail-cache").unwrap();
    std::fs::create_dir_all(&thumbnail_cache_dir).unwrap();
    *first.catalog.lock().unwrap() = CatalogRepository::open(&catalog_path).unwrap();
    {
        let now = std::time::SystemTime::now();
        let mut catalog = first.catalog.lock().unwrap();
        let paths = [
            ("a", "same"),
            ("a-child", "same/leaf"),
            ("a-grandchild", "same/leaf/deep"),
            ("a-file", "same/leaf/deep/file.txt"),
            ("b", "same"),
            ("b-child", "same/leaf"),
        ];
        let objects = paths.map(|(stable_id, relative)| CachedObject {
            backend_id: backend_id.0.clone(),
            stable_id: stable_id.into(),
            display_path: first.absolute_display_path(&backend_id, relative),
            size: None,
            mtime: None,
            content_type: None,
            etag: None,
            cached_level: MetadataLevel::L1,
            last_accessed: now,
        });
        catalog.upsert_objects(&objects).unwrap();
        let absolute = |relative: &str| first.absolute_display_path(&backend_id, relative);
        seed_snapshot(
            &mut catalog,
            &backend_id.0,
            "a",
            &[cached_entry("a-child", absolute("same/leaf"), "leaf", true)],
        );
        seed_snapshot(
            &mut catalog,
            &backend_id.0,
            "a-child",
            &[cached_entry(
                "a-grandchild",
                absolute("same/leaf/deep"),
                "deep",
                true,
            )],
        );
        seed_snapshot(
            &mut catalog,
            &backend_id.0,
            "a-grandchild",
            &[cached_entry(
                "a-file",
                absolute("same/leaf/deep/file.txt"),
                "file.txt",
                false,
            )],
        );
        seed_snapshot(
            &mut catalog,
            &backend_id.0,
            "b",
            &[cached_entry("b-child", absolute("same/leaf"), "leaf", true)],
        );
        seed_snapshot(&mut catalog, &backend_id.0, "b-child", &[]);
        for stable_id in ["a-child", "b-child"] {
            let path = thumbnail_cache_dir.join(format!("{stable_id}-thumb.jpg"));
            std::fs::write(&path, b"thumbnail").unwrap();
            catalog
                .upsert_thumbnail(&ThumbnailEntry {
                    backend_id: backend_id.0.clone(),
                    stable_id: stable_id.into(),
                    dimension: 256,
                    format: ImageFormat::Jpeg,
                    cache_file_path: path,
                    byte_size: 9,
                    generated_at: now,
                    source_size: None,
                    source_mtime: None,
                    source_etag: None,
                })
                .unwrap();
        }
    }
    drop(first);
    drop(first_adapter);

    let cold = AppRuntime::initialize_in(temp.path());
    let cold_adapter = Arc::new(DuplicateFolders::default());
    let cold_root = cold_adapter.register(&cold);
    *cold.catalog.lock().unwrap() = CatalogRepository::open(&catalog_path).unwrap();
    (cold, cold_root, backend_id)
}

async fn cold_source_a(runtime: &AppRuntime, root: &Path) -> (ResolvedBackend, ObjectRef) {
    let entries = runtime
        .read_directory_entries(
            root.to_string_lossy().as_ref(),
            true,
            None,
            &runtime.backend_error_guidance(),
        )
        .await
        .unwrap();
    let resolved = runtime.resolve_backend(root);
    let selected = entries
        .iter()
        .find(|entry| entry.object_ref.key.stable_id == StableId("a".into()))
        .unwrap();
    let source = runtime
        .source_object_ref(&selected.object_ref, &resolved)
        .unwrap();
    (resolved, source)
}

#[tokio::test]
async fn cold_remote_rename_reconciles_only_persisted_subtree() {
    let temp = tempfile::tempdir().unwrap();
    let (runtime, root, backend_id) = cold_remote_runtime(&temp);
    let (resolved, source) = cold_source_a(&runtime, &root).await;
    let destination = ObjectRef {
        display_path: "renamed".into(),
        ..source.clone()
    };
    runtime.reconcile_remote_mutation(&resolved, &source, Some(&destination), true);

    let catalog = runtime.catalog.lock().unwrap();
    assert_eq!(
        catalog
            .get_object(&backend_id.0, "a-child")
            .unwrap()
            .unwrap()
            .display_path,
        runtime.absolute_display_path(&backend_id, "renamed/leaf")
    );
    assert_eq!(
        catalog
            .get_object(&backend_id.0, "a-grandchild")
            .unwrap()
            .unwrap()
            .display_path,
        runtime.absolute_display_path(&backend_id, "renamed/leaf/deep")
    );
    assert_eq!(
        catalog
            .get_object(&backend_id.0, "a-file")
            .unwrap()
            .unwrap()
            .display_path,
        runtime.absolute_display_path(&backend_id, "renamed/leaf/deep/file.txt")
    );
    assert_eq!(
        catalog
            .get_object(&backend_id.0, "b-child")
            .unwrap()
            .unwrap()
            .display_path,
        runtime.absolute_display_path(&backend_id, "same/leaf")
    );
    for id in ["root", "a", "a-child", "a-grandchild"] {
        assert!(
            catalog.get_snapshot(&backend_id.0, id).unwrap().is_none(),
            "{id}"
        );
    }
    assert!(catalog.get_snapshot(&backend_id.0, "b").unwrap().is_some());
    assert!(catalog
        .get_snapshot(&backend_id.0, "b-child")
        .unwrap()
        .is_some());
    assert!(catalog
        .get_thumbnail(&backend_id.0, "a-child", 256)
        .unwrap()
        .is_some());
    assert!(catalog
        .get_thumbnail(&backend_id.0, "b-child", 256)
        .unwrap()
        .is_some());
    drop(catalog);
}

#[tokio::test]
async fn cold_remote_delete_retires_only_persisted_subtree() {
    let temp = tempfile::tempdir().unwrap();
    let (runtime, root, backend_id) = cold_remote_runtime(&temp);
    let (resolved, source) = cold_source_a(&runtime, &root).await;
    runtime.reconcile_remote_deletion(&resolved, &source);

    let catalog = runtime.catalog.lock().unwrap();
    for id in ["a", "a-child", "a-grandchild", "a-file"] {
        assert!(
            catalog.get_object(&backend_id.0, id).unwrap().is_none(),
            "{id}"
        );
        assert!(
            catalog.get_snapshot(&backend_id.0, id).unwrap().is_none(),
            "{id}"
        );
    }
    assert!(catalog.get_object(&backend_id.0, "b").unwrap().is_some());
    assert!(catalog
        .get_object(&backend_id.0, "b-child")
        .unwrap()
        .is_some());
    assert!(catalog.get_snapshot(&backend_id.0, "b").unwrap().is_some());
    assert!(catalog
        .get_snapshot(&backend_id.0, "b-child")
        .unwrap()
        .is_some());
    assert!(catalog
        .get_thumbnail(&backend_id.0, "a-child", 256)
        .unwrap()
        .is_none());
    assert!(catalog
        .get_thumbnail(&backend_id.0, "b-child", 256)
        .unwrap()
        .is_some());
    let thumbnail_cache_dir = runtime.cache_dir("thumbnail-cache").unwrap();
    assert!(!thumbnail_cache_dir.join("a-child-thumb.jpg").exists());
    assert!(thumbnail_cache_dir.join("b-child-thumb.jpg").exists());
}
