use super::*;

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
    assert!(state.pane(1).directory_load_request.is_none());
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
async fn typed_retry_finds_a_child_added_after_an_empty_listing() {
    for (case, listing, backend_id, expected_error) in [
        (
            "empty parent",
            RootListing::EmptySurvivor,
            "test-typed-retry-empty-parent",
            "Remote path not found: same/leaf",
        ),
        (
            "empty root",
            RootListing::Empty,
            "test-typed-retry-empty-root",
            "Remote path not found: same",
        ),
    ] {
        let runtime = app_runtime();
        let adapter = Arc::new(DuplicateFolders(Mutex::new(listing)));
        let root = adapter.register_as(runtime, backend_id);
        let path = root.join("same/leaf").to_string_lossy().into_owned();
        let mut state = AppState::default();

        dispatch(
            &mut state,
            Message::Pane(1, PaneMessage::NavigateToPath(path.clone())),
        )
        .await;
        assert_eq!(
            state.pane(1).directory_target(),
            DirectoryTarget::Path(path.clone()),
            "{case} retry target"
        );
        assert_eq!(
            state.pane(1).load_state,
            PaneLoadState::Failed {
                message: expected_error.into(),
            },
            "{case} initial failure"
        );

        *adapter.0.lock().unwrap() = RootListing::SurvivorOnly;
        dispatch(&mut state, Message::Pane(1, PaneMessage::RetryDirectory)).await;
        let DirectoryTarget::Object(dir) = state.pane(1).directory_target() else {
            panic!("{case} retry did not resolve the exact directory");
        };
        assert_eq!(dir.key.stable_id.0, "b-child", "{case} retry result");
        assert_eq!(
            state.pane(1).load_state,
            PaneLoadState::Loaded,
            "{case} load state"
        );
    }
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
