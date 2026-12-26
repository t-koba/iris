use super::*;
use crate::repository::{PersistedChunkState, PersistedChunkStateRow, PersistedJob, PersistedTask};
use iris_core_domain::types::transfer::{JobId, JobState, TaskId, TaskKind};

fn sample_job() -> PersistedJob {
    PersistedJob {
        id: JobId(1),
        state: JobState::Queued,
        created_at: "2025-01-01T00:00:00Z".into(),
        updated_at: "2025-01-01T00:00:00Z".into(),
        description: "sample".into(),
        retained_move: false,
        tasks: vec![PersistedTask {
            replay_source: None,
            id: TaskId(7),
            job_id: JobId(1),
            kind: TaskKind::Copy,
            state: TaskState::Pending,
            src_backend: Some("local".into()),
            src_stable_id: Some("src".into()),
            src_display_path: Some("/tmp/src".into()),
            dst_backend: Some("local".into()),
            dst_stable_id: Some("dst".into()),
            dst_display_path: Some("/tmp/dst".into()),
            installed_path: None,
            bytes_total: 1024,
            bytes_completed: 0,
            error_message: None,
        }],
    }
}

fn progress(bytes_completed: u64) -> WriteCommand {
    WriteCommand::UpdateTaskProgress {
        task_id: TaskId(7),
        bytes_completed,
    }
}

#[test]
fn only_replace_updates_between_barriers() {
    let job = |state| WriteCommand::UpdateJobState {
        job_id: JobId(1),
        state,
        updated_at: String::new(),
    };
    let (ack, _rx) = mpsc::channel();
    for barrier in [
        WriteCommand::Flush { ack: ack.clone() },
        WriteCommand::SaveJob {
            job: sample_job(),
            ack,
        },
        WriteCommand::Read(Box::new(|_| {})),
        job(JobState::Completed),
        job(JobState::Canceled),
    ] {
        let batch = [
            progress(1),
            job(JobState::Queued),
            progress(2),
            job(JobState::Running),
            barrier,
            progress(3),
            job(JobState::Paused),
            progress(4),
        ];
        assert_eq!(
            batch_keep_mask(&batch),
            [false, false, true, true, true, false, true, true]
        );
    }
}

#[test]
fn invalid_batch_policies_are_rejected() {
    for policy in [
        WriterBatchPolicy {
            window: Duration::ZERO,
            ..WriterBatchPolicy::default()
        },
        WriterBatchPolicy {
            max_commands: 0,
            ..WriterBatchPolicy::default()
        },
        WriterBatchPolicy {
            window: Duration::MAX,
            ..WriterBatchPolicy::default()
        },
    ] {
        assert!(matches!(
            JobStore::open_in_memory_with_policy(policy),
            Err(JobStoreError::Io(error))
                if error.kind() == std::io::ErrorKind::InvalidInput
        ));
    }
}

#[test]
fn batch_collection_caps_continuously_available_commands() {
    let (tx, rx) = mpsc::sync_channel(16);
    for value in 0..16 {
        tx.send(progress(value)).unwrap();
    }
    let policy = WriterBatchPolicy {
        window: Duration::from_millis(10),
        max_commands: 4,
    };
    let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
    assert!(!shutdown);
    assert!(!batch.is_empty());
    assert!(batch.len() <= policy.max_commands);
    let remaining = rx.try_iter().count();
    assert_eq!(batch.len() + remaining, 16);
    assert!(remaining >= 12);
}

#[test]
fn batch_collection_stops_at_shutdown_or_disconnect() {
    let policy = WriterBatchPolicy {
        window: Duration::from_secs(5),
        ..WriterBatchPolicy::default()
    };
    for shutdown_first in [false, true] {
        let (tx, rx) = mpsc::sync_channel(3);
        if !shutdown_first {
            tx.send(progress(1)).unwrap();
        }
        tx.send(WriteCommand::Shutdown).unwrap();
        tx.send(progress(2)).unwrap();
        let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
        assert!(shutdown);
        assert_eq!(batch.len(), if shutdown_first { 1 } else { 2 });
        assert!(matches!(batch.last(), Some(WriteCommand::Shutdown)));
        assert_eq!(rx.try_iter().count(), 1);
    }

    let (tx, rx) = mpsc::sync_channel(2);
    tx.send(progress(1)).unwrap();
    tx.send(progress(2)).unwrap();
    drop(tx);
    let (batch, shutdown) = collect_batch(rx.recv().unwrap(), &rx, policy);
    assert!(shutdown);
    assert_eq!(batch.len(), 2);
}

#[test]
fn flush_is_acknowledged_before_sustained_producer_finishes() {
    let directory = tempfile::tempdir().unwrap();
    let store = JobStore::open_with_policy(
        &directory.path().join("jobs.sqlite3"),
        WriterBatchPolicy {
            window: Duration::from_millis(25),
            // At one update per ms this cannot trigger within the ack bound:
            // the elapsed-time bound, not the size bound, must flush the batch.
            max_commands: 1024,
        },
    )
    .unwrap();
    store.save_job(&sample_job()).unwrap();
    let tx = store.writer.tx.clone();
    let (ack_tx, ack_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let producer = thread::spawn(move || {
        let start = Instant::now();
        tx.send(progress(1)).unwrap();
        tx.send(WriteCommand::Flush { ack: ack_tx }).unwrap();
        let mut value = 1;
        while start.elapsed() < Duration::from_millis(1500) {
            value += 1;
            tx.send(progress(value)).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        done_tx.send(()).unwrap();
        value
    });

    let ack = ack_rx.recv_timeout(Duration::from_millis(500));
    let still_sending = matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    // Join even on failure so no producer outlives the test or its database.
    let final_progress = producer.join().unwrap();
    ack.expect("flush ack within 500 ms of a 1500 ms producer run")
        .expect("successful flush");
    assert!(still_sending, "flush must not wait for producer idle");
    store.flush().unwrap();
    let loaded = store.load_job(&JobId(1)).unwrap().unwrap();
    assert_eq!(loaded.tasks[0].bytes_completed, final_progress);
}

#[test]
fn volatile_store_refuses_move_recovery() {
    let store = JobStore::open_in_memory().unwrap();
    let intent = crate::repository::tests::recovery(&std::env::temp_dir(), "a");
    assert!(store.insert_move_recovery(&intent).is_err());
    assert!(store.move_recoveries(None, 1).is_err());
    assert!(store.move_recovery_referenced(1, 3).is_err());
    assert!(store.remove_move_recovery(&intent, ()).is_err());
}

#[test]
fn queued_removal_holds_guard_past_caller_disconnect_until_commit() {
    struct Probe {
        reader: JobStoreRepository,
        id: String,
        dropped: mpsc::Sender<bool>,
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            let removed = self.reader.move_recovery(&self.id).unwrap().is_none();
            self.dropped.send(removed).unwrap();
        }
    }

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&db).unwrap();
    let intent = crate::repository::tests::recovery(root.path(), "b");
    repo.insert_move_recovery(&intent).unwrap();
    let (dropped, observed) = mpsc::channel();
    let guard = Box::new(Probe {
        reader: JobStoreRepository::open(&db).unwrap(),
        id: intent.recovery_id.clone(),
        dropped,
    });
    let (tx, rx) = mpsc::sync_channel(1);
    let (ack, caller) = mpsc::channel();
    tx.send(WriteCommand::RemoveMoveRecovery { intent, guard, ack })
        .unwrap();
    // Model an expired reply timeout before the writer takes the command.
    drop(caller);
    assert_eq!(observed.try_recv(), Err(mpsc::TryRecvError::Empty));
    apply_command(&repo, rx.recv().unwrap()).unwrap();
    assert!(observed.try_recv().unwrap(), "guard dropped before commit");
}

#[test]
fn recovery_acknowledges_durable_exact_changes() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let intent = crate::repository::tests::recovery(root.path(), "b");
    let store = JobStore::open(&db).unwrap();
    store.insert_move_recovery(&intent).unwrap();
    assert!(store.insert_move_recovery(&intent).is_err());
    drop(store);

    let store = JobStore::open(&db).unwrap();
    let mut stale = intent.clone();
    stale.source -= 1;
    assert!(store.remove_move_recovery(&stale, ()).is_err());
    assert!(store.move_recoveries(Some("a"), 1).unwrap() == [intent.clone()]);
    assert!(store.move_recoveries(Some("b"), 1).unwrap().is_empty());
    store.remove_move_recovery(&intent, ()).unwrap();
    assert!(JobStore::open(&db)
        .unwrap()
        .move_recoveries(None, 1)
        .unwrap()
        .is_empty());
}

#[test]
fn disk_reader_sees_only_committed_jobs_and_never_initializes_storage() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let store = JobStore::open(&db).unwrap();
    let job = sample_job();
    store.save_job(&job).unwrap();
    let mut writer = rusqlite::Connection::open(&db).unwrap();
    let tx = writer.transaction().unwrap();
    tx.execute("UPDATE persisted_jobs SET description = 'changed'", [])
        .unwrap();
    let load = || store.load_job(&job.id);
    assert_eq!(load().unwrap().unwrap().description, job.description);
    let held = JobStoreRepository::open_reader(&db).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        held.load_job(&job.id).unwrap().unwrap().description,
        job.description
    );
    assert_eq!(load().unwrap().unwrap().description, "changed");
    drop(held);

    writer.pragma_update(None, "user_version", 0).unwrap();
    assert!(load().is_err());
    assert_eq!(
        writer
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let missing = root.path().join("missing.sqlite3");
    assert!(JobStoreRepository::open_reader(&missing).is_err());
    assert!(!missing.exists());
}

#[test]
fn volatile_jobs_are_isolated() {
    for store in [
        JobStore::open_in_memory().unwrap(),
        JobStore::open(Path::new(":memory:")).unwrap(),
        JobStore::open(Path::new("")).unwrap(),
    ] {
        assert!(!store.is_file_backed());
        let job = sample_job();
        store.save_job(&job).expect("save job");
        store
            .update_task_progress(&TaskId(7), 512)
            .expect("update progress");
        store.flush().expect("flush writer");

        let loaded = store
            .load_job(&JobId(1))
            .expect("load job")
            .expect("job should exist");
        assert_eq!(loaded.tasks[0].bytes_completed, 512);
    }
    let other = JobStore::open_in_memory().unwrap();
    assert!(other.load_all_incomplete_jobs().unwrap().is_empty());
}

#[test]
fn writer_task_batches_chunk_state_updates() {
    let store = JobStore::open_in_memory().expect("open job store");
    let job = sample_job();
    store.save_job(&job).expect("save job");

    let mut chunk = PersistedChunkStateRow {
        job_id: JobId(1),
        entry_index: 0,
        offset: 0,
        len: 8 * 1024 * 1024,
        state: PersistedChunkState::Running,
        etag: None,
        checksum: None,
    };
    store
        .upsert_chunk_state(&chunk)
        .expect("upsert running chunk");
    chunk.state = PersistedChunkState::Completed;
    chunk.checksum = Some("sha256:done".to_string());
    store
        .upsert_chunk_state(&chunk)
        .expect("upsert completed chunk");
    store.flush().expect("flush writer");

    let chunks = store
        .load_chunk_states(&JobId(1))
        .expect("load chunk states");
    assert_eq!(chunks, vec![chunk]);
}
