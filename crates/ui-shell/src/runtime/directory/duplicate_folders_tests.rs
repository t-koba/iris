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
                    (RootListing::Both, true)
                    | (RootListing::SurvivorOnly | RootListing::EmptySurvivor, false) => {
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

#[tokio::test]
async fn typed_deep_link_loads_an_unvisited_folder_in_the_originating_pane() {
    let runtime = app_runtime();
    let root = Arc::new(DuplicateFolders(Mutex::new(RootListing::SurvivorOnly)))
        .register_as(runtime, "test-typed-deep-link");
    let (backend_id, _) = runtime.parse_virtual_path(&root).unwrap();
    let path = root.join("same/leaf").to_string_lossy().into_owned();
    let typed = DirectoryTarget::Path(path.clone());
    let mut state = AppState::default();
    let other = state.pane(0).directory_target();

    let load = update(
        &mut state,
        Message::Pane(1, PaneMessage::NavigateToPath(path)),
    );
    assert_eq!(state.pane(1).directory_target(), typed);
    assert_eq!(state.pane(1).load_state, PaneLoadState::LoadingInitial);
    let is_resolution = |message: &Message| {
        matches!(
            message,
            Message::Pane(1, PaneMessage::RemotePathResolved { .. })
        )
    };
    let resolved = collect(load).await.into_iter().find(is_resolution).unwrap();

    // A result for the previous tab must not bind the same typed path in a new tab.
    state.open_tab(1);
    let retry = update(&mut state, Message::Pane(1, PaneMessage::RetryDirectory));
    let _ = update(&mut state, resolved);
    assert_eq!(state.pane(1).directory_target(), typed);
    assert_eq!(state.pane(1).navigation_history, [typed]);

    let resolved = collect(retry)
        .await
        .into_iter()
        .find(is_resolution)
        .unwrap();
    let listing = update(&mut state, resolved);
    let target = state.pane(1).directory_target();
    let DirectoryTarget::Object(dir) = &target else {
        panic!("expected exact directory")
    };
    assert_eq!(dir.key.backend_id, backend_id);
    assert_eq!(dir.key.stable_id.0, "b-child");
    assert_eq!(dir.parent_stable_id, Some(StableId("b".into())));
    assert_eq!(state.pane(1).navigation_history, [target]);
    for result in collect(listing).await {
        let _ = update(&mut state, result);
    }
    assert_eq!(state.pane(1).load_state, PaneLoadState::Loaded);
    assert_eq!(state.pane(0).directory_target(), other);
}

#[tokio::test]
async fn reset_ignores_an_in_flight_typed_path_resolution() {
    let runtime = app_runtime();
    let root = Arc::new(DuplicateFolders(Mutex::new(RootListing::SurvivorOnly)))
        .register_as(runtime, "test-typed-reset");
    let path = root.join("same/leaf").to_string_lossy().into_owned();
    let target = DirectoryTarget::Path(path.clone());
    let mut state = AppState::default();

    let task = update(
        &mut state,
        Message::Pane(1, PaneMessage::NavigateToPath(path)),
    );
    let resolved = collect(task)
        .await
        .into_iter()
        .find(|message| {
            matches!(
                message,
                Message::Pane(1, PaneMessage::RemotePathResolved { .. })
            )
        })
        .unwrap();
    crate::update::helpers::reset_pane_directory_state(&mut state, 1);
    let _ = update(&mut state, resolved);

    assert_eq!(state.pane(1).directory_target(), target);
    assert_eq!(state.pane(1).load_state, PaneLoadState::Idle);
    assert!(state.pane(1).remote_path_request.is_none());
}

#[tokio::test]
async fn typed_deep_link_rejects_ambiguous_missing_and_failed_listings() {
    for (listing, relative, expected) in [
        (
            RootListing::Both,
            "same/leaf",
            Some("Ambiguous remote path: same. Select the intended item from its listing."),
        ),
        (
            RootListing::SurvivorOnly,
            "same/absent",
            Some("Remote path not found: same/absent"),
        ),
        (RootListing::FailSecondPage, "same/leaf", None),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let root = Arc::new(DuplicateFolders(Mutex::new(listing))).register(&runtime);
        let path = root.join(relative);
        let guidance = runtime.backend_error_guidance();
        let error = runtime
            .resolve_typed_remote_directory(path.to_str().unwrap(), &guidance)
            .await
            .unwrap_err();
        assert_eq!(error, expected.unwrap_or(&guidance.permission));
    }
}

#[tokio::test]
async fn typed_retry_finds_a_child_added_to_an_empty_parent() {
    let runtime = app_runtime();
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::EmptySurvivor)));
    let root = adapter.register_as(runtime, "test-typed-retry-empty-parent");
    let path = root.join("same/leaf").to_string_lossy().into_owned();
    let mut state = AppState::default();

    dispatch(
        &mut state,
        Message::Pane(1, PaneMessage::NavigateToPath(path.clone())),
    )
    .await;
    assert_eq!(
        state.pane(1).directory_target(),
        DirectoryTarget::Path(path)
    );
    assert_eq!(
        state.pane(1).load_state,
        PaneLoadState::Failed {
            message: "Remote path not found: same/leaf".into(),
        }
    );

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    dispatch(&mut state, Message::Pane(1, PaneMessage::RetryDirectory)).await;
    let DirectoryTarget::Object(dir) = state.pane(1).directory_target() else {
        panic!("retry did not resolve the exact directory");
    };
    assert_eq!(dir.key.stable_id.0, "b-child");
    assert_eq!(state.pane(1).load_state, PaneLoadState::Loaded);
}

#[tokio::test]
async fn typed_retry_finds_a_child_added_to_an_empty_root() {
    let runtime = app_runtime();
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::Empty)));
    let root = adapter.register_as(runtime, "test-typed-retry-empty-root");
    let path = root.join("same/leaf").to_string_lossy().into_owned();
    let mut state = AppState::default();

    dispatch(
        &mut state,
        Message::Pane(1, PaneMessage::NavigateToPath(path.clone())),
    )
    .await;
    assert!(state.pane(1).load_state.error_message().is_some());

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    dispatch(&mut state, Message::Pane(1, PaneMessage::RetryDirectory)).await;
    let DirectoryTarget::Object(dir) = state.pane(1).directory_target() else {
        panic!("retry did not resolve the exact directory");
    };
    assert_eq!(dir.key.stable_id.0, "b-child");
    assert_eq!(state.pane(1).load_state, PaneLoadState::Loaded);
}

#[tokio::test]
async fn typed_resolution_rejects_a_cached_name_that_becomes_ambiguous_or_renamed() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let path = root.join("same/leaf");
    let guidance = runtime.backend_error_guidance();
    let resolve = || runtime.resolve_typed_remote_directory(path.to_str().unwrap(), &guidance);

    for (listing, error) in [
        (
            RootListing::Both,
            "Ambiguous remote path: same. Select the intended item from its listing.",
        ),
        (RootListing::Renamed, "Remote path not found: same"),
    ] {
        *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
        assert_eq!(resolve().await.unwrap().key.stable_id.0, "b-child");

        *adapter.0.lock().unwrap() = listing;
        assert_eq!(resolve().await.unwrap_err(), error);
    }
}

#[tokio::test]
async fn typed_deep_link_rejects_a_fetch_that_did_not_publish_completeness() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let resume = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::Paused(
        resume.clone(),
    ))));
    let root = adapter.register(&runtime);
    let path = root.join("same/leaf");
    let guidance = runtime.backend_error_guidance();
    let mut walk =
        Box::pin(runtime.resolve_typed_remote_directory(path.to_str().unwrap(), &guidance));
    assert!(poll!(&mut walk).is_pending());

    *adapter.0.lock().unwrap() = RootListing::Both;
    runtime
        .read_directory_entries(root.to_str().unwrap(), true, Some(1), &guidance)
        .await
        .unwrap();
    resume.notify_one();
    assert!(walk
        .await
        .unwrap_err()
        .contains("Incomplete remote listing for the backend root"));
}

#[tokio::test]
async fn explicit_remote_refresh_revalidates_a_recent_complete_snapshot() {
    let runtime = app_runtime();
    for (suffix, initial_listing, initial_count) in [
        ("nonempty", RootListing::Both, 2),
        ("empty", RootListing::Empty, 0),
    ] {
        let adapter = Arc::new(DuplicateFolders(Mutex::new(initial_listing)));
        let root = adapter.register_as(runtime, &format!("test-refresh-{suffix}"));
        let target = runtime
            .remote_directory_target(root.to_str().unwrap())
            .unwrap();
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .set_directory_target(DirectoryTarget::Object(Arc::new(target.clone())));

        let initial = crate::update::helpers::load_current_directory(&mut state, 0);
        for message in collect(initial).await {
            let _ = update(&mut state, message);
        }
        assert_eq!(state.pane(0).entries.len(), initial_count);
        assert!(runtime.has_recent_complete_directory_snapshot_for_object(&target));

        if initial_count != 0 {
            let b_index = state
                .pane(0)
                .entry_index_by_object_key(&ObjectKey {
                    backend_id: target.key.backend_id.clone(),
                    stable_id: StableId("b".into()),
                })
                .unwrap();
            state.pane_mut(0).select_single(b_index);
        }
        *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
        let refresh = crate::update::helpers::refresh_directory_task(&mut state, 0);
        for message in collect(refresh).await {
            let _ = update(&mut state, message);
        }

        assert_eq!(state.pane(0).entries.len(), 1);
        assert_eq!(state.pane(0).entries[0].object_ref.key.stable_id.0, "b");
        assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
        if initial_count != 0 {
            assert_eq!(
                state
                    .pane(0)
                    .selected_indices
                    .iter()
                    .map(|index| state
                        .pane(0)
                        .entry_object_key(*index)
                        .unwrap()
                        .stable_id
                        .0
                        .as_str())
                    .collect::<Vec<_>>(),
                vec!["b"]
            );
        }
    }
}

#[tokio::test]
async fn remote_directory_first_page_is_visible_before_later_pages_finish() {
    let runtime = app_runtime();
    let resume = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::PauseSecondPage(
        resume.clone(),
    ))));
    let root = adapter.register_as(runtime, "test-progressive-remote-listing");
    let target = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .set_directory_target(DirectoryTarget::Object(Arc::new(target)));

    let task = crate::update::helpers::load_current_directory(&mut state, 0);
    let mut stream = iced_runtime::task::into_stream(task).unwrap();
    let Some(iced_runtime::Action::Output(first)) = stream.next().await else {
        panic!("first remote page was not delivered");
    };
    let _ = update(&mut state, first);
    assert_eq!(state.pane(0).entries.len(), 1);
    assert_eq!(state.pane(0).entries[0].name, "alpha");
    assert_eq!(state.pane(0).load_state, PaneLoadState::LoadingMore);

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), stream.next())
            .await
            .is_err()
    );

    resume.notify_one();
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            let _ = update(&mut state, message);
        }
    }
    assert_eq!(
        state
            .pane(0)
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
}

#[tokio::test]
async fn failed_remote_directory_page_keeps_partial_results_without_completing_snapshot() {
    let runtime = app_runtime();
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::FailSecondPage)));
    let root = adapter.register_as(runtime, "test-progressive-remote-failure");
    let target = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let mut state = AppState::default();
    state
        .pane_mut(0)
        .set_directory_target(DirectoryTarget::Object(Arc::new(target.clone())));

    let task = crate::update::helpers::load_current_directory(&mut state, 0);
    for message in collect(task).await {
        let _ = update(&mut state, message);
    }

    assert_eq!(state.pane(0).entries.len(), 1);
    assert_eq!(state.pane(0).entries[0].name, "same");
    assert!(matches!(
        state.pane(0).load_state,
        PaneLoadState::PartialFailure { .. }
    ));
    assert!(!runtime.has_recent_complete_directory_snapshot_for_object(&target));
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
        dispatch(&mut state, msg(PaneMessage::NavigateToPath(path.clone()))).await;
        assert!(state
            .pane(pane)
            .load_state
            .error_message()
            .unwrap()
            .contains("Ambiguous remote path"));
        dispatch(&mut state, Message::Refresh).await;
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
        assert_listing(&state, "a", "leaf");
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
                request: Arc::new(()),
                error,
                preserve_entries: false,
            })
        };
        let _ = update(&mut state, stale_failure);
        assert!(state.pane(pane).entries.is_empty());
        assert_eq!(state.pane(pane).load_state, PaneLoadState::LoadingInitial);
        for result in collect(b_task).await {
            let _ = update(&mut state, result);
        }
        assert_listing(&state, "b", "leaf");

        for direction in [NavigationMessage::Back, NavigationMessage::Back] {
            dispatch(&mut state, direction.into()).await;
        }
        assert_listing(&state, "a", "leaf");
        for direction in [NavigationMessage::Forward, NavigationMessage::Forward] {
            dispatch(&mut state, direction.into()).await;
        }
        assert_listing(&state, "b", "leaf");

        // The leaf's explicit ObjectKey must take Up back to its exact same-name parent.
        dispatch(&mut state, msg(PaneMessage::NavigateTo(0))).await;
        let DirectoryTarget::Object(leaf) = state.pane(pane).directory_target() else {
            panic!("expected exact leaf")
        };
        assert_eq!(leaf.key.stable_id.0, "b-child");
        dispatch(&mut state, NavigationMessage::Up.into()).await;
        assert_listing(&state, "b", "leaf");
        dispatch(&mut state, msg(PaneMessage::NavigateTo(0))).await;
        dispatch(&mut state, msg(PaneMessage::NavigateToBreadcrumb(1))).await;
        assert_listing(&state, "b", "leaf");
    }
    runtime.unregister_mount(&root);
    runtime
        .known_remote_paths
        .lock()
        .unwrap()
        .remove(&backend_id);
}

fn listing_active(runtime: &AppRuntime, dir: &ObjectRef) -> bool {
    runtime
        .known_remote_paths
        .lock()
        .unwrap()
        .get(&dir.key.backend_id)
        .is_some_and(|paths| paths.has_listing_token(&dir.key.stable_id))
}

#[tokio::test]
async fn typed_leaf_requires_complete_unique_ancestors() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders::default());
    let root = adapter.register(&runtime);
    let guidance = runtime.backend_error_guidance();
    let list_root =
        |limit| runtime.read_directory_entries(root.to_str().unwrap(), true, limit, &guidance);
    let dir = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let leaf_path = root.join("same/leaf");
    let route_leaf = || runtime.remote_directory_target(leaf_path.to_str().unwrap());
    let assert_incomplete_root = || {
        assert!(!listing_active(&runtime, &dir));
        assert!(route_leaf()
            .unwrap_err()
            .contains("Incomplete remote listing for the backend root"));
    };

    let first_page = list_root(Some(1)).await.unwrap();
    assert_eq!(first_page.len(), 1);
    let children = runtime
        .read_directory_object(&first_page[0].object_ref, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(children[0].name, "leaf");
    assert_incomplete_root();

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    assert_eq!(list_root(Some(2)).await.unwrap().len(), 1); // limited, even at EOF
    assert_incomplete_root();
    *adapter.0.lock().unwrap() = RootListing::FailSecondPage;
    assert!(list_root(None).await.is_err());
    assert_incomplete_root();

    *adapter.0.lock().unwrap() = RootListing::Both;
    assert_eq!(list_root(None).await.unwrap().len(), 2);
    // Only a's leaf is cached; a complete root listing proves that 'same' is ambiguous.
    assert!(route_leaf()
        .unwrap_err()
        .contains("Ambiguous remote path: same"));

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    let survivor = list_root(None).await.unwrap();
    assert!(route_leaf()
        .unwrap_err()
        .contains("Incomplete remote listing for same"));
    assert!(runtime
        .remote_directory_target(root.join("missing/leaf").to_str().unwrap())
        .unwrap_err()
        .contains("Remote path ancestor not found: missing"));
    let children = runtime
        .read_directory_object(&survivor[0].object_ref, true, None, &guidance)
        .await
        .unwrap();
    let leaf = route_leaf().unwrap();
    assert_eq!(leaf.key, children[0].object_ref.key);
    assert_eq!(
        leaf.context.as_ref().and_then(ObjectContext::downcast_ref),
        Some(&"b-child"),
    );
    let absent = runtime
        .remote_directory_target(root.join("same/absent").to_str().unwrap())
        .unwrap();
    // The adapter observed the listed parent's context but didn't attach one to this child.
    assert_eq!(
        absent.parent_stable_id.as_ref(),
        Some(&survivor[0].object_ref.key.stable_id)
    );
    assert!(absent.context.is_none());
}

#[tokio::test]
async fn superseded_listing_cannot_prune_newer_identities() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let resume = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::Paused(
        resume.clone(),
    ))));
    let root = adapter.register(&runtime);
    let dir = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let guidance = runtime.backend_error_guidance();
    let list = || runtime.read_directory_object(&dir, true, None, &guidance);
    let mut older = Box::pin(list());
    assert!(poll!(&mut older).is_pending());

    *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
    let newer = list().await.unwrap();
    assert!(!listing_active(&runtime, &dir));
    let survivor = &newer[0].object_ref;
    assert_eq!(survivor.key.stable_id.0, "b");
    assert_eq!(
        runtime
            .remote_directory_target(&survivor.display_path)
            .unwrap()
            .key,
        survivor.key
    );

    resume.notify_one();
    let older = older.await.unwrap();
    assert_eq!(older[0].object_ref.key.stable_id.0, "a");
    let known = runtime.known_remote_paths.lock().unwrap();
    let paths = &known[&dir.key.backend_id];
    assert_eq!(
        paths.parent("same", &survivor.key.stable_id),
        Some(&dir.key.stable_id)
    );
    assert!(!paths.has_listing_token(&dir.key.stable_id));
    drop(known);
    // A's late observation added another candidate. Typed lookup must fail closed.
    assert!(runtime
        .remote_directory_target(&survivor.display_path)
        .unwrap_err()
        .contains("Incomplete remote listing for the backend root"));
}

#[tokio::test]
async fn cancelled_listing_releases_only_its_own_token() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::SurvivorOnly)));
    let root = adapter.register(&runtime);
    let dir = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let guidance = runtime.backend_error_guidance();
    let list = || runtime.read_directory_object(&dir, true, None, &guidance);
    let survivor = list().await.unwrap().remove(0).object_ref;
    assert_eq!(
        runtime
            .remote_directory_target(&survivor.display_path)
            .unwrap()
            .key,
        survivor.key
    );

    *adapter.0.lock().unwrap() = RootListing::Paused(Arc::new(tokio::sync::Notify::new()));
    let mut older = Box::pin(list());
    assert!(poll!(&mut older).is_pending());
    let mut newer = Box::pin(list());
    assert!(poll!(&mut newer).is_pending());
    drop(older);
    assert!(listing_active(&runtime, &dir));
    drop(newer);
    assert!(!listing_active(&runtime, &dir));
    assert!(runtime
        .remote_directory_target(&survivor.display_path)
        .unwrap_err()
        .contains("Incomplete remote listing for the backend root"));
}

#[tokio::test]
async fn empty_listing_requires_unbounded_eof() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let adapter = Arc::new(DuplicateFolders(Mutex::new(RootListing::Empty)));
    let root = adapter.register(&runtime);
    let guidance = runtime.backend_error_guidance();
    let dir = runtime
        .remote_directory_target(root.to_str().unwrap())
        .unwrap();
    let complete = || {
        runtime
            .known_remote_paths
            .lock()
            .unwrap()
            .get(&dir.key.backend_id)
            .is_some_and(|paths| paths.is_complete(&dir.key.stable_id))
    };
    for limit in [Some(1), None] {
        assert!(runtime
            .read_directory_object(&dir, true, limit, &guidance)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(complete(), limit.is_none());
    }

    // A new edge from a limited listing invalidates the previously complete sibling set.
    *adapter.0.lock().unwrap() = RootListing::Both;
    runtime.clear_negative_path(&dir.key.backend_id, &dir.display_path);
    assert_eq!(
        runtime
            .read_directory_object(&dir, true, Some(1), &guidance)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(!complete());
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
    assert!(runtime
        .remote_directory_target(&deep.display_path)
        .unwrap_err()
        .contains("Ambiguous remote path"));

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
    }
    // A delayed observation beneath the retired branch cannot select it over the survivor.
    let (_, relative) = runtime
        .parse_virtual_display_path(&left.display_path)
        .unwrap();
    runtime.remember_remote_object(left, &relative);
    assert_eq!(route(left), right.key);

    *adapter.0.lock().unwrap() = RootListing::Renamed;
    let renamed = runtime
        .read_directory_entries(root, true, None, &guidance)
        .await
        .unwrap();
    assert_eq!(route(&renamed[0].object_ref), b.object_ref.key);
    assert!(route(&b.object_ref).stable_id.0.starts_with("pending:"));
    assert!(runtime
        .remote_directory_target(&format!("{}/leaf", renamed[0].object_ref.display_path))
        .unwrap_err()
        .contains("Incomplete remote listing for renamed"));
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
    let root_id = StableId("root".into());
    assert!(
        runtime.known_remote_paths.lock().unwrap()[&folders[0].object_ref.key.backend_id]
            .is_complete(&root_id)
    );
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
        let known = runtime.known_remote_paths.lock().unwrap();
        let paths = &known[&folders[0].object_ref.key.backend_id];
        assert!(!paths.is_complete(&root_id));
        assert_eq!(
            paths.parent("same", &folders[0].object_ref.key.stable_id),
            Some(&root_id)
        );
        assert_eq!(
            paths.parent("same", &folders[1].object_ref.key.stable_id),
            Some(&root_id)
        );
        drop(known);
        assert!(runtime
            .remote_directory_target(same)
            .unwrap_err()
            .contains("Incomplete remote listing for the backend root"));
    }
}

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
        runtime.cache_list_entry_metadata(&object, None, None, None);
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
            let path = temp.path().join(format!("{stable_id}-thumb.jpg"));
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
    assert!(!temp.path().join("a-child-thumb.jpg").exists());
    assert!(temp.path().join("b-child-thumb.jpg").exists());
}
