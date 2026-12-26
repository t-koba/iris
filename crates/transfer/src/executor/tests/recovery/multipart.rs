use super::*;

fn multipart_setup() -> (ObjectRef, ObjectRef, tempfile::TempDir, Arc<JobStore>) {
    let src = make_ref("s3:source", "source.bin");
    let dst = make_ref("s3-multipart:destination", "destination.bin");
    let dir = tempdir().unwrap();
    let path = dir.path().join("jobs.sqlite3");
    let store = Arc::new(JobStore::open(&path).unwrap());
    (src, dst, dir, store)
}

fn save_running_job(store: &JobStore, job_id: JobId, description: &str) {
    store
        .save_job(&PersistedJob {
            id: job_id,
            state: JobState::Running,
            created_at: "2026-07-10T00:00:00Z".into(),
            updated_at: "2026-07-10T00:00:00Z".into(),
            description: description.into(),
            retained_move: false,
            tasks: Vec::new(),
        })
        .unwrap();
}

#[tokio::test]
async fn multipart_completion_recovery_never_confuses_conflict_cleanup_with_success() {
    // Cover conflict cleanup after success, retry, cancellation and crash,
    // plus lost-response recovery for an upload without a known conflict.
    let no_retries = RetryPolicy {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        ..RetryPolicy::default()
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
        let (src, dst, _dir, store) = multipart_setup();
        let job_id = JobId(44);
        save_running_job(&store, job_id.clone(), "conditional completion recovery");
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
        let store = Arc::new(JobStore::open(&_dir.path().join("jobs.sqlite3")).unwrap());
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
    save_running_job(&store, job_id.clone(), "multipart recovery abort retry");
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
        ..RetryPolicy::default()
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
        save_running_job(&store, job_id.clone(), "list recovery");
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
                    ..RetryPolicy::default()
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
        ..RetryPolicy::default()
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
        save_running_job(
            &store,
            job_id.clone(),
            "cancellable multipart recovery probe",
        );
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
async fn conditional_multipart_move_rechecks_the_committed_destination() {
    let mut source = MockBackend::new("s3:source", false);
    source.conditional_trash_etag = Some(std::sync::Mutex::new(Some(r#""source""#.into())));
    let contents = vec![5; crate::chunked::CHUNKED_RANGE_MIN_BYTES as usize];
    source.put("source.bin", &contents);
    let mut destination = MockBackend::new("s3-multipart:destination", false);
    destination.can_verify_move_destination_current = true;
    let (src, dst, _directory, store) = multipart_setup();
    let job_id = JobId(97);
    save_running_job(&store, job_id.clone(), "conditional multipart move");
    let (progress_tx, _progress_rx) = watch::channel(ProgressInfo::single_file(
        0,
        Some(contents.len() as u64),
        false,
    ));
    let context = ResumableTransferContext {
        job_store: Arc::clone(&store),
        job_id,
        entry_index: 0,
    };

    let result = execute_copy_delete_move(
        &source,
        &src,
        &destination,
        &dst,
        &progress_tx,
        MoveCopyOptions {
            resumable: Some(&context),
            ..MoveCopyOptions::default()
        },
    )
    .await
    .expect("multipart Move verifies the exact destination before cleanup");

    assert!(source.get("source.bin").is_none());
    assert_eq!(destination.get("destination.bin"), Some(contents));
    assert_eq!(destination.created_multipart_uploads(), 1);
    assert_eq!(destination.stream_write_count(), 0);
    assert_eq!(
        result
            .destination
            .as_ref()
            .map(|object| object.display_path.as_str()),
        Some("destination.bin")
    );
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
        let (src, dst, _dir, store) = multipart_setup();
        let job_id = JobId(93);
        save_running_job(&store, job_id.clone(), "move competitor");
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
            ..RetryPolicy::default()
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
        let (src, dst, _dir, store) = multipart_setup();
        let job_id = JobId(94);
        save_running_job(&store, job_id.clone(), "move exact");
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
            ..RetryPolicy::default()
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
        let (src, dst, _dir, store) = multipart_setup();
        let job_id = JobId(95);
        save_running_job(&store, job_id.clone(), "move cleanup failure");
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
            ..RetryPolicy::default()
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
        save_running_job(&store, job_id.clone(), "stale multipart retirement");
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
                    ..RetryPolicy::default()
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
async fn canceled_upload_retires_on_reconnect_without_resuming() {
    use iris_jobstore::repository::UploadCleanup;
    let f = StaleMultipartFixture::new(JobId(94)).await;
    let pending = || {
        f.store
            .finished_uploads(UploadCleanup::Backend(
                f.stale.destination.key.backend_id.0.clone(),
            ))
            .unwrap()
    };
    assert!(pending().is_empty());
    f.store
        .update_job_state(&f.job_id, &JobState::Canceled, "now")
        .unwrap();
    assert!(f
        .store
        .finished_uploads(UploadCleanup::Backend("other".into()))
        .unwrap()
        .is_empty());
    let upload = f
        .store
        .finished_uploads(UploadCleanup::Job(f.job_id.clone()))
        .unwrap()
        .pop()
        .unwrap();
    f.destination.fail_next_aborts(1);
    assert!(
        crate::abort_finished_upload(&f.store, &f.destination, &upload)
            .await
            .is_err()
    );
    assert_eq!(pending(), vec![upload.clone()]);
    crate::abort_finished_upload(&f.store, &f.destination, &upload)
        .await
        .unwrap();
    assert!(f.journaled_upload().is_none());
    assert!(f.store.load_job(&f.job_id).unwrap().is_none());
    assert_eq!(f.destination.created_multipart_uploads(), 1);
    assert!(f.source.read_ranges().is_empty());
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
