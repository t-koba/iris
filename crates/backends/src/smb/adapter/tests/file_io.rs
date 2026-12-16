use super::*;

#[tokio::test]
async fn native_read_uses_smb_actor_session() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::ReadFile).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    let mut handle = adapter
        .read(&object_ref(&backend_id, "folder/file.bin"), None)
        .await
        .expect("read");
    let mut data = Vec::new();
    handle
        .stream
        .read_to_end(&mut data)
        .await
        .expect("read stream");

    assert_eq!(data.len(), DEFAULT_READ_CHUNK_LENGTH as usize + 4);
    assert!(data[..DEFAULT_READ_CHUNK_LENGTH as usize]
        .iter()
        .all(|byte| *byte == b'A'));
    assert_eq!(&data[DEFAULT_READ_CHUNK_LENGTH as usize..], b"TAIL");
    assert_eq!(
        handle.content_length,
        Some(u64::from(DEFAULT_READ_CHUNK_LENGTH) + 4)
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_write_from_reader_uses_smb_actor_session() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::WriteFile).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    adapter
        .write_from_reader(
            &object_ref(&backend_id, "folder/out.bin"),
            Box::pin(Cursor::new(b"native payload".to_vec())),
            Some(14),
            ConflictResolution::Fail,
        )
        .await
        .expect("write from reader");

    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_streamed_reader_error_closes_and_preserves_error() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for close_fails in [false, true] {
            let (config, server) =
                start_fake_native_server(FakeNativeScenario::StreamedWrite(Some(close_fails)))
                    .await;
            let backend_id = BackendId("smb:native".to_string());
            let adapter = SmbAdapter::new(config, backend_id.clone());
            let generation = adapter.native_session().await.unwrap().generation;
            let error = adapter
                .write_from_reader(
                    &object_ref(&backend_id, "folder/out.bin"),
                    Box::pin(FailingReader),
                    None,
                    ConflictResolution::Fail,
                )
                .await
                .expect_err("source failed");
            let BackendError::Internal(error) = error else {
                panic!("original source error was masked: {error:?}");
            };
            let error = error.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "synthetic source failure");

            // A successful CLOSE keeps the same connection; cleanup failure
            // must evict it even though the returned error is Internal.
            let next = adapter.native_session().await.unwrap();
            assert_eq!(next.generation == generation, !close_fails);
            adapter
                .list_names(&object_ref(&backend_id, ""), None)
                .await
                .expect("follow-up listing");
            server.await.expect("server task");
        }
    })
    .await
    .expect("bounded reader failure regression");
}

#[test]
fn streamed_write_guard_can_drop_without_runtime() {
    let pool = Arc::new(SmbPool::new(SmbConnectionConfig {
        server: "127.0.0.1".to_string(),
        port: 445,
        share_name: "share".to_string(),
        username: None,
        domain: None,
        password: None,
        workstation: None,
        allow_guest: true,
        actor: Default::default(),
        listing: Default::default(),
    }));
    drop(SmbGenerationGuard {
        pool,
        generation: 1,
        armed: true,
    });
}

#[tokio::test]
async fn native_streamed_write_cancellation_evicts_session() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (config, server) =
            start_fake_native_server(FakeNativeScenario::StreamedWrite(None)).await;
        let backend_id = BackendId("smb:native".to_string());
        let adapter = SmbAdapter::new(config, backend_id.clone());
        let generation = adapter.native_session().await.unwrap().generation;
        let (entered, ready) = tokio::sync::oneshot::channel();
        let dst = object_ref(&backend_id, "folder/out.bin");
        let mut write = Box::pin(adapter.write_from_reader(
            &dst,
            Box::pin(PendingReader(Some(entered))),
            None,
            ConflictResolution::Fail,
        ));
        tokio::select! {
            result = &mut write => panic!("unexpected write result: {result:?}"),
            result = ready => result.expect("source reached after OPEN"),
        }
        drop(write);
        // No yield between cancellation and acquisition: the synchronous
        // invalid marker, not the background removal task, prevents reuse.
        let next = adapter.native_session().await.unwrap();
        assert_ne!(next.generation, generation);
        adapter
            .list_names(&object_ref(&backend_id, ""), None)
            .await
            .expect("listing on new connection");
        server
            .await
            .expect("old connection closed and new connection used");
    })
    .await
    .expect("bounded cancellation regression");
}

#[tokio::test]
async fn native_pool_invalidation_stops_stale_clones_and_reconnects() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut config, server) =
            start_fake_native_server(FakeNativeScenario::PoolInvalidation).await;
        config.actor.request_timeout = Duration::from_millis(500);
        let backend_id = BackendId("smb:pool-lifecycle".into());
        let adapter = SmbAdapter::new(config, backend_id.clone());
        let stale = adapter.native_session().await.unwrap();
        assert!(matches!(
            stale
                .actor
                .request_with_credit_charge(Smb2Command::Read, vec![], u16::MAX)
                .await,
            Err(SmbConnectionError::RequestTimedOut { .. })
        ));
        adapter.pool.invalidate(stale.generation).await;
        assert!(stale.actor.state().await.is_err());
        let replacement = adapter.native_session().await.unwrap();
        assert!(replacement.generation > stale.generation);
        // A delayed invalidation from a stale owner cannot kill the replacement.
        adapter.pool.invalidate(stale.generation).await;
        replacement.actor.state().await.unwrap();
        adapter
            .list_names(&object_ref(&backend_id, ""), None)
            .await
            .unwrap();
        server.await.unwrap();
    })
    .await
    .expect("bounded pool lifecycle regression");
}

#[tokio::test]
async fn native_streamed_inflight_writes_never_return_to_pool() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for fail_write in [false, true] {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (config, server) = start_fake_native_server(FakeNativeScenario::StreamedPipeline {
                fail_write,
                entered,
            })
            .await;
            let backend_id = BackendId("smb:native".to_string());
            let adapter = SmbAdapter::new(config, backend_id.clone());
            let generation = adapter.native_session().await.unwrap().generation;
            let dst = object_ref(&backend_id, "folder/out.bin");
            let mut write = Box::pin(adapter.write_from_reader(
                &dst,
                Box::pin(Cursor::new(vec![42; 2 * DEFAULT_WRITE_CHUNK_LENGTH])),
                None,
                ConflictResolution::Fail,
            ));
            if fail_write {
                let error = write.as_mut().await.expect_err("first write failed");
                let BackendError::Internal(error) = error else {
                    panic!("original write error was masked: {error:?}");
                };
                assert_eq!(
                    error.to_string(),
                    format!(
                        "SMB native streaming write failed: {}",
                        SmbConnectionError::ShortWrite {
                            expected: DEFAULT_WRITE_CHUNK_LENGTH as u32,
                            actual: 0,
                        }
                    )
                );
            } else {
                tokio::select! {
                    result = &mut write => panic!("unexpected write result: {result:?}"),
                    result = ready => result.expect("two dispatched writes"),
                }
            }
            drop(write);
            let next = adapter.native_session().await.unwrap();
            assert_ne!(next.generation, generation);
            adapter
                .list_names(&object_ref(&backend_id, ""), None)
                .await
                .expect("new session works while old writes are unresolved");
            server
                .await
                .expect("old generation closes without draining writes");
        }
    })
    .await
    .expect("bounded in-flight write regression");
}
