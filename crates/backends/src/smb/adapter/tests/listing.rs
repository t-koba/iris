use super::*;

#[tokio::test]
async fn native_listing_is_incremental_and_cursor_is_single_use() {
    let counts = Arc::new(ListingCounts::default());
    let (mut config, server) =
        start_fake_native_server(FakeNativeScenario::Incremental(counts.clone())).await;
    assert_eq!(config.listing.page_size.get(), 100);
    config.listing.page_size = std::num::NonZeroUsize::new(2).unwrap();
    let backend = BackendId("smb:pages".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    let root = object_ref(&backend, "");
    let first = adapter.list_names(&root, None).await.unwrap();
    assert_eq!(
        first
            .entries
            .iter()
            .map(|entry| entry.name().name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "beta"]
    );
    let ListedEntry::WithMeta(alpha) = &first.entries[0] else {
        panic!("missing directory record metadata");
    };
    assert_eq!(alpha.size, Some(42));
    assert_eq!(alpha.mtime, Some(UNIX_EPOCH + Duration::from_secs(2)));
    assert_eq!(alpha.ctime, Some(UNIX_EPOCH + Duration::from_secs(1)));
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(
        counts.queries.load(Ordering::SeqCst),
        1,
        "page one must not fetch the whole directory"
    );
    let token = first.next_cursor.unwrap();
    assert!(token.0.parse::<usize>().is_err());
    let second = adapter
        .list_names(&root, Some(token.clone()))
        .await
        .unwrap();
    assert_eq!(
        second
            .entries
            .iter()
            .map(|entry| entry.name().name.as_str())
            .collect::<Vec<_>>(),
        ["gamma", "delta"]
    );
    assert!(matches!(&second.entries[0], ListedEntry::WithMeta(meta) if meta.size.is_none()));
    let gamma = second.entries[0].name();
    assert!(gamma.is_dir);
    assert!(!gamma.is_symlink && !gamma.is_inaccessible);
    assert_eq!(
        gamma.object_ref.parent_stable_id,
        Some(root.key.stable_id.clone())
    );
    assert_eq!(gamma.object_ref.key.backend_id, backend);
    assert_eq!(gamma.object_ref.display_path, "gamma");
    assert!(
        adapter.list_names(&root, Some(token)).await.is_err(),
        "replay rejected"
    );
    let last = adapter.list_names(&root, second.next_cursor).await.unwrap();
    assert_eq!(
        last.entries
            .iter()
            .map(|entry| entry.name().name.as_str())
            .collect::<Vec<_>>(),
        ["epsilon"]
    );
    assert!(last.next_cursor.is_none());
    assert_eq!(counts.creates.load(Ordering::SeqCst), 1);
    assert_eq!(counts.queries.load(Ordering::SeqCst), 3);
    assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
    drop(adapter);
    server.await.unwrap();
}

#[tokio::test]
async fn failed_cursor_eviction_close_does_not_return_a_dead_cursor() {
    let counts = Arc::new(ListingCounts::default());
    let (mut config, server) =
        start_fake_native_server(FakeNativeScenario::Incremental(counts.clone())).await;
    config.listing.page_size = std::num::NonZeroUsize::new(1).unwrap();
    config.listing.max_active = std::num::NonZeroUsize::new(1).unwrap();
    let backend = BackendId("smb:close-failure".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    let root = object_ref(&backend, "");
    let first = adapter.list_names(&root, None).await.unwrap();
    assert!(first.next_cursor.is_some());

    counts.fail_close.store(true, Ordering::SeqCst);
    assert!(matches!(
        adapter.list_names(&root, None).await,
        Err(BackendError::Network(_))
    ));
    assert!(adapter.list_cursors.lock().unwrap().is_empty());
    drop(adapter);
    server.await.unwrap();
}

#[tokio::test]
async fn native_cursors_close_on_cap_expiry_wrong_directory_and_generation() {
    let counts = Arc::new(ListingCounts::default());
    let (mut config, server) =
        start_fake_native_server(FakeNativeScenario::Incremental(counts.clone())).await;
    assert_eq!(config.listing.max_active.get(), 64);
    assert_eq!(config.listing.idle_timeout, Duration::from_secs(30));
    config.listing.page_size = std::num::NonZeroUsize::new(1).unwrap();
    config.listing.max_active = std::num::NonZeroUsize::new(1).unwrap();
    let backend = BackendId("smb:cleanup".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    let root = object_ref(&backend, "");
    let first = adapter
        .list_names(&root, None)
        .await
        .unwrap()
        .next_cursor
        .unwrap();
    let second = adapter
        .list_names(&root, None)
        .await
        .unwrap()
        .next_cursor
        .unwrap();
    assert_eq!(
        counts.closes.load(Ordering::SeqCst),
        1,
        "oldest cursor evicted"
    );
    assert_eq!(adapter.list_cursors.lock().unwrap().len(), 1);
    assert!(adapter.list_names(&root, Some(first)).await.is_err());
    assert!(adapter
        .list_names(&object_ref(&backend, "other"), Some(second))
        .await
        .is_err());
    assert_eq!(
        counts.closes.load(Ordering::SeqCst),
        2,
        "wrong-directory cursor closed"
    );
    let third = adapter
        .list_names(&root, None)
        .await
        .unwrap()
        .next_cursor
        .unwrap();
    // Set policy to immediate expiry, without timing-dependent sleeps.
    let mut adapter = adapter;
    adapter.listing.idle_timeout = Duration::ZERO;
    assert!(adapter.list_names(&root, Some(third)).await.is_err());
    assert_eq!(counts.closes.load(Ordering::SeqCst), 3);
    adapter.listing.idle_timeout = Duration::from_secs(30);
    let fourth = adapter
        .list_names(&root, None)
        .await
        .unwrap()
        .next_cursor
        .unwrap();
    let mut native = adapter.native_session().await.unwrap();
    native.generation += 1;
    assert!(adapter
        .list_names_native(&native, &root, Some(fourth))
        .await
        .is_err());
    assert_eq!(counts.closes.load(Ordering::SeqCst), 4);
    drop(adapter);
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_listing_removes_unpublished_cursor_during_eviction_close() {
    let counts = Arc::new(ListingCounts::default());
    let (close_seen_tx, close_seen_rx) = tokio::sync::oneshot::channel();
    let (release_close_tx, release_close_rx) = tokio::sync::oneshot::channel();
    let (mut config, server) =
        start_fake_native_server(FakeNativeScenario::IncrementalPausedClose {
            counts: counts.clone(),
            close_seen: close_seen_tx,
            release_close: release_close_rx,
        })
        .await;
    config.listing.page_size = std::num::NonZeroUsize::new(1).unwrap();
    config.listing.max_active = std::num::NonZeroUsize::new(1).unwrap();
    let backend = BackendId("smb:cancelled-registration".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    let root = object_ref(&backend, "");
    let first = adapter.list_names(&root, None).await.unwrap();
    assert!(first.next_cursor.is_some());

    let mut listing = Box::pin(adapter.list_names(&root, None));
    tokio::select! {
        result = &mut listing => panic!("listing completed before paused CLOSE: {result:?}"),
        seen = close_seen_rx => seen.expect("evicted cursor CLOSE started"),
    }
    {
        let cursors = adapter.list_cursors.lock().unwrap();
        assert_eq!(cursors.len(), 1);
        assert!(cursors.values().all(|cursor| cursor.touched.is_none()));
    }

    drop(listing);
    assert!(adapter.list_cursors.lock().unwrap().is_empty());
    assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
    release_close_tx.send(()).expect("release server CLOSE");
    server.await.unwrap();
}

#[tokio::test]
async fn abandoned_native_cursor_closes_at_idle_timeout_without_listing_again() {
    let counts = Arc::new(ListingCounts::default());
    let (mut config, server) =
        start_fake_native_server(FakeNativeScenario::Incremental(counts.clone())).await;
    config.listing.page_size = std::num::NonZeroUsize::new(1).unwrap();
    config.listing.idle_timeout = Duration::from_millis(50);
    let backend = BackendId("smb:idle-expiry".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    let root = object_ref(&backend, "");
    let cursor = adapter
        .list_names(&root, None)
        .await
        .unwrap()
        .next_cursor
        .expect("first page has a continuation");

    tokio::time::timeout(Duration::from_secs(2), async {
        while counts.closes.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("idle cursor reaped without another list call");
    assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
    assert!(adapter.list_names(&root, Some(cursor)).await.is_err());
    assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
    drop(adapter);
    server.await.unwrap();
}

#[tokio::test]
async fn native_stat_opens_exact_child_and_preserves_metadata() {
    let (config, server) = start_fake_native_server(FakeNativeScenario::StatMetadata).await;
    let backend = BackendId("smb:stat".into());
    let adapter = SmbAdapter::new(config, backend.clone());
    for (path, is_dir, size, content_type) in [
        (
            "folder/report.pdf",
            false,
            Some(512),
            Some("application/pdf".to_string()),
        ),
        ("folder/child", true, None, None),
    ] {
        let metadata = adapter.stat(&object_ref(&backend, path)).await.unwrap();
        assert_eq!(metadata.level, MetadataLevel::L1);
        assert_eq!(metadata.is_dir, is_dir);
        assert_eq!(metadata.size, size);
        assert_eq!(metadata.ctime, Some(UNIX_EPOCH + Duration::from_secs(1)));
        assert_eq!(metadata.mtime, Some(UNIX_EPOCH + Duration::from_secs(2)));
        assert_eq!(metadata.content_type, content_type);
        assert!(metadata.etag.is_none());
    }
    assert!(matches!(
        adapter.stat(&object_ref(&backend, "folder/missing")).await,
        Err(BackendError::NotFound { .. })
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn native_list_names_uses_smb_actor_session() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::ListRoot).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    let session = adapter.connect().await.expect("connect");
    assert_eq!(session.display_name, "SMB: \\\\127.0.0.1\\share");

    let page = adapter
        .list_names(&object_ref(&backend_id, ""), None)
        .await
        .expect("list");

    assert_eq!(page.entries.len(), 1);
    let entry = page.entries[0].name();
    assert_eq!(entry.name, "report.pdf");
    assert!(!entry.is_dir);
    assert_eq!(page.entries[0].name().object_ref.display_path, "report.pdf");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_list_reconnects_after_transport_disconnect() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let (first_stream, _) = listener.accept().await.expect("first accept");
        let mut first = DirectTcpTransport::new(first_stream);
        handle_negotiate(&mut first).await;
        handle_tree_connect(&mut first).await;
        let request = first.recv_packet().await.expect("failed list request");
        let header = Smb2Header::decode(&request).expect("failed list header");
        assert_eq!(header.command, Smb2Command::Create);
        drop(first);

        let (second_stream, _) = listener.accept().await.expect("second accept");
        let mut second = DirectTcpTransport::new(second_stream);
        handle_negotiate(&mut second).await;
        handle_tree_connect(&mut second).await;
        handle_list_root(&mut second).await;
    });
    let config = SmbConnectionConfig {
        server: addr.ip().to_string(),
        port: addr.port(),
        share_name: "share".to_string(),
        username: None,
        domain: None,
        password: None,
        workstation: None,
        allow_guest: true,
        actor: Default::default(),
        listing: Default::default(),
    };
    let backend_id = BackendId("smb:reconnect".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());
    let first_generation = adapter
        .pool
        .session()
        .await
        .expect("first session")
        .native
        .generation;

    let page = adapter
        .list_names(&object_ref(&backend_id, ""), None)
        .await
        .expect("reconnected list");

    assert_eq!(page.entries.len(), 1);
    let second_generation = adapter
        .pool
        .session()
        .await
        .expect("second session")
        .native
        .generation;
    assert_ne!(first_generation, second_generation);
    adapter.pool.invalidate(first_generation).await;
    assert_eq!(
        adapter
            .pool
            .session()
            .await
            .expect("new session remains cached")
            .native
            .generation,
        second_generation
    );
    server_task.await.expect("server task");
}
