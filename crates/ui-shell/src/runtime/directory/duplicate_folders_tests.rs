use super::*;
use crate::messages::{DirectoryMessage, Message, NavigationMessage, PaneMessage};
use crate::state::{AppState, PaneLoadState};
use crate::update::update;
use async_trait::async_trait;
use iced::{futures::StreamExt, Task};
use iris_core_domain::types::{
    capability::CapabilitySet,
    list::{EntryNameOnly, ListCursor, ListPage, ListedEntry},
    operation::OperationTicket,
    progress::ByteRange,
    read_handle::ReadHandle,
    session::BackendSession,
};

#[derive(Clone, Copy, Default)]
enum RootListing {
    #[default]
    Both,
    SurvivorOnly,
    FailSecondPage,
    Renamed,
}

#[derive(Default)]
struct DuplicateFolders(Mutex<RootListing>);

impl DuplicateFolders {
    fn register(self: &Arc<Self>, runtime: &AppRuntime) -> PathBuf {
        let backend_id = BackendId("test-duplicate-folders".into());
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
                backend_id,
                root_path: root.clone(),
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
            "root" => match (*self.0.lock().unwrap(), cursor.is_some()) {
                (RootListing::Both, false) => (&[("a", "same")], true),
                (RootListing::Both, true) | (RootListing::SurvivorOnly, false) => {
                    (&[("b", "same")], false)
                }
                (RootListing::FailSecondPage, false) => (&[("b", "same")], true),
                (RootListing::FailSecondPage, true) => {
                    return Err(BackendError::PermissionDenied {
                        object: dir.clone(),
                        operation: "list second page",
                    });
                }
                (RootListing::Renamed, false) => (&[("b", "renamed")], false),
                _ => panic!("unexpected cursor: {cursor:?}"),
            },
            "a" => (&[("a-child", "left")], false),
            "b" => (&[("b-child", "right")], false),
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
                            local_path_is_lossy: false,
                        },
                        name: name.into(),
                        is_dir: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    })
                })
                .collect(),
            next_cursor: more.then(|| ListCursor("next".into())),
        })
    }

    fn object_ref_for_relative_path(
        &self,
        relative_path: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok((relative_path == "same/left").then(|| ObjectRef {
            key: ObjectKey {
                backend_id: BackendId("test-duplicate-folders".into()),
                stable_id: StableId("a-child".into()),
            },
            display_path: relative_path.into(),
            parent_stable_id: Some(StableId("a".into())),
            local_path_is_lossy: false,
        }))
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
    let mut stream = iced_runtime::task::into_stream(task).expect("directory task");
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
        let _ = update(state, result);
    }
}

#[tokio::test]
async fn duplicate_folder_navigation_preserves_object_identity() {
    // Only a synthetic adapter in memory: no cloud accounts, credentials or remote requests.
    let runtime = app_runtime();
    let root = Arc::new(DuplicateFolders::default()).register(runtime);
    let (backend_id, _) = runtime.parse_virtual_path(&root).unwrap();

    for pane in 0..2 {
        let mut state = AppState::default();
        state.active_pane = pane;
        let msg = |message| Message::Pane(pane, message);
        let assert_listing = |state: &AppState, id: &str, name: &str| {
            let DirectoryTarget::Object(dir) = state.pane(pane).directory_target() else {
                panic!("expected exact directory")
            };
            assert_eq!(dir.key.stable_id.0, id);
            assert_eq!(state.pane(pane).load_state, PaneLoadState::Loaded);
            assert_eq!(state.pane(pane).entries.len(), 1);
            assert_eq!(state.pane(pane).entries[0].name, name);
        };
        let folder_index = |state: &AppState, id: &str| {
            state
                .pane(pane)
                .entry_index_by_object_key(&ObjectKey {
                    backend_id: backend_id.clone(),
                    stable_id: StableId(id.into()),
                })
                .expect("listed folder")
        };
        dispatch(
            &mut state,
            msg(PaneMessage::NavigateToPath(
                root.to_string_lossy().into_owned(),
            )),
        )
        .await;
        let a = folder_index(&state, "a");
        let b = folder_index(&state, "b");
        let path = state
            .pane(pane)
            .entry(a)
            .unwrap()
            .object_ref
            .display_path
            .clone();
        assert_eq!(
            path,
            state.pane(pane).entry(b).unwrap().object_ref.display_path
        );
        assert!(runtime
            .read_directory_entries(&path, true, None, &runtime.backend_error_guidance())
            .await
            .unwrap_err()
            .contains("Ambiguous remote path"));
        let _ = update(&mut state, msg(PaneMessage::NavigateToPath(path.clone())));
        assert!(state
            .pane(pane)
            .load_state
            .error_message()
            .unwrap()
            .contains("Ambiguous remote path"));
        let _ = update(&mut state, Message::Refresh);
        assert!(state
            .pane(pane)
            .load_state
            .error_message()
            .unwrap()
            .contains("Ambiguous remote path"));
        dispatch(&mut state, NavigationMessage::Back.into()).await;

        let a = folder_index(&state, "a");
        let open_a = if pane == 0 {
            let pane = state.pane_mut(pane);
            // Simulate the second click without depending on the test runner's timing.
            pane.last_click_index = Some(a);
            pane.last_click_at = Some(std::time::Instant::now() + StdDuration::from_secs(60));
            PaneMessage::SelectItem(a)
        } else {
            state.pane_mut(pane).focused_index = Some(a);
            PaneMessage::ActivateFocused // keyboard
        };
        let a_results = collect(update(&mut state, msg(open_a))).await;
        let a_target = state.pane(pane).directory_target();
        for result in a_results.iter().cloned() {
            let _ = update(&mut state, result);
        }
        assert_listing(&state, "a", "left");
        dispatch(&mut state, NavigationMessage::Up.into()).await;
        let b = folder_index(&state, "b");
        let b_task = update(&mut state, msg(PaneMessage::NavigateTo(b)));
        assert_eq!(state.pane(pane).current_path, path);
        assert_ne!(state.pane(pane).directory_target(), a_target);
        for stale in a_results {
            let _ = update(&mut state, stale);
        }
        let error = "stale failure".into();
        let stale_failure = if pane == 0 {
            DirectoryMessage::LoadFailed {
                target: a_target,
                error,
            }
            .into()
        } else {
            msg(PaneMessage::DirectoryLoadFailed {
                target: a_target,
                error,
            })
        };
        let _ = update(&mut state, stale_failure);
        assert!(state.pane(pane).entries.is_empty());
        assert_eq!(state.pane(pane).load_state, PaneLoadState::LoadingInitial);
        for result in collect(b_task).await {
            let _ = update(&mut state, result);
        }
        assert_listing(&state, "b", "right");

        for direction in [NavigationMessage::Back, NavigationMessage::Back] {
            dispatch(&mut state, direction.into()).await;
        }
        assert_listing(&state, "a", "left");
        for direction in [NavigationMessage::Forward, NavigationMessage::Forward] {
            dispatch(&mut state, direction.into()).await;
        }
        assert_listing(&state, "b", "right");

        // Even path lookup of the unambiguous child must retain its actual parent,
        // rather than trying to resolve the duplicate folder's path during Up.
        let child_path = state.pane(pane).entries[0].object_ref.display_path.clone();
        dispatch(&mut state, msg(PaneMessage::NavigateToPath(child_path))).await;
        dispatch(&mut state, NavigationMessage::Up.into()).await;
        assert_listing(&state, "b", "right");
        dispatch(&mut state, msg(PaneMessage::NavigateTo(0))).await;
        dispatch(&mut state, msg(PaneMessage::NavigateToBreadcrumb(1))).await;
        assert_listing(&state, "b", "right");
    }
    runtime.unregister_mount(&root);
    runtime
        .known_remote_paths
        .lock()
        .unwrap()
        .remove(&backend_id);
}

#[tokio::test]
async fn complete_refresh_retires_deleted_and_renamed_folder_paths() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let root = root.to_str().unwrap();
    let guidance = runtime.backend_error_guidance();
    let folders = runtime
        .read_directory_entries(root, true, None, &guidance)
        .await
        .unwrap();
    let [a, b] = folders.as_slice() else {
        panic!("expected two folders")
    };
    let a_children = runtime
        .read_directory_object(&a.object_ref, true, None, &guidance)
        .await
        .unwrap();
    let left = &a_children[0].object_ref;
    let descendants = runtime
        .read_directory_object(left, true, None, &guidance)
        .await
        .unwrap();
    let deep = &descendants[0].object_ref;
    let b_children = runtime
        .read_directory_object(&b.object_ref, true, None, &guidance)
        .await
        .unwrap();
    let right = &b_children[0].object_ref;
    let route = |object: &ObjectRef| {
        runtime
            .remote_directory_target(&object.display_path)
            .unwrap()
            .key
    };
    assert!(runtime
        .remote_directory_target(&a.object_ref.display_path)
        .unwrap_err()
        .contains("Ambiguous remote path"));
    assert_eq!(route(deep), deep.key);

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    runtime
        .read_directory_entries(root, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(route(&b.object_ref), b.object_ref.key);
    assert_eq!(route(right), right.key);
    for stale in [left, deep] {
        let (_, relative) = runtime
            .parse_virtual_display_path(&stale.display_path)
            .unwrap();
        assert!(
            runtime.known_remote_paths.lock().unwrap()[&stale.key.backend_id]
                .parent(&relative, &stale.key.stable_id)
                .is_none()
        );
        // A delayed cached observation or a stale path-addressed adapter must not route
        // the child through a different same-name parent.
        let assert_not_routed_through_stale_parent =
            || match runtime.remote_directory_target(&stale.display_path) {
                Err(error) => assert!(error.contains("parent identity")),
                Ok(object) => assert!(object.key.stable_id.0.starts_with("pending:")),
            };
        assert_not_routed_through_stale_parent();
        runtime.remember_remote_object(stale, &relative);
        assert_not_routed_through_stale_parent();
        assert!(runtime
            .stable_id_for_path(Path::new(&stale.display_path))
            .0
            .starts_with("pending:"));
    }

    *adapter.0.lock().unwrap() = RootListing::Renamed;
    let renamed = runtime
        .read_directory_entries(root, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(route(&renamed[0].object_ref), b.object_ref.key);
    assert!(route(&b.object_ref).stable_id.0.starts_with("pending:"));
    let (_, relative) = runtime
        .parse_virtual_display_path(&right.display_path)
        .unwrap();
    assert!(
        runtime.known_remote_paths.lock().unwrap()[&right.key.backend_id]
            .parent(&relative, &right.key.stable_id)
            .is_none()
    );
}

#[tokio::test]
async fn limited_and_failed_refreshes_keep_cached_folder_ids() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let root = root.to_str().unwrap();
    let guidance = runtime.backend_error_guidance();
    let folders = runtime
        .read_directory_entries(root, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(folders.len(), 2);
    let same = &folders[0].object_ref.display_path;
    for (listing, limit) in [
        (RootListing::FailSecondPage, Some(1)), // returns before the next page
        (RootListing::SurvivorOnly, Some(2)),   // reaches EOF with a limit still set
        (RootListing::FailSecondPage, None),    // fails after the first page succeeded
    ] {
        *adapter.0.lock().unwrap() = listing;
        let result = runtime
            .read_directory_entries(root, true, limit, &guidance)
            .await;
        if limit.is_some() {
            assert_eq!(result.unwrap()[0].object_ref.key, folders[1].object_ref.key);
        } else {
            assert!(result.is_err());
        }
        assert!(runtime
            .remote_directory_target(same)
            .unwrap_err()
            .contains("Ambiguous remote path"));
    }
}
