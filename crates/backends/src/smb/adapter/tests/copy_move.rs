use super::*;

#[tokio::test]
async fn native_move_object_uses_smb_set_info_rename() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::MoveFile).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    adapter
        .move_object(
            &object_ref(&backend_id, "file.bin"),
            &object_ref(&backend_id, "renamed.bin"),
            MoveOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .expect("move");

    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_copy_uses_smb_copychunk_and_preserves_mtime() {
    let (config, server_task) = start_fake_native_server(FakeNativeScenario::CopyFile).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());

    adapter
        .copy(
            &object_ref(&backend_id, "file.bin"),
            &object_ref(&backend_id, "copy.bin"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .expect("copy");

    server_task.await.expect("server task");
}

#[tokio::test]
async fn native_move_source_pin_reads_and_deletes_only_the_retained_handle() {
    for (delete_status, close_status) in [(0, 0), (0xc000_0022, 0), (0, 0xc000_0022)] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (config, server) =
                start_fake_native_server(FakeNativeScenario::MoveSource(MoveSourceCase::Commit {
                    delete_status,
                    close_status,
                }))
                .await;
            let id = BackendId("smb:native".into());
            let adapter = SmbAdapter::new(config.clone(), id.clone());
            let source = object_ref(&id, "folder/source.bin");
            assert!(adapter.capabilities().can_pin_move_source);
            assert!(adapter
                .pin_move_source(&object_ref(
                    &BackendId("wrong".into()),
                    &source.display_path
                ))
                .await
                .is_err());
            assert!(adapter.pin_move_source(&object_ref(&id, "")).await.is_err());
            assert!(adapter.delete_pinned_move_source(&source).await.is_err());
            let mut pinned = adapter.pin_move_source(&source).await.unwrap();
            assert_eq!(pinned.key, source.key);
            assert_eq!(
                adapter.get_stable_id(&pinned).await.unwrap(),
                source.key.stable_id
            );
            assert!(adapter.list_names(&pinned, None).await.is_err());

            let other = SmbAdapter::new(config, id);
            assert!(other.stat(&pinned).await.is_err());
            assert!(other.release_move_source_pin(&pinned).await.is_err());
            let mut wrong_key = pinned.clone();
            wrong_key.key.stable_id = StableId("replacement".into());
            assert!(adapter.read(&wrong_key, None).await.is_err());
            assert!(adapter.delete_pinned_move_source(&wrong_key).await.is_err());
            drop(wrong_key);
            assert!(adapter
                .delete(&pinned, DeleteMode::Permanent)
                .await
                .is_err());
            assert!(adapter
                .copy(
                    &pinned,
                    &source,
                    CopyOptions {
                        on_conflict: ConflictResolution::Fail
                    }
                )
                .await
                .is_err());
            assert!(adapter
                .copy(
                    &source,
                    &pinned,
                    CopyOptions {
                        on_conflict: ConflictResolution::Fail
                    }
                )
                .await
                .is_err());
            assert!(adapter
                .move_object(
                    &source,
                    &pinned,
                    MoveOptions {
                        on_conflict: ConflictResolution::Fail
                    }
                )
                .await
                .is_err());
            assert!(adapter
                .write_object(
                    &pinned,
                    b"must not become a path write".to_vec(),
                    ConflictResolution::Overwrite,
                )
                .await
                .is_err());
            assert!(adapter.set_mtime(&pinned, UNIX_EPOCH).await.is_err());
            assert!(adapter.mkdir(&pinned, "child").await.is_err());

            // The path is display text, not the identity to use on the wire.
            pinned.display_path = "../not-a-valid-smb-path".into();
            let clone = adapter.pin_move_source(&pinned).await.unwrap();
            assert_eq!(adapter.stat(&pinned).await.unwrap().size, Some(4));
            let metadata = adapter
                .get_metadata(&clone, MetadataLevel::L2)
                .await
                .unwrap();
            assert_eq!(metadata.level, MetadataLevel::L2);
            assert_eq!(metadata.size, Some(4));
            assert!(!metadata.is_dir);
            drop(adapter.read(&pinned, None).await.unwrap());
            let mut reader = adapter
                .read(
                    &clone,
                    Some(ByteRange {
                        offset: 1,
                        length: Some(2),
                    }),
                )
                .await
                .unwrap();
            assert_eq!(reader.content_length, Some(2));
            let mut bytes = Vec::new();
            reader.stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"bc");
            drop(reader);

            // Release must CLOSE even when SET_INFO is refused, and report
            // a refusal of CLOSE rather than claim successful deletion.
            assert_eq!(
                adapter.delete_pinned_move_source(&clone).await.is_ok(),
                delete_status == 0
            );
            assert_eq!(
                adapter.release_move_source_pin(&pinned).await.is_ok(),
                close_status == 0
            );
            adapter.release_move_source_pin(&clone).await.unwrap();
            assert!(adapter.stat(&clone).await.is_err());
            assert!(adapter
                .get_metadata(&clone, MetadataLevel::L2)
                .await
                .is_err());
            assert!(adapter.read(&clone, None).await.is_err());
            assert!(adapter.delete_pinned_move_source(&clone).await.is_err());
            drop(clone);
            drop(pinned);
            drop(adapter);
            server.await.unwrap();
        })
        .await
        .expect("bounded pin commit and cleanup");
    }
}

#[tokio::test]
async fn native_move_source_pin_refuses_non_regular_files_and_closes_opened_handles() {
    for (attributes, close_status) in [
        (None, 0),
        (Some(Smb2FileAttributes::DIRECTORY), 0),
        (Some(Smb2FileAttributes::REPARSE_POINT), 0),
        (Some(Smb2FileAttributes::REPARSE_POINT), 0xc000_0022),
    ] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (config, server) =
                start_fake_native_server(FakeNativeScenario::MoveSource(MoveSourceCase::Refuse {
                    attributes,
                    close_status,
                }))
                .await;
            let id = BackendId("smb:native".into());
            let adapter = SmbAdapter::new(config, id.clone());
            let native = adapter.native_session().await.unwrap();
            let error = adapter
                .pin_move_source(&object_ref(&id, "folder/source.bin"))
                .await
                .unwrap_err();
            if close_status != 0 {
                assert!(error.to_string().contains("close move source pin"));
            } else if attributes.is_some() {
                assert!(matches!(error, BackendError::Unsupported { .. }));
            }
            assert_eq!(native.actor.state().await.is_ok(), close_status == 0);
            drop(adapter);
            server.await.unwrap();
        })
        .await
        .expect("bounded pin refusal and cleanup");
    }
}

#[tokio::test]
async fn native_move_source_pin_drop_closes_or_retires_its_generation() {
    for runtime in [true, false] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (config, server) =
                start_fake_native_server(FakeNativeScenario::MoveSource(MoveSourceCase::Abandon {
                    runtime,
                }))
                .await;
            let id = BackendId("smb:native".into());
            let adapter = SmbAdapter::new(config, id.clone());
            let pinned = adapter
                .pin_move_source(&object_ref(&id, "folder/source.bin"))
                .await
                .unwrap();
            let native = adapter.native_session().await.unwrap();
            if runtime {
                drop(pinned);
            } else {
                std::thread::spawn(move || drop(pinned)).join().unwrap();
                assert!(native.actor.state().await.is_err());
            }
            // The fake server sees cleanup while the adapter still owns the pool.
            server.await.unwrap();
        })
        .await
        .expect("bounded abandoned pin cleanup");
    }
}

#[tokio::test]
async fn native_move_source_pin_read_errors_do_not_reconnect_or_turn_into_eof() {
    for status in [0, 0xc000_0022] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (config, server) = start_fake_native_server(FakeNativeScenario::MoveSource(
                MoveSourceCase::ReadFault { status },
            ))
            .await;
            let id = BackendId("smb:native".into());
            let adapter = SmbAdapter::new(config, id.clone());
            let pinned = adapter
                .pin_move_source(&object_ref(&id, "folder/source.bin"))
                .await
                .unwrap();
            let mut reader = adapter.read(&pinned, None).await.unwrap();
            let mut bytes = Vec::new();
            assert!(reader.stream.read_to_end(&mut bytes).await.is_err());
            assert!(bytes.is_empty());
            assert!(reader.stream.read(&mut [0]).await.is_err());
            assert!(adapter
                .stat(&pinned)
                .await
                .unwrap_err()
                .to_string()
                .contains("check move source session"));
            assert!(adapter.read(&pinned, None).await.is_err());
            assert!(adapter.delete_pinned_move_source(&pinned).await.is_err());
            assert!(adapter.release_move_source_pin(&pinned).await.is_err());
            adapter.release_move_source_pin(&pinned).await.unwrap();
            server.await.unwrap();
        })
        .await
        .expect("bounded failed pinned read");
    }
}
