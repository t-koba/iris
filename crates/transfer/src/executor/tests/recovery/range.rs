use super::*;
use iris_core_domain::types::transfer::{TaskId, TaskKind, TaskState};
use iris_jobstore::repository::PersistedTask;

async fn owned_range_attempt(
    source: &MockBackend,
    destination: &LocalFsAdapter,
    dst: &ObjectRef,
    store: &Arc<JobStore>,
    control: &TransferControl,
    tx: &watch::Sender<ProgressInfo>,
    version: Option<&str>,
) -> Result<(), BackendError> {
    let total_len = source
        .stat(&make_ref("source", "source"))
        .await?
        .size
        .unwrap();
    copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
        src_backend: source,
        src: make_ref("source", "source"),
        dst_backend: destination,
        dst,
        on_conflict: ConflictResolution::Fail,
        total_len,
        source_identity: version.map(str::to_owned),
        requested_in_flight: 1,
        recorder: Some(ChunkStateRecorder::new(
            Arc::clone(store),
            JobId(45),
            0,
            None,
        )),
        progress_tx: tx,
        pause_rx: control.pause_receiver(),
        cancel_token: control.cancel_token(),
        retry_policy: RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        },
    })
    .await
    .map(|_| ())
}

#[tokio::test]
async fn owned_range_installed_recovery_verifies_identity_chunks_and_move() {
    for scenario in [
        "copy",
        "identity removed",
        "owner removed",
        "stage removed",
        "replacement",
        "checksum",
        "incomplete",
        "source mismatch",
        "move",
        "move replacement",
        "move checksum",
        "move verify failure",
    ] {
        let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
        let root = tempdir().unwrap();
        let db = root.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&db).unwrap());
        let job_id = JobId(45);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: String::new(),
                updated_at: String::new(),
                description: "installed range recovery".into(),
                retained_move: false,
                tasks: vec![],
            })
            .unwrap();
        let payload = vec![9; total_len as usize];
        let mut source = MockBackend::new("source", false);
        source.can_etag = false;
        source.put("source", &payload);
        let src = make_ref("source", "source");
        let version = source_resume_identity(&source.stat(&src).await.unwrap()).unwrap();
        let destination = LocalFsAdapter::new(root.path().into(), BackendId("destination".into()));
        let dst = make_ref("destination", "final");
        let control = TransferControl::new();
        let cancel = control.cancel_token();
        source.on_second_range = Some(Box::new(move || {
            cancel.cancel();
            Ok(())
        }));
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        assert!(owned_range_attempt(
            &source,
            &destination,
            &dst,
            &store,
            &control,
            &tx,
            Some(&version)
        )
        .await
        .is_err());
        source.on_second_range = None;
        let session = store.load_range_session(&job_id, 0).unwrap().unwrap();
        assert!(session.file_identity.is_some());
        let stage_path = root
            .path()
            .join(format!(".iris-range-{}", session.session_id));
        // Prepare every chunk and durable journal row, then simulate the precise
        // no-replace install boundary without a timing hook or process kill.
        let stage = destination
            .open_range_write(
                &dst,
                total_len,
                &session.session_id,
                &session.binding,
                session.file_identity.as_deref(),
            )
            .await
            .unwrap();
        let mut expected_ranges = Vec::new();
        for offset in (0..total_len).step_by(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES as usize) {
            let len = (total_len - offset).min(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES);
            let bytes = payload[offset as usize..(offset + len) as usize].to_vec();
            stage
                .write_range(
                    Box::pin(std::io::Cursor::new(bytes.clone())),
                    ByteRange {
                        offset,
                        length: Some(len),
                    },
                )
                .await
                .unwrap();
            store
                .upsert_chunk_state(&iris_jobstore::repository::PersistedChunkStateRow {
                    job_id: job_id.clone(),
                    entry_index: 0,
                    offset,
                    len,
                    state: PersistedChunkState::Completed,
                    etag: Some(format!("stage:{}", session.session_id)),
                    checksum: Some(crate::chunked::range_checksum(&bytes)),
                })
                .unwrap();
            expected_ranges.push((offset, len));
        }
        drop(stage);
        store
            .persist_range_chunk_checksums(&session, &expected_ranges)
            .unwrap();
        let final_path = root.path().join("final");
        assert!(!final_path.exists());
        std::fs::rename(stage_path.join("data"), &final_path).unwrap();
        let mut original = None;
        match scenario {
            "identity removed" => std::fs::remove_file(stage_path.join("identity")).unwrap(),
            "owner removed" => {
                std::fs::remove_file(stage_path.join("identity")).unwrap();
                std::fs::remove_file(stage_path.join("owner")).unwrap();
            }
            "stage removed" => std::fs::remove_dir_all(&stage_path).unwrap(),
            "replacement" | "move replacement" => {
                // Keep the installed inode alive so even identical bytes/size
                // cannot accidentally reuse the recorded identity.
                let displaced = root.path().join("displaced");
                std::fs::rename(&final_path, &displaced).unwrap();
                original = Some(displaced);
                std::fs::write(&final_path, &payload).unwrap();
            }
            "checksum" | "move checksum" => {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&final_path)
                    .unwrap();
                file.write_all(b"corrupt").unwrap();
            }
            "incomplete" => {
                let mut row = store.load_chunk_states(&job_id).unwrap().pop().unwrap();
                row.state = PersistedChunkState::Pending;
                store.upsert_chunk_state(&row).unwrap();
                store.flush().unwrap();
            }
            "move verify failure" => source.put("source", &vec![7; total_len as usize]),
            _ => (),
        }
        // A fresh store exercises durable proof, not an in-memory session.
        drop(store);
        let store = Arc::new(JobStore::open(&db).unwrap());
        source.read_ranges.lock().unwrap().clear();
        let result = if scenario.starts_with("move") {
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            execute_copy_delete_move(
                &source,
                &src,
                &destination,
                &dst,
                &tx,
                MoveCopyOptions {
                    resumable: Some(&context),
                    user_requested_strong_verify: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await
            .map(|_| ())
        } else {
            owned_range_attempt(
                &source,
                &destination,
                &dst,
                &store,
                &TransferControl::new(),
                &tx,
                Some(if scenario == "source mismatch" {
                    "changed"
                } else {
                    &version
                }),
            )
            .await
        };
        let succeeds = matches!(
            scenario,
            "copy" | "identity removed" | "owner removed" | "stage removed"
        );
        assert_eq!(result.is_ok(), succeeds, "{scenario}: {result:?}");
        if succeeds {
            assert_eq!(std::fs::read(&final_path).unwrap(), payload, "{scenario}");
            assert!(
                store.load_range_session(&job_id, 0).unwrap().is_none(),
                "{scenario}"
            );
            assert!(
                store.load_chunk_states(&job_id).unwrap().is_empty(),
                "{scenario}"
            );
            assert!(!stage_path.exists(), "{scenario}");
            if scenario == "move" {
                assert_eq!(source.deleted_paths(), vec!["source".to_owned()]);
                // No range reads for copying; the full read is move verification.
                assert_eq!(source.read_ranges().len(), 1);
                assert!(source.read_ranges()[0].is_none());
            } else {
                assert!(
                    source.read_ranges().is_empty(),
                    "recovery reread source: {scenario}"
                );
            }
        } else {
            assert!(source.deleted_paths().is_empty(), "{scenario}");
            assert!(source.get("source").is_some(), "{scenario}");
            if !matches!(scenario, "checksum" | "move checksum") {
                assert_eq!(std::fs::read(&final_path).unwrap(), payload, "{scenario}");
            }
        }
        drop(original);
    }
}

#[tokio::test]
async fn owned_range_restart_resume_validates_session_and_cleans_lifecycle() {
    for scenario in [
        "resume",
        "stale row",
        "stale length",
        "corrupt range",
        "corrupt earlier with later intact",
        "source mismatch",
        "destination mismatch",
        "stage replaced",
        "missing stage",
        "missing data",
        "short data",
        "partial intent",
        "partial identity",
        "empty stage",
        "canceled transition",
        "no identity",
        "lossless path",
        "concurrent",
        "concurrent source mismatch",
        "final conflict",
        "terminal failure",
    ] {
        // macOS filesystems reject non-UTF-8 path bytes, so the synthetic
        // lossy-root scenario cannot be created there. Other platforms and
        // the fail-closed adapter tests still cover that contract.
        #[cfg(target_os = "macos")]
        if scenario == "lossless path" {
            continue;
        }
        let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
        let root = tempdir().unwrap();
        let destination_root = {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                if scenario == "lossless path" {
                    root.path()
                        .join(std::ffi::OsString::from_vec(b"native-\xff".to_vec()))
                } else {
                    root.path().to_owned()
                }
            }
            #[cfg(not(unix))]
            {
                root.path().to_owned()
            }
        };
        std::fs::create_dir_all(&destination_root).unwrap();
        let store_dir = tempdir().unwrap();
        let db = store_dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&db).unwrap());
        let mut job = PersistedJob {
            id: JobId(45),
            state: JobState::Running,
            created_at: String::new(),
            updated_at: String::new(),
            description: "owned range".into(),
            retained_move: false,
            tasks: vec![],
        };
        store.save_job(&job).unwrap();
        let mut source = MockBackend::new("source", false);
        let payload = vec![9; total_len as usize];
        let mut changed_payload = None;
        source.put("source", &payload);
        let destination =
            LocalFsAdapter::new(destination_root.clone(), BackendId("destination".into()));
        let dst = make_ref("destination", "final");
        let control = TransferControl::new();
        let cancel_second = control.cancel_token();
        let cancel_third = control.cancel_token();
        if scenario == "corrupt earlier with later intact" {
            source.on_third_range = Some(Box::new(move || {
                cancel_third.cancel();
                Ok(())
            }));
        } else {
            source.on_second_range = Some(Box::new(move || {
                cancel_second.cancel();
                Ok(())
            }));
        }
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        assert!(owned_range_attempt(
            &source,
            &destination,
            &dst,
            &store,
            &control,
            &tx,
            Some("v1")
        )
        .await
        .is_err());
        store.flush().unwrap();
        assert_eq!(
            tx.borrow().bytes_completed,
            if scenario == "corrupt earlier with later intact" {
                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
            } else {
                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES
            },
            "{scenario}"
        );
        assert!(!destination_root.join("final").exists());
        let session = store.load_range_session(&job.id, 0).unwrap().unwrap();
        let stage_path = destination_root.join(format!(".iris-range-{}", session.session_id));
        assert!(stage_path.join("data").is_file());
        let rows = store.load_chunk_states(&job.id).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.state == PersistedChunkState::Completed)
                .count(),
            if scenario == "corrupt earlier with later intact" {
                2
            } else {
                1
            }
        );
        drop(store);
        let store = Arc::new(JobStore::open(&db).unwrap());
        source.on_second_range = None;
        source.on_third_range = None;
        source.read_ranges.lock().unwrap().clear();
        let mut version = Some("v1");
        let mut retry_dst = dst.clone();
        let mut old_data = None;
        match scenario {
            "stale row" => {
                let mut row = rows[0].clone();
                row.etag = Some("stage:other-session".into());
                store.upsert_chunk_state(&row).unwrap();
                store.flush().unwrap();
            }
            "stale length" => {
                let mut row = rows[0].clone();
                row.len -= 1;
                store.upsert_chunk_state(&row).unwrap();
                store.flush().unwrap();
            }
            "corrupt range" | "corrupt earlier with later intact" => {
                use std::io::Write;
                let mut data = std::fs::OpenOptions::new()
                    .write(true)
                    .open(stage_path.join("data"))
                    .unwrap();
                data.write_all(b"different").unwrap();
            }
            "source mismatch" => {
                version = Some("v2");
                changed_payload = Some(vec![7; total_len as usize]);
                source.put("source", changed_payload.as_ref().unwrap());
            }
            "no identity" => version = None,
            "destination mismatch" => {
                version = Some("v2");
                retry_dst.display_path = "elsewhere".into();
            }
            "stage replaced" => {
                // Keep the old inode alive so replacement cannot reuse it.
                old_data = Some(std::fs::File::open(stage_path.join("data")).unwrap());
                std::fs::remove_file(stage_path.join("data")).unwrap();
                std::fs::write(stage_path.join("data"), &payload).unwrap();
            }
            "missing stage" => std::fs::remove_dir_all(&stage_path).unwrap(),
            "missing data" => std::fs::remove_file(stage_path.join("data")).unwrap(),
            "short data" => std::fs::OpenOptions::new()
                .write(true)
                .open(stage_path.join("data"))
                .unwrap()
                .set_len(1)
                .unwrap(),
            "partial identity" => std::fs::write(stage_path.join("identity"), b"[").unwrap(),
            "partial intent" => {
                std::fs::remove_file(stage_path.join("data")).unwrap();
                std::fs::remove_file(stage_path.join("identity")).unwrap();
                let owner = std::fs::read(stage_path.join("owner")).unwrap();
                std::fs::write(stage_path.join("owner"), &owner[..owner.len() / 2]).unwrap();
            }
            "empty stage" => {
                std::fs::remove_dir_all(&stage_path).unwrap();
                std::fs::create_dir(&stage_path).unwrap();
            }
            "canceled transition" => {
                store
                    .update_job_state(&job.id, &JobState::Canceled, "now")
                    .unwrap();
                store.flush().unwrap();
                assert!(!stage_path.exists());
                assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
                assert!(store.save_range_session(&session).is_err());
                continue;
            }
            "final conflict" => std::fs::write(destination_root.join("final"), &payload).unwrap(),
            "terminal failure" => {
                source.on_second_range = Some(Box::new(|| {
                    Err(BackendError::Unsupported {
                        operation: "terminal read failure",
                    })
                }))
            }
            "concurrent" | "concurrent source mismatch" => {
                if scenario == "concurrent source mismatch" {
                    version = Some("v2");
                }
                let owner = destination
                    .open_range_write(
                        &dst,
                        total_len,
                        &session.session_id,
                        &session.binding,
                        session.file_identity.as_deref(),
                    )
                    .await
                    .unwrap();
                let result = owned_range_attempt(
                    &source,
                    &destination,
                    &dst,
                    &store,
                    &TransferControl::new(),
                    &tx,
                    version,
                )
                .await;
                assert!(result.is_err());
                assert!(source.read_ranges().is_empty());
                // Job deletion must not remove a live owner's stage or its journal.
                job.state = JobState::Canceled;
                assert!(store.save_job(&job).is_err());
                assert!(store.load_range_session(&job.id, 0).unwrap().is_some());
                drop(owner);
                store.save_job(&job).unwrap();
                assert!(!stage_path.exists());
                assert!(store.load_job(&job.id).unwrap().is_none());
                continue;
            }
            _ => (),
        }
        let result = owned_range_attempt(
            &source,
            &destination,
            &retry_dst,
            &store,
            &TransferControl::new(),
            &tx,
            version,
        )
        .await;
        match scenario {
            "resume"
            | "stale row"
            | "stale length"
            | "missing stage"
            | "missing data"
            | "short data"
            | "partial intent"
            | "partial identity"
            | "empty stage"
            | "corrupt range"
            | "corrupt earlier with later intact"
            | "no identity"
            | "lossless path"
            | "source mismatch" => {
                result.unwrap();
                let reads = source.read_ranges();
                assert_eq!(
                    reads.len(),
                    if matches!(
                        scenario,
                        "resume" | "lossless path" | "corrupt earlier with later intact"
                    ) {
                        2
                    } else {
                        3
                    },
                    "{scenario}"
                );
                if scenario == "resume" {
                    assert!(reads.iter().all(|r| r.as_ref().unwrap().offset > 0));
                }
                assert_eq!(
                    std::fs::read(destination_root.join("final"))
                        .unwrap()
                        .as_slice(),
                    changed_payload.as_deref().unwrap_or(&payload)
                );
                if scenario == "corrupt earlier with later intact" {
                    assert_eq!(
                        reads
                            .iter()
                            .filter_map(|range| range.as_ref().map(|range| range.offset))
                            .collect::<Vec<_>>(),
                        vec![0, crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2]
                    );
                }
                if scenario == "source mismatch" {
                    assert_eq!(
                        reads
                            .iter()
                            .filter_map(|range| range.as_ref().map(|range| range.offset))
                            .collect::<Vec<_>>(),
                        vec![
                            0,
                            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES,
                            crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
                        ]
                    );
                }
                assert!(!stage_path.exists());
                assert!(std::fs::read_dir(&destination_root).unwrap().all(|entry| {
                    !entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".iris-range-")
                }));
                assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
            }
            "final conflict" | "terminal failure" => {
                assert!(result.is_err());
                if scenario == "final conflict" {
                    assert!(matches!(result, Err(BackendError::Conflict { .. })));
                    assert_eq!(
                        std::fs::read(destination_root.join("final")).unwrap(),
                        payload
                    );
                }
                assert!(!stage_path.exists());
                assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
            }
            _ => {
                assert!(result.is_err(), "{scenario}");
                assert!(source.read_ranges().is_empty(), "{scenario}");
                assert!(store.load_range_session(&job.id, 0).unwrap().is_some());
                if scenario != "stage replaced" {
                    store.remove_range_session(&job.id, 0).unwrap();
                    assert!(!stage_path.exists());
                } else {
                    assert!(
                        store.remove_range_session(&job.id, 0).is_err(),
                        "never delete an unowned replacement"
                    );
                }
            }
        }
        drop(old_data);
    }
}

#[tokio::test]
async fn completed_range_copy_cleans_journal_and_refuses_final_path_resume() {
    let src_backend = MockBackend::new("s3", false);
    let dst_root = tempdir().unwrap();
    let dst_backend = LocalFsAdapter::new(dst_root.path().into(), BackendId("local".into()));
    let store_dir = tempdir().expect("jobstore tempdir");
    let job_store =
        Arc::new(JobStore::open(&store_dir.path().join("jobs.sqlite3")).expect("open jobstore"));
    let job_id = JobId(41);
    job_store
        .save_job(&PersistedJob {
            id: job_id.clone(),
            state: JobState::Running,
            created_at: "2026-07-09T00:00:00Z".into(),
            updated_at: "2026-07-09T00:00:00Z".into(),
            description: "resumable copy".into(),
            retained_move: false,
            tasks: vec![PersistedTask {
                replay_source: None,
                id: TaskId(7),
                job_id: job_id.clone(),
                kind: TaskKind::Copy,
                state: TaskState::Running,
                src_backend: Some("s3".into()),
                src_stable_id: Some("test".into()),
                src_display_path: Some("resume.bin".into()),
                dst_backend: Some("local".into()),
                dst_stable_id: Some("test".into()),
                dst_display_path: Some("resume-copy.bin".into()),
                installed_path: None,
                bytes_total: 0,
                bytes_completed: 0,
                error_message: None,
            }],
        })
        .expect("save job");

    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
    let payload = vec![42u8; total_len as usize];
    src_backend.put("resume.bin", &payload);

    let src = make_ref("s3", "resume.bin");
    let dst = make_ref("local", "resume-copy.bin");
    let resumable = ResumableTransferContext {
        job_store: Arc::clone(&job_store),
        job_id: job_id.clone(),
        entry_index: 7,
    };
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions {
            resumable: Some(&resumable),
            ..CopyRelayOptions::default()
        },
    )
    .await
    .expect("resumable chunked copy should succeed");

    let chunks = job_store
        .load_chunk_states(&job_id)
        .expect("load chunk states");
    assert!(
        chunks.is_empty(),
        "successful installation removes range state"
    );
    assert!(job_store.load_range_session(&job_id, 7).unwrap().is_none());
    // Legacy completed rows with matching checksums and source etags are not
    // evidence of stage ownership, even if the final destination matches.
    for offset in (0..total_len).step_by(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES as usize) {
        let len = (total_len - offset).min(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES);
        job_store
            .upsert_chunk_state(&iris_jobstore::repository::PersistedChunkStateRow {
                job_id: job_id.clone(),
                entry_index: 7,
                offset,
                len,
                state: PersistedChunkState::Completed,
                etag: Some(format!("etag-{total_len}")),
                checksum: Some(crate::chunked::range_checksum(
                    &payload[offset as usize..(offset + len) as usize],
                )),
            })
            .unwrap();
    }
    job_store.flush().unwrap();
    // A completed journal and byte-identical final file still do not establish
    // an owned staging object. A new attempt must conflict, never resume from it.
    let result = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions {
            resumable: Some(&resumable),
            ..CopyRelayOptions::default()
        },
    )
    .await;
    assert!(matches!(result, Err(BackendError::Conflict { .. })));
    assert_eq!(
        std::fs::read(dst_root.path().join("resume-copy.bin")).unwrap(),
        payload
    );
    assert_eq!(
        src_backend.read_ranges().len(),
        6,
        "all ranges belong to the fresh staging session"
    );
    assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
}
