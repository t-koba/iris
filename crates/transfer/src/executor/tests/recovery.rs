//! Journal, multipart-recovery, and server-move behavior tests: resume,
use super::support::*;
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
async fn multipart_completion_recovery_never_confuses_conflict_cleanup_with_success() {
    // Cover conflict cleanup after success, retry, cancellation and crash,
    // plus lost-response recovery for an upload without a known conflict.
    let no_retries = RetryPolicy {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        backoff_factor: 2.0,
    };
    for scenario in [
        "abort",
        "abort failure",
        "abort retries",
        "interrupted abort",
        "canceled abort",
        "lost completion",
    ] {
        let mut src_backend = MockBackend::new("s3:source", false);
        // This test covers multipart recovery independently of S3 move capability.
        src_backend.can_etag = false;
        let mut dst_backend = MockBackend::new("s3-multipart:destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
        src_backend.put("source.bin", &vec![1; total_len as usize]);
        if scenario == "lost completion" {
            dst_backend.multipart_interrupt_after_completion = true;
        } else {
            dst_backend.multipart_competing_data = Some(vec![2; total_len as usize]);
        }
        if matches!(scenario, "abort failure" | "abort retries") {
            dst_backend.fail_next_aborts(1);
        } else if matches!(scenario, "interrupted abort" | "canceled abort") {
            dst_backend
                .multipart_interrupt_after_abort
                .store(1, Ordering::Relaxed);
        }
        let src = make_ref("s3:source", "source.bin");
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(44);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "conditional completion recovery".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let control = TransferControl::new();
        {
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            let transfer = execute_copy_delete_move(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    control: (scenario == "canceled abort").then_some(&control),
                    retry_policy: (scenario == "abort failure").then_some(&no_retries),
                    resumable: Some(&context),
                    ..MoveCopyOptions::default()
                },
            );
            tokio::pin!(transfer);
            if matches!(
                scenario,
                "interrupted abort" | "canceled abort" | "lost completion"
            ) {
                tokio::select! {
                    result = &mut transfer => panic!("expected interruption, got {result:?}"),
                    () = async {
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            dst_backend.multipart_interrupted.notified(),
                        )
                        .await
                        .expect("multipart operation did not reach its interruption point");
                    } => {},
                }
                if scenario == "canceled abort" {
                    control.cancel();
                    assert!(matches!(
                        transfer.await,
                        Err(BackendError::Internal(error)) if error.to_string() == "transfer canceled"
                    ));
                }
                // The other interruptions model exit after the remote side effect,
                // before the local record can be removed.
            } else {
                assert!(matches!(transfer.await, Err(BackendError::Conflict { .. })));
            }
        }
        assert!(src_backend.deleted_paths().is_empty());
        assert!(
            dst_backend.multipart_uploads.lock().unwrap().is_empty() || scenario == "abort failure"
        );
        drop(store);
        let store = Arc::new(JobStore::open(&path).unwrap());
        let record = store.load_multipart_upload(&job_id, 0).unwrap();
        if matches!(scenario, "abort" | "abort retries") {
            assert!(record.is_none());
            if scenario == "abort retries" {
                assert_eq!(dst_backend.abort_call_count(), 2);
            }
            continue;
        }
        assert_eq!(
            record.unwrap().cleanup_pending,
            scenario != "lost completion"
        );
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
        };
        let result = execute_copy_delete_move(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions {
                resumable: Some(&context),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        if scenario == "lost completion" {
            assert!(matches!(
                result,
                Err(BackendError::Unsupported {
                    operation: "move source without conditional revision removal"
                })
            ));
            assert!(src_backend.deleted_paths().is_empty());
            assert_eq!(
                src_backend.get("source.bin"),
                Some(vec![1; total_len as usize])
            );
            assert_eq!(
                dst_backend.get("destination.bin"),
                Some(vec![1; total_len as usize])
            );
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert!(
                src_backend.deleted_paths().is_empty(),
                "conflict must not reach source deletion"
            );
            assert_eq!(
                src_backend.get("source.bin"),
                Some(vec![1; total_len as usize])
            );
            assert_eq!(
                dst_backend.get("destination.bin"),
                Some(vec![2; total_len as usize])
            );
            assert_eq!(dst_backend.abort_call_count(), 2);
        }
        assert_eq!(dst_backend.created_multipart_uploads(), 1);
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
        assert!(dst_backend.multipart_uploads.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn multipart_recovery_abort_retry_preserves_untagged_source() {
    let mut source = MockBackend::new("s3:source", false);
    // This test covers multipart recovery independently of S3 move capability.
    source.can_etag = false;
    let destination = MockBackend::new("s3-multipart:destination", false);
    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
    let contents = vec![7; total_len as usize];
    source.put("source.bin", &contents);
    destination.put("destination.bin", &contents);
    destination.fail_next_completes(2);
    destination.fail_next_aborts(1);

    let directory = tempdir().unwrap();
    let path = directory.path().join("jobs.sqlite3");
    let store = Arc::new(JobStore::open(&path).unwrap());
    let job_id = JobId(96);
    store
        .save_job(&PersistedJob {
            id: job_id.clone(),
            state: JobState::Running,
            created_at: "2026-07-10T00:00:00Z".into(),
            updated_at: "2026-07-10T00:00:00Z".into(),
            description: "multipart recovery abort retry".into(),
            retained_move: false,
            tasks: Vec::new(),
        })
        .unwrap();
    let (progress_tx, _progress_rx) =
        watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
    let context = ResumableTransferContext {
        job_store: Arc::clone(&store),
        job_id: job_id.clone(),
        entry_index: 0,
    };
    let retry_policy = RetryPolicy {
        max_retries: 1,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        backoff_factor: 2.0,
    };

    let result = execute_copy_delete_move(
        &source,
        &make_ref("s3:source", "source.bin"),
        &destination,
        &make_ref("s3-multipart:destination", "destination.bin"),
        &progress_tx,
        MoveCopyOptions {
            retry_policy: Some(&retry_policy),
            resumable: Some(&context),
            ..MoveCopyOptions::default()
        },
    )
    .await;
    assert!(matches!(
        result,
        Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal"
        })
    ));

    assert_eq!(destination.abort_call_count(), 2);
    assert_eq!(destination.created_multipart_uploads(), 1);
    assert_eq!(destination.get("destination.bin"), Some(contents.clone()));
    assert!(source.deleted_paths().is_empty());
    assert_eq!(source.get("source.bin"), Some(contents));
    assert!(destination.multipart_uploads.lock().unwrap().is_empty());
    assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
}

#[tokio::test]
async fn multipart_list_error_verifies_content_before_recovery() {
    use iris_jobstore::repository::PersistedMultipartUpload;
    async fn setup_list_store(
        dst_bytes: &[u8],
        fail_dst_reads: u32,
    ) -> (
        tempfile::TempDir,
        MockBackend,
        MockBackend,
        Arc<JobStore>,
        JobId,
    ) {
        let src_backend = MockBackend::new("s3:source", false);
        let dst_backend = MockBackend::new("s3-multipart:destination", false);
        src_backend.put("source.bin", b"abc");
        dst_backend.put("destination.bin", dst_bytes);
        if fail_dst_reads > 0 {
            dst_backend.fail_next_reads(fail_dst_reads);
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(91);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "list recovery".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        // A valid record whose remote upload is gone forces the
        // ListParts-error recovery path on the next resume.
        store
            .save_multipart_upload(&PersistedMultipartUpload {
                job_id: job_id.clone(),
                entry_index: 0,
                destination_backend: "s3-multipart:destination".into(),
                destination_path: "destination.bin".into(),
                source_identity: Some("source-etag".into()),
                upload_id: "missing-upload".into(),
                total_len: 3,
                part_size: 2,
                cleanup_pending: false,
            })
            .unwrap();
        (dir, src_backend, dst_backend, store, job_id)
    }
    async fn run_list_copy(
        src_backend: &MockBackend,
        dst_backend: &MockBackend,
        store: &Arc<JobStore>,
        job_id: &JobId,
    ) -> Result<(), BackendError> {
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(3), false));
        let (_pause_tx, pause_rx) = watch::channel(false);
        copy_chunked_to_multipart(MultipartCopyRequest {
            src_backend,
            src: make_ref("s3:source", "source.bin"),
            dst_backend,
            dst: &make_ref("s3-multipart:destination", "destination.bin"),
            on_conflict: ConflictResolution::Fail,
            total_len: 3,
            part_size: 2,
            source_identity: Some("source-etag".into()),
            requested_in_flight: 1,
            job_store: Arc::clone(store),
            job_id: job_id.clone(),
            entry_index: 0,
            progress_tx: &tx,
            retry: ChunkRetryControls {
                policy: RetryPolicy {
                    max_retries: 0,
                    initial_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    backoff_factor: 2.0,
                },
                pause_rx,
                cancel_token: CancellationToken::new(),
            },
        })
        .await
    }
    // A missing upload plus same-size competing bytes must never recover
    // as success.
    {
        let (_dir, src, dst, store, job_id) = setup_list_store(b"xyz", 0).await;
        let result = run_list_copy(&src, &dst, &store, &job_id).await;
        assert!(
            matches!(result, Err(BackendError::Conflict { .. })),
            "same-size competitor must conflict, got {result:?}"
        );
        assert_eq!(dst.get("destination.bin"), Some(b"xyz".to_vec()));
    }
    // A transient ListParts failure is not evidence the upload disappeared;
    // keep the persisted session instead of creating an orphan replacement.
    {
        let (_dir, src, dst, store, job_id) = setup_list_store(b"xyz", 0).await;
        let session = dst
            .create_multipart_upload(
                &make_ref("s3-multipart:destination", "destination.bin"),
                ConflictResolution::Fail,
            )
            .await
            .unwrap();
        store
            .save_multipart_upload(&PersistedMultipartUpload {
                job_id: job_id.clone(),
                entry_index: 0,
                destination_backend: "s3-multipart:destination".into(),
                destination_path: "destination.bin".into(),
                source_identity: Some("source-etag".into()),
                upload_id: session.upload_id.clone(),
                total_len: 3,
                part_size: 2,
                cleanup_pending: false,
            })
            .unwrap();
        dst.fail_next_lists(1);
        let result = run_list_copy(&src, &dst, &store, &job_id).await;
        assert!(matches!(result, Err(BackendError::Network(_))));
        assert_eq!(dst.created_multipart_uploads(), 1);
        assert_eq!(
            store
                .load_multipart_upload(&job_id, 0)
                .unwrap()
                .unwrap()
                .upload_id,
            session.upload_id
        );
        assert!(dst.list_multipart_parts(&session).await.is_ok());
    }
    // Byte-identical destination recovers a lost response.
    {
        let (_dir, src, dst, store, job_id) = setup_list_store(b"abc", 0).await;
        run_list_copy(&src, &dst, &store, &job_id)
            .await
            .expect("exact content must recover");
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
        assert_eq!(dst.get("destination.bin"), Some(b"abc".to_vec()));
    }
    // An unverifiable destination must not report success.
    {
        let (_dir, src, dst, store, job_id) = setup_list_store(b"abc", 1).await;
        let result = run_list_copy(&src, &dst, &store, &job_id).await;
        assert!(result.is_err(), "unverifiable destination must not succeed");
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
    }
}

#[tokio::test]
async fn cancel_during_multipart_recovery_probes_keeps_the_journal() {
    use iris_jobstore::repository::PersistedMultipartUpload;

    let no_retries = RetryPolicy {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        backoff_factor: 2.0,
    };
    for scenario in [
        "missing-session verification",
        "completion verification",
        "completion list",
    ] {
        let source = MockBackend::new("s3:source", false);
        source.put("source.bin", b"abc");
        let mut destination = MockBackend::new("s3-multipart:destination", false);
        destination.put("destination.bin", b"abc");
        let directory = tempdir().unwrap();
        let store = Arc::new(JobStore::open(&directory.path().join("jobs.sqlite3")).unwrap());
        let job_id = JobId(match scenario {
            "missing-session verification" => 94,
            "completion verification" => 95,
            _ => 96,
        });
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "cancellable multipart recovery probe".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let destination_ref = make_ref("s3-multipart:destination", "destination.bin");
        let session = if scenario == "missing-session verification" {
            MultipartUploadSession {
                upload_id: "missing-upload".into(),
                destination: destination_ref.clone(),
            }
        } else {
            destination
                .create_multipart_upload(&destination_ref, ConflictResolution::Overwrite)
                .await
                .unwrap()
        };
        store
            .save_multipart_upload(&PersistedMultipartUpload {
                job_id: job_id.clone(),
                entry_index: 0,
                destination_backend: "s3-multipart:destination".into(),
                destination_path: "destination.bin".into(),
                source_identity: Some("source-etag".into()),
                upload_id: session.upload_id.clone(),
                total_len: 3,
                part_size: 2,
                cleanup_pending: false,
            })
            .unwrap();
        if scenario != "missing-session verification" {
            destination.fail_next_completes(1);
        }

        let gate = Arc::new(VerificationReadGate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            cancel_on_finish: None,
        });
        if scenario == "completion list" {
            destination.multipart_list_gate_at = Some((1, Arc::clone(&gate)));
        } else {
            destination.verification_read_gate = Some(Arc::clone(&gate));
        }
        let control = TransferControl::new();
        let (progress_tx, _progress_rx) =
            watch::channel(ProgressInfo::single_file(0, Some(3), false));
        let transfer = copy_chunked_to_multipart(MultipartCopyRequest {
            src_backend: &source,
            src: make_ref("s3:source", "source.bin"),
            dst_backend: &destination,
            dst: &destination_ref,
            on_conflict: ConflictResolution::Overwrite,
            total_len: 3,
            part_size: 2,
            source_identity: Some("source-etag".into()),
            requested_in_flight: 1,
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
            progress_tx: &progress_tx,
            retry: ChunkRetryControls {
                policy: no_retries.clone(),
                pause_rx: control.pause_receiver(),
                cancel_token: control.cancel_token(),
            },
        });
        tokio::pin!(transfer);
        tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    () = gate.started.notified() => {},
                    result = &mut transfer => panic!("{scenario} transfer ended before probe: {result:?}"),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{scenario} recovery probe did not start"));
        control.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), &mut transfer)
            .await
            .expect("canceled recovery probe did not stop")
            .expect_err("cancellation must not report success");
        assert!(
            matches!(&error, BackendError::Internal(error) if error.to_string() == "transfer canceled"),
            "expected cancellation, got {error:?}"
        );
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
        assert_eq!(source.deleted_paths(), Vec::<String>::new());
        assert_eq!(destination.get("destination.bin"), Some(b"abc".to_vec()));
        if scenario != "missing-session verification" {
            assert!(destination.list_multipart_parts(&session).await.is_ok());
        }
    }
}

#[tokio::test]
async fn multipart_move_never_deletes_source_without_byte_identical_recovery() {
    // A same-size competitor behind a completion error must keep the source.
    {
        let mut src_backend = MockBackend::new("s3:source", false);
        src_backend.can_etag = false;
        let dst_backend = MockBackend::new("s3-multipart:destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
        src_backend.put("source.bin", &vec![1; total_len as usize]);
        dst_backend.put("destination.bin", &vec![2; total_len as usize]);
        dst_backend.fail_next_completes(1);
        let src = make_ref("s3:source", "source.bin");
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(93);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "move competitor".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
        };
        let no_retries = RetryPolicy {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };
        let result = execute_copy_delete_move(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions {
                resumable: Some(&context),
                retry_policy: Some(&no_retries),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(result.is_err(), "competitor must not move, got {result:?}");
        assert!(
            src_backend.deleted_paths().is_empty(),
            "competitor must not delete the source"
        );
        assert_eq!(
            dst_backend.get("destination.bin"),
            Some(vec![2; total_len as usize])
        );
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
        assert_eq!(dst_backend.multipart_uploads.lock().unwrap().len(), 1);
    }
    // Byte-identical destination behind a completion error is safe only
    // after aborting the still-live upload.

    {
        let mut src_backend = MockBackend::new("s3:source", false);
        src_backend.can_etag = false;
        let dst_backend = MockBackend::new("s3-multipart:destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
        src_backend.put("source.bin", &vec![1; total_len as usize]);
        dst_backend.put("destination.bin", &vec![1; total_len as usize]);
        dst_backend.fail_next_completes(1);
        let src = make_ref("s3:source", "source.bin");
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(94);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "move exact".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
        };
        let no_retries = RetryPolicy {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };
        let result = execute_copy_delete_move(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions {
                resumable: Some(&context),
                retry_policy: Some(&no_retries),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));
        assert!(src_backend.deleted_paths().is_empty());
        assert!(src_backend.get("source.bin").is_some());
        assert_eq!(dst_backend.abort_call_count(), 1);
        assert!(dst_backend.multipart_uploads.lock().unwrap().is_empty());
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
    }
    // If cleanup of a live upload fails, neither the source nor journal
    // can be discarded even though matching bytes already exist.
    {
        let mut src_backend = MockBackend::new("s3:source", false);
        src_backend.can_etag = false;
        let dst_backend = MockBackend::new("s3-multipart:destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
        src_backend.put("source.bin", &vec![1; total_len as usize]);
        dst_backend.put("destination.bin", &vec![1; total_len as usize]);
        dst_backend.fail_next_completes(1);
        dst_backend.fail_next_aborts(1);
        let src = make_ref("s3:source", "source.bin");
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(95);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "move cleanup failure".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
        };
        let no_retries = RetryPolicy {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };
        let result = execute_copy_delete_move(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions {
                resumable: Some(&context),
                retry_policy: Some(&no_retries),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(matches!(result, Err(BackendError::Network(_))));
        assert!(src_backend.deleted_paths().is_empty());
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
        assert_eq!(dst_backend.multipart_uploads.lock().unwrap().len(), 1);
    }
}

struct StaleMultipartFixture {
    _directory: tempfile::TempDir,
    source: MockBackend,
    destination: MockBackend,
    store: Arc<JobStore>,
    job_id: JobId,
    stale: MultipartUploadSession,
}

impl StaleMultipartFixture {
    async fn new(job_id: JobId) -> Self {
        let source = MockBackend::new("s3:source", false);
        source.put("source.bin", b"new");
        let destination = MockBackend::new("s3-multipart:destination", false);
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let stale = destination
            .create_multipart_upload(&dst, ConflictResolution::Overwrite)
            .await
            .unwrap();
        destination
            .upload_multipart_part(&stale, 1, Arc::from(&b"ol"[..]))
            .await
            .unwrap();

        let directory = tempdir().unwrap();
        let database = directory.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&database).unwrap());
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "stale multipart retirement".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        store
            .save_multipart_upload(&PersistedMultipartUpload {
                job_id: job_id.clone(),
                entry_index: 0,
                destination_backend: "s3-multipart:destination".into(),
                destination_path: "destination.bin".into(),
                source_identity: Some("source-v1".into()),
                upload_id: stale.upload_id.clone(),
                total_len: 3,
                part_size: 2,
                cleanup_pending: false,
            })
            .unwrap();

        Self {
            _directory: directory,
            source,
            destination,
            store,
            job_id,
            stale,
        }
    }

    fn journaled_upload(&self) -> Option<PersistedMultipartUpload> {
        self.store.load_multipart_upload(&self.job_id, 0).unwrap()
    }

    async fn stream_copy(
        &self,
        dst: &ObjectRef,
        entry_index: u64,
        control: Option<&TransferControl>,
    ) -> Result<(), BackendError> {
        let (progress_tx, _progress_rx) =
            watch::channel(ProgressInfo::single_file(0, Some(3), false));
        client_relay_copy(
            &self.source,
            &make_ref("s3:source", "source.bin"),
            &self.destination,
            dst,
            &progress_tx,
            CopyRelayOptions {
                on_conflict: ConflictResolution::Overwrite,
                control,
                resumable: Some(&ResumableTransferContext {
                    job_store: Arc::clone(&self.store),
                    job_id: self.job_id.clone(),
                    entry_index,
                }),
                retry_policy: Some(&RetryPolicy {
                    max_retries: 0,
                    ..RetryPolicy::default()
                }),
            },
        )
        .await
        .map(|_| ())
    }

    async fn copy(
        &self,
        max_retries: u32,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> Result<(), BackendError> {
        let (progress_tx, _progress_rx) =
            watch::channel(ProgressInfo::single_file(0, Some(3), false));
        let (_pause_tx, pause_rx) = watch::channel(false);
        let src = make_ref("s3:source", "source.bin");
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        copy_chunked_to_multipart(MultipartCopyRequest {
            src_backend: &self.source,
            src,
            dst_backend: &self.destination,
            dst: &dst,
            on_conflict: ConflictResolution::Overwrite,
            total_len: 3,
            part_size: 2,
            source_identity: Some("source-v2".into()),
            requested_in_flight: 1,
            job_store: Arc::clone(&self.store),
            job_id: self.job_id.clone(),
            entry_index: 0,
            progress_tx: &progress_tx,
            retry: ChunkRetryControls {
                policy: RetryPolicy {
                    max_retries,
                    initial_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    backoff_factor: 2.0,
                },
                pause_rx,
                cancel_token,
            },
        })
        .await
    }
}

#[tokio::test]
async fn stream_fallback_retires_stale_multipart_before_writing() {
    let fixture = StaleMultipartFixture::new(JobId(93)).await;
    let dst = make_ref("s3-multipart:destination", "destination.bin");
    fixture.destination.put("destination.bin", b"old");
    fixture.destination.fail_next_aborts(1);

    assert!(matches!(
        fixture.stream_copy(&dst, 0, None).await,
        Err(BackendError::Network(_))
    ));
    assert_eq!(fixture.destination.abort_call_count(), 1);
    assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
    assert_eq!(
        fixture.destination.get("destination.bin"),
        Some(b"old".to_vec())
    );
    assert_eq!(
        fixture.journaled_upload().unwrap().upload_id,
        fixture.stale.upload_id
    );

    fixture.stream_copy(&dst, 0, None).await.unwrap();
    assert_eq!(fixture.destination.abort_call_count(), 2);
    assert_eq!(fixture.destination.created_multipart_uploads(), 1);
    assert_eq!(fixture.destination.stream_write_count(), 1);
    assert_eq!(
        fixture.destination.get("destination.bin"),
        Some(b"new".to_vec())
    );
    assert!(fixture.journaled_upload().is_none());
}

#[tokio::test]
async fn stream_fallback_checks_exact_entry_and_destination_binding() {
    let fixture = StaleMultipartFixture::new(JobId(93)).await;
    let other_path = make_ref("s3-multipart:destination", "other.bin");
    let other_backend = make_ref("s3-multipart:other", "destination.bin");
    for dst in [&other_path, &other_backend] {
        assert!(matches!(
            fixture.stream_copy(dst, 0, None).await,
            Err(BackendError::Conflict { .. })
        ));
    }
    assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());

    fixture.stream_copy(&other_path, 1, None).await.unwrap();
    assert_eq!(fixture.destination.get("other.bin"), Some(b"new".to_vec()));
    assert_eq!(fixture.destination.abort_call_count(), 0);
    assert_eq!(
        fixture.journaled_upload().unwrap().upload_id,
        fixture.stale.upload_id
    );
}

#[tokio::test]
async fn stream_fallback_does_not_overwrite_a_pending_multipart_conflict() {
    let fixture = StaleMultipartFixture::new(JobId(93)).await;
    let dst = make_ref("s3-multipart:destination", "destination.bin");
    fixture.destination.put("destination.bin", b"old");
    let mut upload = fixture.journaled_upload().unwrap();
    upload.cleanup_pending = true;
    fixture.store.save_multipart_upload(&upload).unwrap();
    fixture.destination.fail_next_aborts(1);

    assert!(matches!(
        fixture.stream_copy(&dst, 0, None).await,
        Err(BackendError::Conflict { .. })
    ));
    assert_eq!(
        fixture.journaled_upload().unwrap().upload_id,
        fixture.stale.upload_id
    );

    assert!(matches!(
        fixture.stream_copy(&dst, 0, None).await,
        Err(BackendError::Conflict { .. })
    ));
    assert_eq!(fixture.destination.abort_call_count(), 2);
    assert!(fixture.journaled_upload().is_none());
    assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
    assert_eq!(
        fixture.destination.get("destination.bin"),
        Some(b"old".to_vec())
    );
}

#[tokio::test]
async fn stale_multipart_session_stays_journaled_until_abort_succeeds() {
    let fixture = StaleMultipartFixture::new(JobId(93)).await;
    fixture.destination.fail_next_aborts(1);
    assert!(matches!(
        fixture
            .copy(0, tokio_util::sync::CancellationToken::new())
            .await,
        Err(BackendError::Network(_))
    ));
    assert_eq!(fixture.destination.created_multipart_uploads(), 1);
    assert_eq!(fixture.destination.abort_call_count(), 1);
    assert!(fixture.source.read_ranges().is_empty());
    assert_eq!(
        fixture.journaled_upload().unwrap().upload_id,
        fixture.stale.upload_id
    );
    assert_eq!(
        fixture
            .destination
            .list_multipart_parts(&fixture.stale)
            .await
            .unwrap()[0]
            .size,
        2,
        "stale bytes remain owned until the upload is confirmed aborted"
    );

    fixture
        .destination
        .abort_multipart_upload(&fixture.stale)
        .await
        .expect("simulate remote abort succeeding before a crash");
    assert_eq!(
        fixture.journaled_upload().unwrap().upload_id,
        fixture.stale.upload_id,
        "the old upload ID remains durable until cleanup is observed"
    );
    fixture
        .copy(0, tokio_util::sync::CancellationToken::new())
        .await
        .expect("retry proceeds after stale session absence is confirmed");
    assert_eq!(fixture.destination.created_multipart_uploads(), 2);
    assert_eq!(fixture.destination.abort_call_count(), 3);
    assert_eq!(
        fixture.destination.get("destination.bin"),
        Some(b"new".to_vec())
    );
    assert!(fixture
        .destination
        .multipart_uploads
        .lock()
        .unwrap()
        .is_empty());
    assert!(fixture.journaled_upload().is_none());
}

#[tokio::test]
async fn stale_multipart_abort_retries_transient_errors() {
    let fixture = StaleMultipartFixture::new(JobId(94)).await;
    fixture.destination.fail_next_aborts(1);

    fixture
        .copy(1, tokio_util::sync::CancellationToken::new())
        .await
        .expect("abort retries once before replacing the stale session");

    assert_eq!(fixture.destination.abort_call_count(), 2);
    assert_eq!(fixture.destination.created_multipart_uploads(), 2);
    assert_eq!(
        fixture.destination.get("destination.bin"),
        Some(b"new".to_vec())
    );
    assert!(fixture.journaled_upload().is_none());
}

#[tokio::test]
async fn cancellation_interrupts_stale_multipart_abort_without_replacement() {
    for stream_fallback in [false, true] {
        let fixture = StaleMultipartFixture::new(JobId(95)).await;
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        fixture
            .destination
            .multipart_interrupt_after_abort
            .store(1, Ordering::Relaxed);
        let control = TransferControl::new();
        let transfer = async {
            if stream_fallback {
                fixture.stream_copy(&dst, 0, Some(&control)).await
            } else {
                fixture.copy(1, control.cancel_token()).await
            }
        };
        tokio::pin!(transfer);
        tokio::select! {
            result = &mut transfer => panic!("expected the stalled abort, got {result:?}"),
            result = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.destination.multipart_interrupted.notified(),
            ) => result.expect("abort did not reach its interruption point"),
        }
        control.cancel();

        assert!(matches!(
            transfer.await,
            Err(BackendError::Internal(error)) if error.to_string() == "transfer canceled"
        ));
        assert_eq!(fixture.destination.abort_call_count(), 1);
        assert_eq!(fixture.destination.created_multipart_uploads(), 1);
        assert!(fixture.source.read_ranges().is_empty());
        assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
        assert!(fixture
            .destination
            .multipart_uploads
            .lock()
            .unwrap()
            .is_empty());
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id,
            "canceling must retain the cleanup handle"
        );

        if stream_fallback {
            fixture.stream_copy(&dst, 0, None).await
        } else {
            fixture.copy(0, CancellationToken::new()).await
        }
        .expect("the resumed retry resolves the already-aborted upload as NotFound");
        assert_eq!(fixture.destination.abort_call_count(), 2);
        assert_eq!(
            fixture.destination.created_multipart_uploads(),
            if stream_fallback { 1 } else { 2 }
        );
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"new".to_vec())
        );
        assert!(fixture.journaled_upload().is_none());
    }
}

#[tokio::test]
async fn multipart_copy_resumes_remote_parts_after_jobstore_reopen() {
    let src_backend = MockBackend::new("s3:multipart-source", false);
    let dst_backend = MockBackend::new("s3-multipart:destination", false);
    let store_dir = tempdir().expect("jobstore tempdir");
    let db_path = store_dir.path().join("jobs.sqlite3");
    let job_id = JobId(43);
    let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
    let payload = (0..total_len)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    src_backend.put("resume-upload.bin", &payload);
    let src = make_ref("s3:multipart-source", "resume-upload.bin");
    let dst = make_ref("s3-multipart:destination", "uploaded.bin");
    let (tx, _rx) = watch::channel(ProgressInfo {
        bytes_completed: 0,
        bytes_total: None,
        files_completed: 0,
        files_total: None,
    });

    let first_store = Arc::new(JobStore::open(&db_path).expect("open first jobstore"));
    first_store
        .save_job(&PersistedJob {
            id: job_id.clone(),
            state: JobState::Running,
            created_at: "2026-07-10T00:00:00Z".into(),
            updated_at: "2026-07-10T00:00:00Z".into(),
            description: "resumable multipart copy".into(),
            retained_move: false,
            tasks: Vec::new(),
        })
        .expect("save multipart job");
    let first_context = ResumableTransferContext {
        job_store: Arc::clone(&first_store),
        job_id: job_id.clone(),
        entry_index: 9,
    };
    dst_backend.fail_multipart_after_successes(1);
    let first_result = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions {
            resumable: Some(&first_context),
            ..CopyRelayOptions::default()
        },
    )
    .await;
    assert!(first_result.is_err());
    assert!(first_store
        .load_multipart_upload(&job_id, 9)
        .expect("load interrupted upload")
        .is_some());
    drop(first_context);
    drop(first_store);

    dst_backend.fail_multipart_after_successes(u32::MAX);
    let resumed_store = Arc::new(JobStore::open(&db_path).expect("reopen jobstore"));
    let resumed_context = ResumableTransferContext {
        job_store: Arc::clone(&resumed_store),
        job_id: job_id.clone(),
        entry_index: 9,
    };
    let resumed = client_relay_copy(
        &src_backend,
        &src,
        &dst_backend,
        &dst,
        &tx,
        CopyRelayOptions {
            resumable: Some(&resumed_context),
            ..CopyRelayOptions::default()
        },
    )
    .await
    .expect("multipart upload should resume");

    assert_eq!(resumed.bytes_transferred, total_len);
    assert_eq!(dst_backend.get("uploaded.bin"), Some(payload));
    assert_eq!(dst_backend.created_multipart_uploads(), 1);
    assert!(resumed_store
        .load_multipart_upload(&job_id, 9)
        .expect("load completed upload")
        .is_none());
}

// Synthetic integrated Move cancellation against the real S3Adapter.
// Blocks the first UploadPartCopy response, cancels with the real
// TransferControl, then asserts no later part/complete, abort, no source
// delete, and pin release. Uses only synthetic mock HTTP (no live S3).
#[tokio::test]
async fn s3_server_move_cancel_during_part_aborts_without_completing_or_deleting() {
    use iris_backends::s3::test_support::pinned_move_cancel;

    const VERSION: &str = "move-version-1";
    // COPY_PART_MAX_BYTES + 1 forces a two-part pinned multipart copy
    // (>5 GB CopyObject limit) so cancelling during part 1 can prove
    // part 2 is never issued.
    const SIZE: u64 = 5 * 1024 * 1024 * 1024 + 1;

    // Wrapper observes pin lifecycle; S3 release itself is a no-op
    // in-memory version binding, so the executor's call is the signal.
    struct S3PinObserver {
        inner: Arc<iris_backends::s3::adapter::S3Adapter>,
        release_calls: AtomicU32,
        delete_calls: AtomicU32,
    }

    #[async_trait]
    impl BackendAdapter for S3PinObserver {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            self.inner.connect().await
        }
        async fn list_names(
            &self,
            dir: &ObjectRef,
            cursor: Option<iris_core_domain::types::list::ListCursor>,
        ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
            self.inner.list_names(dir, cursor).await
        }
        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            self.inner.stat(object).await
        }
        async fn read(
            &self,
            object: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            self.inner.read(object, range).await
        }
        async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
            self.inner.pin_move_source(source).await
        }
        async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.delete_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.delete_pinned_move_source(source).await
        }
        async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.release_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.release_move_source_pin(source).await
        }
        async fn write_object(
            &self,
            dst: &ObjectRef,
            data: Vec<u8>,
            on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.write_object(dst, data, on_conflict).await
        }
        async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
            self.inner.mkdir(parent, name).await
        }
        async fn copy(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.copy(src, dst, options).await
        }
        async fn copy_with_control(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<OperationTicket, BackendError> {
            self.inner
                .copy_with_control(src, dst, options, control)
                .await
        }
        async fn copy_pinned_move(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<Option<ObjectRef>, BackendError> {
            self.inner
                .copy_pinned_move(src, dst, options, control)
                .await
        }
        async fn pinned_move_checksum_evidence(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
        ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
            self.inner.pinned_move_checksum_evidence(src, dst).await
        }
        async fn move_object(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.move_object(src, dst, options).await
        }
        async fn delete(
            &self,
            object: &ObjectRef,
            mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.delete(object, mode).await
        }
        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            self.inner.get_metadata(object, level).await
        }
        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            self.inner.get_stable_id(object).await
        }
        fn capabilities(&self) -> CapabilitySet {
            self.inner.capabilities()
        }
    }

    let (adapter, handle) = pinned_move_cancel(VERSION, SIZE);
    // Production policy is unchanged: default endpoint allows pinning.
    assert!(adapter.capabilities().can_pin_move_source);
    let observed = S3PinObserver {
        inner: Arc::new(adapter),
        release_calls: AtomicU32::new(0),
        delete_calls: AtomicU32::new(0),
    };

    let src = make_ref("s3:test", "source.txt");
    let mut dst = make_ref("s3:test", "target.txt");
    // make_ref reuses one stable id; an immutable-source move needs
    // distinct exact keys.
    dst.key.stable_id = StableId("target.txt".into());
    let control = TransferControl::new();
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

    // Block the first UploadPartCopy so cancellation lands while the part
    // is issued, then let it settle.
    let (started, resume_tx) = handle.hold_part_one();
    // Await the issued part; never drop the copy future on cancellation.
    let mut pending = Box::pin(move_via_copy_with_verify_and_control(
        &observed,
        &src,
        &observed,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            on_conflict: ConflictResolution::Fail,
            control: Some(&control),
            ..MoveCopyOptions::default()
        },
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut pending => panic!("move returned before gated UploadPartCopy: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    };
    control.cancel();
    assert!(
        futures_util::poll!(&mut pending).is_pending(),
        "issued part must settle"
    );
    resume_tx.send(()).expect("issued part must not be dropped");
    let result = tokio::time::timeout(timeout, pending).await.unwrap();
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected transfer cancellation, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "transfer canceled");

    let requests = handle.requests();
    // Pin + stat + dst preflight + probe + tagging + create + part 1 + abort.
    assert_eq!(requests.len(), 8, "{requests:?}");
    assert_eq!(requests[6].0, "PUT");
    assert!(requests[6].1.contains("partNumber=1"));
    assert!(requests[6].1.contains("uploadId=first"));
    let copy_sources = handle.copy_sources();
    assert_eq!(copy_sources.len(), 1);
    assert!(copy_sources[0].contains("versionId=move-version-1"));
    // No later part and no completion after the issued part settles.
    assert!(!requests
        .iter()
        .any(|(method, uri)| { method == "PUT" && uri.contains("partNumber=2") }));
    assert!(!requests
        .iter()
        .any(|(method, uri)| method == "POST" && uri.contains("uploadId=")));
    assert_eq!(handle.pending_responses(), 0);
    // The multipart upload is aborted, not completed.
    assert_eq!(requests[7].0, "DELETE");
    assert!(requests[7].1.contains("AbortMultipartUpload"));
    assert!(requests[7].1.contains("uploadId=first"));
    // The pinned source is not deleted: the only DELETE is the abort.
    assert_eq!(
        requests
            .iter()
            .filter(|(method, _)| *method == "DELETE")
            .count(),
        1
    );
    assert!(!requests
        .iter()
        .any(|(method, uri)| { method == "DELETE" && uri.contains("source.txt") }));
    assert_eq!(observed.delete_calls.load(Ordering::Relaxed), 0);
    // The executor releases the move pin even after cancellation.
    // Caveat: S3 release is a no-op version binding, so this counter
    // proves the executor called release; there is no S3-side effect.
    assert_eq!(observed.release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_pinned_checksum_proof_skips_body_reads() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: [7u8; 32],
            size: b"pinned bytes".len() as u64,
        }),
        destination: Some(PinnedObjectChecksum {
            sha256: [7u8; 32],
            size: b"pinned bytes".len() as u64,
        }),
    });
    let original = b"pinned bytes".to_vec();
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await
    .expect("pinned proof must verify");
    assert!(result.destination.is_some());
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
    // A strong proof skips streaming body GETs entirely.
    assert!(backend.read_ranges().is_empty());
    assert_eq!(
        *backend.removed_revision.lock().unwrap(),
        Some(original.clone())
    );
    assert_eq!(backend.get("b.bin").as_deref(), Some(original.as_slice()));
}

#[tokio::test]
async fn server_move_without_pinned_proof_falls_back_to_streaming() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.put("a.bin", b"streamed bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await
    .expect("streaming fallback must verify");
    // The pinned hook performed the single server-side copy; no proof means
    // fallback streaming SHA-256 reads of both revisions.
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.read_ranges().len(), 2);
    assert!(backend.removed_revision.lock().unwrap().is_some());
}

#[tokio::test]
async fn server_move_pinned_checksum_mismatch_keeps_source() {
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.pinned_proof_error.store(1, Ordering::Relaxed);
    backend.put("a.bin", b"pinned bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await;
    assert!(result.is_err(), "mismatch must fail verification");
    // The single pinned copy still happened exactly once before verification.
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    // Fail-closed: the pinned source is never deleted and no body fallback
    // is needed to establish the mismatch.
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert!(backend.read_ranges().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_one_sided_source_proof_hashes_only_destination() {
    use sha2::{Digest, Sha256};
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let original = b"pinned bytes".to_vec();
    let digest: [u8; 32] = Sha256::digest(&original).into();
    // Source-only evidence: the verifier must hash exactly the opposite
    // exact ref (destination) and compare digest plus streamed length.
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: digest,
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await
    .expect("one-sided proof must verify");
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
    // Exactly one stream read (destination); the source stream is skipped.
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_some());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_one_sided_mismatch_and_read_error_keep_source() {
    use sha2::{Digest, Sha256};
    // Digest mismatch on the single probed side fails before deletion.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let original = b"pinned bytes".to_vec();
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: [9u8; 32],
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await;
    assert!(result.is_err(), "one-sided mismatch must fail verification");
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);

    // A read failure while hashing the opposite side also fails closed
    // before deletion.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    let digest: [u8; 32] = Sha256::digest(&original).into();
    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
        source: Some(PinnedObjectChecksum {
            sha256: digest,
            size: original.len() as u64,
        }),
        destination: None,
    });
    backend.put("a.bin", &original);
    backend.fail_next_reads(1);
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await;
    assert!(
        result.is_err(),
        "one-sided read error must fail verification"
    );
    assert_eq!(backend.read_ranges().len(), 1);
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn server_move_hook_unhandled_falls_back_to_single_ordinary_copy() {
    // When the hook cannot handle the pinned source the executor must call
    // ordinary copy exactly once and still verify via streaming fallback.
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.hook_unhandled.store(1, Ordering::Relaxed);
    backend.put("a.bin", b"fallback bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            ..MoveCopyOptions::default()
        },
    )
    .await
    .expect("ordinary fallback must verify via streaming");
    assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
    assert!(backend.removed_revision.lock().unwrap().is_some());
}

#[tokio::test]
async fn server_move_destination_currentness_permits_deletion_for_both_proofs() {
    // Unchanged destination keeps the source-deletion permit for the
    // metadata-checksum path (proof) and the streaming-fallback path.
    for with_proof in [true, false] {
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        if with_proof {
            *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                source: Some(PinnedObjectChecksum {
                    sha256: [7u8; 32],
                    size: b"pinned bytes".len() as u64,
                }),
                destination: Some(PinnedObjectChecksum {
                    sha256: [7u8; 32],
                    size: b"pinned bytes".len() as u64,
                }),
            });
        }
        backend.put("a.bin", b"pinned bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await
        .expect("current destination must permit deletion");
        assert_eq!(
            backend.destination_current_calls.load(Ordering::Relaxed),
            1,
            "currentness probe must run after verification"
        );
        assert!(backend.removed_revision.lock().unwrap().is_some());
    }
}

#[tokio::test]
async fn server_move_cancellation_during_destination_currentness_keeps_source() {
    let control = TransferControl::new();
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.cancel_during_destination_currentness = Some(control.clone());
    backend.put("a.bin", b"pinned bytes");
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));

    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            control: Some(&control),
            ..MoveCopyOptions::default()
        },
    )
    .await;

    let Err(BackendError::Internal(error)) = result else {
        panic!("expected cancellation during currentness probe, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "transfer canceled");
    assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    assert_eq!(rx.borrow().files_completed, 0);
}

#[tokio::test]
async fn server_move_destination_supersession_and_missing_keep_source_for_both_proofs() {
    // Superseded (1) and missing (2) destinations fail closed for both the
    // checksum-proof and streaming-fallback verification paths.
    for with_proof in [true, false] {
        for stale in [1u32, 2u32] {
            let mut backend = MockBackend::new("versioned", false);
            backend.versioned = true;
            if with_proof {
                *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                    source: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                    destination: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                });
            }
            backend.stale_destination.store(stale, Ordering::Relaxed);
            backend.put("a.bin", b"pinned bytes");
            let src = make_ref("versioned", "a.bin");
            let mut dst = make_ref("versioned", "b.bin");
            dst.key.stable_id = StableId("b.bin".into());
            let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = move_via_copy_with_verify_and_control(
                &backend,
                &src,
                &backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    server_side: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            assert!(
                result.is_err(),
                "stale={stale} proof={with_proof} must fail closed"
            );
            assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
            assert!(backend.removed_revision.lock().unwrap().is_none());
            assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        }
    }
}

#[tokio::test]
async fn server_move_verifies_the_pinned_revision_even_when_live_etag_matches() {
    let original = b"old revision";
    for (corrupt, short, omit_length) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, true, true),
    ] {
        let valid = !corrupt && !short;
        let mut backend = MockBackend::new("versioned", corrupt);
        backend.versioned = true;
        if short {
            // Both verification reads return the same prefix of the pinned bytes.
            backend.short_next_reads(2);
            backend.read_without_content_length = omit_length;
        }
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        backend.put(&src.display_path, original);
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert_eq!(result.is_ok(), valid, "{result:?}");
        assert_eq!(rx.borrow().files_completed, u64::from(valid));
        if short {
            assert!(result.unwrap_err().to_string().contains("size mismatch"));
        } else if corrupt {
            assert!(result.unwrap_err().to_string().contains("hash mismatch"));
        }
        assert_ne!(backend.get(&src.display_path).unwrap(), original);
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            *backend.removed_revision.lock().unwrap(),
            valid.then(|| original.to_vec())
        );
        assert!(backend.deleted_paths().is_empty());
    }
}

#[tokio::test]
async fn server_move_adapter_observes_transfer_control_and_keeps_pinned_source() {
    let control = TransferControl::new();
    let mut backend = MockBackend::new("versioned", false);
    backend.versioned = true;
    backend.cancel_during_server_copy = Some(control.clone());
    let src = make_ref("versioned", "a.bin");
    let mut dst = make_ref("versioned", "b.bin");
    dst.key.stable_id = StableId("b.bin".into());
    backend.put(&src.display_path, b"original revision");
    let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
    let result = move_via_copy_with_verify_and_control(
        &backend,
        &src,
        &backend,
        &dst,
        &tx,
        MoveCopyOptions {
            server_side: true,
            control: Some(&control),
            ..MoveCopyOptions::default()
        },
    )
    .await;
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected transfer cancellation, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "transfer canceled");
    assert_eq!(
        backend.get(&src.display_path).unwrap(),
        b"original revision"
    );
    assert!(backend.get(&dst.display_path).is_none());
    assert!(backend.removed_revision.lock().unwrap().is_none());
    assert!(backend.deleted_paths().is_empty());
    assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    assert_eq!(rx.borrow().files_completed, 0);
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
