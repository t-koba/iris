use super::*;

fn make_test_job() -> PersistedJob {
    PersistedJob {
        id: JobId(1),
        state: JobState::Running,
        created_at: "2026-03-20T10:00:00Z".to_string(),
        updated_at: "2026-03-20T10:01:00Z".to_string(),
        description: "Copy 10 files from local to NAS".to_string(),
        retained_move: false,
        tasks: vec![
            PersistedTask {
                replay_source: None,
                id: TaskId(1),
                job_id: JobId(1),
                kind: TaskKind::Copy,
                state: TaskState::Completed,
                src_backend: Some("local-1".to_string()),
                src_stable_id: Some("inode-100".to_string()),
                src_display_path: Some("/src/a.jpg".to_string()),
                dst_backend: Some("nas-1".to_string()),
                dst_stable_id: Some("inode-200".to_string()),
                dst_display_path: Some("/dst/a.jpg".to_string()),
                installed_path: None,
                bytes_total: 1024,
                bytes_completed: 1024,
                error_message: None,
            },
            PersistedTask {
                replay_source: None,
                id: TaskId(2),
                job_id: JobId(1),
                kind: TaskKind::VerifyLight,
                state: TaskState::Pending,
                src_backend: Some("local-1".to_string()),
                src_stable_id: Some("inode-100".to_string()),
                src_display_path: Some("/src/a.jpg".to_string()),
                dst_backend: Some("nas-1".to_string()),
                dst_stable_id: Some("inode-200".to_string()),
                dst_display_path: Some("/dst/a.jpg".to_string()),
                installed_path: None,
                bytes_total: 0,
                bytes_completed: 0,
                error_message: None,
            },
        ],
    }
}

pub(crate) fn recovery(root: &Path, id: &str) -> MoveRecovery {
    use iris_platform_integration::staging::encode_path;
    #[cfg(unix)]
    let name = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"original-\xff");
    #[cfg(windows)]
    let name = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]);
    MoveRecovery {
        recovery_id: id.into(),
        original_path: encode_path(&root.join(name)),
        retained_path: encode_path(&root.join("recovery").join(id)),
        volume: 1,
        original_parent: 2,
        recovery_parent: 3,
        source: u64::MAX,
    }
}

#[test]
fn recovery_survives_rejected_schema_versions() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&db).unwrap();
    let intent = recovery(root.path(), "a");
    repo.insert_move_recovery(&intent).unwrap();
    let version = |conn: &Connection| -> i64 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    };
    let expected = version(&repo.conn);
    drop(repo);
    for incompatible in [expected + 1, 0] {
        let conn = Connection::open(&db).unwrap();
        conn.pragma_update(None, "user_version", incompatible)
            .unwrap();
        assert!(JobStoreRepository::open(&db).is_err());
        assert_eq!(version(&conn), incompatible);
        conn.pragma_update(None, "user_version", expected).unwrap();
        drop(conn);
        let repo = JobStoreRepository::open(&db).unwrap();
        assert!(repo.move_recoveries(None, 1).unwrap() == std::slice::from_ref(&intent));
    }
}

#[test]
fn recovery_survives_job_deletion_and_pages_across_resolution() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&db).unwrap();
    let mut job = make_test_job();
    repo.save_job(&job).unwrap();
    let a = recovery(root.path(), "a");
    let b = recovery(root.path(), "b");
    repo.insert_move_recovery(&b).unwrap();
    repo.insert_move_recovery(&a).unwrap();
    let mut collision = recovery(root.path(), "c");
    collision.recovery_id = a.recovery_id.clone();
    assert!(repo.insert_move_recovery(&collision).is_err());
    collision.recovery_id = "c".into();
    collision.retained_path = a.retained_path.clone();
    assert!(repo.insert_move_recovery(&collision).is_err());
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    job.state = JobState::Completed;
    repo.save_job(&job).unwrap();
    drop(repo);

    let repo = JobStoreRepository::open(&db).unwrap();
    assert!(repo.load_job(&job.id).unwrap().is_none());
    let first = repo.move_recoveries(None, 1).unwrap();
    assert!(first == [a.clone()]);
    let mut stale = a.clone();
    stale.source -= 1;
    assert!(repo.remove_move_recovery(&stale).is_err());
    repo.remove_move_recovery(&a).unwrap();
    assert!(repo.remove_move_recovery(&a).is_err());
    assert!(
        repo.move_recoveries(Some(&first[0].recovery_id), 1)
            .unwrap()
            == [b]
    );
    assert!(repo.move_recoveries(Some("b"), 1).unwrap().is_empty());
}

#[test]
fn recovery_reference_query_reports_keyed_matches() {
    let root = tempfile::tempdir().unwrap();
    // Without a durable journal the keyed lookup fails closed, like paging.
    assert!(JobStoreRepository::open_in_memory()
        .unwrap()
        .move_recovery_referenced(1, 3)
        .is_err());
    let db = root.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&db).unwrap();
    assert!(!repo.move_recovery_referenced(1, 3).unwrap());
    let a = recovery(root.path(), "a");
    repo.insert_move_recovery(&a).unwrap();
    assert!(repo.move_recovery_referenced(1, 3).unwrap());
    // The same parent index on another volume is a different directory,
    // and so is another parent index on the same volume.
    assert!(!repo.move_recovery_referenced(2, 3).unwrap());
    assert!(!repo.move_recovery_referenced(1, 2).unwrap());
    // Unsigned identity bits round-trip through the signed columns.
    let mut wide = recovery(root.path(), "wide");
    wide.volume = u64::MAX;
    repo.insert_move_recovery(&wide).unwrap();
    assert!(repo.move_recovery_referenced(u64::MAX, 3).unwrap());
    assert!(!repo.move_recovery_referenced(u64::MAX, 2).unwrap());
    // A second row under the same parent keeps the reference after `a`.
    let b = recovery(root.path(), "b");
    repo.insert_move_recovery(&b).unwrap();
    repo.remove_move_recovery(&a).unwrap();
    assert!(repo.move_recovery_referenced(1, 3).unwrap());
    repo.remove_move_recovery(&b).unwrap();
    repo.remove_move_recovery(&wide).unwrap();
    assert!(!repo.move_recovery_referenced(1, 3).unwrap());
    assert!(!repo.move_recovery_referenced(u64::MAX, 3).unwrap());
}

#[test]
fn recovery_rejects_fallback_and_invalid_intents() {
    let root = tempfile::tempdir().unwrap();
    let mut intent = recovery(root.path(), "a");
    for repo in [
        JobStoreRepository::open_in_memory().unwrap(),
        JobStoreRepository::open(Path::new("")).unwrap(),
    ] {
        assert!(repo.insert_move_recovery(&intent).is_err());
        assert!(repo.move_recoveries(None, 1).is_err());
        assert!(repo.remove_move_recovery(&intent).is_err());
    }
    let repo = JobStoreRepository::open(&root.path().join("jobs.sqlite3")).unwrap();
    repo.insert_move_recovery(&intent).unwrap();
    repo.conn
        .execute("UPDATE move_recoveries SET source = 0", [])
        .unwrap();
    assert!(repo.move_recoveries(None, 1).is_err());
    intent = recovery(root.path(), "b");
    intent.original_path = iris_platform_integration::staging::encode_path(Path::new("relative"));
    assert!(repo.insert_move_recovery(&intent).is_err());
    intent.original_path.clear();
    assert!(repo.insert_move_recovery(&intent).is_err());
}

#[test]
fn range_creation_failure_and_stale_cleanup_do_not_strand_or_replace_sessions() {
    use iris_platform_integration::staging::encode_path;
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stage");
    let mut session = PersistedRangeSession {
        file_identity: None,
        job_id: job.id.clone(),
        entry_index: 0,
        session_id: "a".into(),
        binding: "bound".into(),
        staging_path: encode_path(&path),
        total_len: u64::MAX,
    };
    // A real partial create: intent and data are created, but this length
    // cannot be allocated by the local filesystem API.
    assert!(repo.save_range_session(&session).is_err());
    assert!(!path.exists());
    assert!(repo.load_range_session(&job.id, 0).unwrap().is_none());
    session.total_len = 4;
    repo.save_range_session(&session).unwrap();
    let mut stale = session.clone();
    stale.session_id = "b".into();
    assert!(repo.discard_range_session(&stale).is_err());
    assert!(path.join("data").exists());
    assert_eq!(
        repo.load_range_session(&job.id, 0).unwrap(),
        Some(session.clone())
    );
    repo.discard_range_session(&session).unwrap();
    assert!(!path.exists());
}

#[test]
fn range_identity_migration_cas_and_interrupted_cleanup_preserve_proof() {
    use iris_platform_integration::staging::{encode_path, OwnedStage};
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let stage_path = root.path().join("stage");
    let repo = JobStoreRepository::open(&db).unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();
    let mut session = PersistedRangeSession {
        job_id: job.id.clone(),
        entry_index: 0,
        session_id: "session".into(),
        binding: "job-entry-source-destination-layout".into(),
        staging_path: encode_path(&stage_path),
        total_len: 4,
        file_identity: None,
    };
    repo.save_range_session(&session).unwrap();
    // A v1 store predating the additive proof fields retains its jobs and
    // journal; normal stage validation still gates installation.
    repo.conn
        .execute_batch(
            "ALTER TABLE persisted_range_sessions DROP COLUMN checksum_barrier_generation;
             ALTER TABLE persisted_range_sessions DROP COLUMN file_identity;",
        )
        .unwrap();
    drop(repo);
    let repo = JobStoreRepository::open(&db).unwrap();
    assert_eq!(
        repo.load_range_session(&job.id, 0).unwrap(),
        Some(session.clone())
    );
    let generation: i64 = repo
        .conn
        .query_row(
            "SELECT checksum_barrier_generation FROM persisted_range_sessions
             WHERE job_id = ?1 AND entry_index = ?2",
            rusqlite::params![job.id.0 as i64, session.entry_index as i64],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(generation, 0);
    assert_eq!(
        repo.load_job(&job.id).unwrap().unwrap().tasks.len(),
        job.tasks.len()
    );
    let stage = OwnedStage::reopen(&stage_path, &session.binding, 4).unwrap();
    let identity = stage.file_identity().unwrap();
    let mut stale = session.clone();
    stale.binding = "other".into();
    assert!(repo.bind_range_file_identity(&stale, &identity).is_err());
    repo.bind_range_file_identity(&session, &identity).unwrap();
    assert!(repo.bind_range_file_identity(&session, &identity).is_err());
    session.file_identity = Some(identity.clone());
    repo.bind_range_file_identity(&session, &identity).unwrap();
    assert!(repo.bind_range_file_identity(&session, "[0,0]").is_err());
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    std::fs::rename(stage.path(), root.path().join("final")).unwrap();
    drop(stage);
    // Simulate the first deletion in filesystem cleanup, before SQLite's
    // session/chunk deletion commits. Installation proof stays in the journal.
    std::fs::remove_file(stage_path.join("identity")).unwrap();
    drop(repo);
    let repo = JobStoreRepository::open(&db).unwrap();
    assert_eq!(
        repo.load_range_session(&job.id, 0).unwrap(),
        Some(session.clone())
    );
    repo.discard_range_session(&session).unwrap();
    assert!(repo.load_range_session(&job.id, 0).unwrap().is_none());
    assert!(!stage_path.exists());
    assert_eq!(std::fs::read(root.path().join("final")).unwrap(), [0; 4]);
}

#[test]
fn test_save_and_load_job() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();

    repo.save_job(&job).unwrap();
    let loaded = repo.load_job(&JobId(1)).unwrap().unwrap();
    assert_eq!(loaded.description, "Copy 10 files from local to NAS");
    assert_eq!(loaded.tasks.len(), 2);
    assert_eq!(loaded.tasks[0].state, TaskState::Completed);
    assert_eq!(loaded.tasks[1].state, TaskState::Pending);
    assert_eq!(
        loaded.tasks[0].src_display_path.as_deref(),
        Some("/src/a.jpg")
    );
    assert_eq!(
        loaded.tasks[0].dst_display_path.as_deref(),
        Some("/dst/a.jpg")
    );
}

#[test]
fn retained_move_round_trips_and_legacy_rows_default_to_false() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let mut job = make_test_job();
    job.retained_move = true;
    repo.save_job(&job).unwrap();
    assert!(repo.load_job(&job.id).unwrap().unwrap().retained_move);

    // A writer predating the column inserts without it; the default keeps
    // the job an ordinary operation on both load paths.
    let legacy_id = JobId(2);
    repo.conn
        .execute(
            "INSERT INTO persisted_jobs (id, state, created_at, updated_at, description)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                legacy_id.0 as i64,
                job_state_to_str(&JobState::Running),
                "2026-03-20T10:00:00Z",
                "2026-03-20T10:01:00Z",
                "legacy job",
            ],
        )
        .unwrap();
    assert!(!repo.load_job(&legacy_id).unwrap().unwrap().retained_move);
    let incomplete = repo.load_all_incomplete_jobs().unwrap();
    assert_eq!(incomplete.len(), 2);
    let retained = incomplete
        .iter()
        .find(|loaded| loaded.id == job.id)
        .expect("retained job");
    assert!(retained.retained_move);
    let legacy = incomplete
        .iter()
        .find(|loaded| loaded.id == legacy_id)
        .expect("legacy job");
    assert!(!legacy.retained_move);
}

#[test]
fn test_load_incomplete_jobs() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();

    let mut completed_job = make_test_job();
    completed_job.id = JobId(2);

    completed_job.tasks[0].id = TaskId(3);
    completed_job.tasks[0].job_id = JobId(2);
    completed_job.tasks[1].id = TaskId(4);
    completed_job.tasks[1].job_id = JobId(2);
    repo.save_job(&completed_job).unwrap();
    repo.update_job_state(&completed_job.id, &JobState::Completed, "now")
        .unwrap();
    assert_eq!(repo.job_ids().unwrap(), vec![(job.id.clone(), false)]);

    let incomplete = repo.load_all_incomplete_jobs().unwrap();
    assert_eq!(incomplete.len(), 1);
    assert_eq!(incomplete[0].id, JobId(1));
}

#[test]
fn test_update_task_progress() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();

    repo.update_task_progress(&TaskId(1), 512).unwrap();
    let loaded = repo.load_job(&JobId(1)).unwrap().unwrap();
    assert_eq!(loaded.tasks[0].bytes_completed, 512);
}

#[test]
fn test_update_task_state() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();

    repo.update_task_state(&TaskId(2), &TaskState::Failed, Some("disk full"))
        .unwrap();
    let loaded = repo.load_job(&JobId(1)).unwrap().unwrap();
    assert_eq!(loaded.tasks[1].state, TaskState::Failed);
    assert_eq!(loaded.tasks[1].error_message.as_deref(), Some("disk full"));
}

#[test]
fn installed_path_migrates_and_is_stored_on_completion() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&db).unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();

    // A v1 store predating the column keeps its jobs; legacy completions have
    // no evidence of which sibling was installed.
    repo.conn
        .execute_batch("ALTER TABLE persisted_tasks DROP COLUMN installed_path;")
        .unwrap();
    drop(repo);
    let repo = JobStoreRepository::open(&db).unwrap();
    let loaded = repo.load_job(&job.id).unwrap().unwrap();
    assert_eq!(loaded.tasks[0].state, TaskState::Completed);
    assert_eq!(loaded.tasks[0].installed_path, None);

    // A non-completion update never turns the requested path into evidence.
    repo.update_task_state_with_installed_path(
        &TaskId(1),
        &TaskState::Running,
        None,
        Some("/dst/a.jpg"),
    )
    .unwrap();
    assert_eq!(
        repo.load_job(&job.id).unwrap().unwrap().tasks[0].installed_path,
        None
    );

    // Completion persists the exact installed path, including a numbered
    // sibling and an ordinary path equal to the requested destination.
    repo.update_task_state_with_installed_path(
        &TaskId(1),
        &TaskState::Completed,
        None,
        Some("/dst/a (1).jpg"),
    )
    .unwrap();
    repo.update_task_state_with_installed_path(
        &TaskId(2),
        &TaskState::Completed,
        None,
        Some("/dst/b.jpg"),
    )
    .unwrap();
    let reopened = JobStoreRepository::open(&db).unwrap();
    let tasks = reopened.load_job(&job.id).unwrap().unwrap().tasks;
    assert_eq!(tasks[0].installed_path.as_deref(), Some("/dst/a (1).jpg"));
    assert_eq!(tasks[1].installed_path.as_deref(), Some("/dst/b.jpg"));

    // Re-saving a stale task snapshot must not discard recorded proof.
    let mut stale = loaded;
    stale.tasks[0].installed_path = None;
    reopened.save_job(&stale).unwrap();
    assert_eq!(
        reopened.load_job(&job.id).unwrap().unwrap().tasks[0]
            .installed_path
            .as_deref(),
        Some("/dst/a (1).jpg")
    );
}

#[test]
fn range_checksum_barrier_commits_exact_session_with_full_sync() {
    use iris_platform_integration::staging::encode_path;

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let stage_path = root.path().join("stage");
    let repo = JobStoreRepository::open(&db).unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();
    let session = PersistedRangeSession {
        job_id: job.id.clone(),
        entry_index: 0,
        session_id: "durable-session".into(),
        binding: "source-and-destination-binding".into(),
        staging_path: encode_path(&stage_path),
        total_len: 8,
        file_identity: None,
    };
    repo.save_range_session(&session).unwrap();
    let ranges = [(0, 4), (4, 4)];
    let etag = format!("stage:{}", session.session_id);
    for (offset, len) in ranges {
        repo.upsert_chunk_state(&PersistedChunkStateRow {
            job_id: job.id.clone(),
            entry_index: session.entry_index,
            offset,
            len,
            state: PersistedChunkState::Completed,
            etag: Some(etag.clone()),
            checksum: Some("a".repeat(64)),
        })
        .unwrap();
    }
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );

    repo.persist_range_chunk_checksums(&session, &ranges)
        .unwrap();
    repo.persist_range_chunk_checksums(&session, &ranges)
        .unwrap();
    let generation: i64 = repo
        .conn
        .query_row(
            "SELECT checksum_barrier_generation FROM persisted_range_sessions
             WHERE job_id = ?1 AND entry_index = ?2",
            rusqlite::params![job.id.0 as i64, session.entry_index as i64],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(generation, 2);
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(repo);

    let reopened = JobStoreRepository::open(&db).unwrap();
    let generation: i64 = reopened
        .conn
        .query_row(
            "SELECT checksum_barrier_generation FROM persisted_range_sessions
             WHERE job_id = ?1 AND entry_index = ?2",
            rusqlite::params![job.id.0 as i64, session.entry_index as i64],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(generation, 2);
    let chunks = reopened.load_chunk_states(&job.id).unwrap();
    let expected_checksum = "a".repeat(64);
    assert_eq!(chunks.len(), ranges.len());
    assert!(chunks.iter().all(|chunk| {
        chunk.state == PersistedChunkState::Completed
            && chunk.etag.as_deref() == Some(etag.as_str())
            && chunk.checksum.as_deref() == Some(expected_checksum.as_str())
    }));
}

#[test]
fn range_checksum_barrier_rejects_incomplete_rows_and_propagates_write_errors() {
    use iris_platform_integration::staging::encode_path;

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("jobs.sqlite3");
    let stage_path = root.path().join("stage");
    let repo = JobStoreRepository::open(&db).unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();
    let session = PersistedRangeSession {
        job_id: job.id.clone(),
        entry_index: 0,
        session_id: "barrier-session".into(),
        binding: "source-and-destination-binding".into(),
        staging_path: encode_path(&stage_path),
        total_len: 8,
        file_identity: None,
    };
    repo.save_range_session(&session).unwrap();
    let ranges = [(0, 4), (4, 4)];
    let etag = format!("stage:{}", session.session_id);
    let mut second = PersistedChunkStateRow {
        job_id: job.id.clone(),
        entry_index: session.entry_index,
        offset: 4,
        len: 4,
        state: PersistedChunkState::Pending,
        etag: Some(etag.clone()),
        checksum: None,
    };
    repo.upsert_chunk_state(&PersistedChunkStateRow {
        job_id: job.id.clone(),
        entry_index: session.entry_index,
        offset: 0,
        len: 4,
        state: PersistedChunkState::Completed,
        etag: Some(etag.clone()),
        checksum: Some("b".repeat(64)),
    })
    .unwrap();
    repo.upsert_chunk_state(&second).unwrap();
    assert!(repo
        .persist_range_chunk_checksums(&session, &ranges)
        .is_err());
    repo.conn
        .execute(
            "DELETE FROM persisted_task_chunks WHERE job_id = ?1 AND entry_index = ?2 AND offset = 4",
            rusqlite::params![job.id.0 as i64, session.entry_index as i64],
        )
        .unwrap();
    assert!(repo
        .persist_range_chunk_checksums(&session, &ranges)
        .is_err());
    repo.upsert_chunk_state(&second).unwrap();
    assert!(repo
        .persist_range_chunk_checksums(&session, &[(0, 3), (4, 5)])
        .is_err());
    let mut stale_session = session.clone();
    stale_session.binding.push('x');
    assert!(repo
        .persist_range_chunk_checksums(&stale_session, &ranges)
        .is_err());
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );

    second.state = PersistedChunkState::Completed;
    second.checksum = Some("bad".into());
    repo.upsert_chunk_state(&second).unwrap();
    assert!(repo
        .persist_range_chunk_checksums(&session, &ranges)
        .is_err());
    second.checksum = Some("c".repeat(64));
    repo.upsert_chunk_state(&second).unwrap();
    repo.conn
        .execute_batch(
            "CREATE TRIGGER fail_range_checksum_barrier
             BEFORE UPDATE OF checksum_barrier_generation ON persisted_range_sessions
             BEGIN SELECT RAISE(ABORT, 'injected checksum barrier failure'); END;",
        )
        .unwrap();
    assert!(repo
        .persist_range_chunk_checksums(&session, &ranges)
        .is_err());
    assert_eq!(
        repo.conn
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    repo.conn
        .execute_batch("DROP TRIGGER fail_range_checksum_barrier;")
        .unwrap();
    repo.persist_range_chunk_checksums(&session, &ranges)
        .unwrap();
}

#[test]
fn test_chunk_state_round_trip_and_update() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let job = make_test_job();
    repo.save_job(&job).unwrap();

    let mut chunk = PersistedChunkStateRow {
        job_id: JobId(1),
        entry_index: 3,
        offset: 8 * 1024 * 1024,
        len: 8 * 1024 * 1024,
        state: PersistedChunkState::Running,
        etag: Some("etag-a".to_string()),
        checksum: None,
    };
    repo.upsert_chunk_state(&chunk).unwrap();

    chunk.state = PersistedChunkState::Completed;
    chunk.checksum = Some("sha256:abc".to_string());
    repo.upsert_chunk_state(&chunk).unwrap();

    let chunks = repo.load_chunk_states(&JobId(1)).unwrap();
    assert_eq!(chunks, vec![chunk]);
}

#[test]
fn test_multipart_upload_round_trip_and_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.sqlite3");
    let repo = JobStoreRepository::open(&path).unwrap();
    repo.save_job(&make_test_job()).unwrap();
    let mut upload = PersistedMultipartUpload {
        job_id: JobId(1),
        entry_index: 3,
        destination_backend: "s3:archive".into(),
        destination_path: "backups/image.bin".into(),
        source_identity: Some("etag:source-etag".into()),
        upload_id: "upload-17".into(),
        total_len: 33,
        part_size: 16,
        cleanup_pending: false,
    };
    repo.save_multipart_upload(&upload).unwrap();
    // Recreate the previous schema with a live upload. Opening must migrate
    // in place rather than rebuilding and orphaning the remote session.
    repo.conn
        .execute_batch("ALTER TABLE persisted_multipart_uploads DROP COLUMN cleanup_pending;")
        .unwrap();
    drop(repo);
    let repo = JobStoreRepository::open(&path).unwrap();
    assert_eq!(
        repo.load_multipart_upload(&JobId(1), 3).unwrap(),
        Some(upload.clone())
    );
    upload.cleanup_pending = true;
    repo.save_multipart_upload(&upload).unwrap();
    repo.update_job_state(&upload.job_id, &JobState::Canceled, "now")
        .unwrap();
    drop(repo);
    let repo = JobStoreRepository::open(&path).unwrap();
    assert_eq!(
        repo.load_multipart_upload(&JobId(1), 3).unwrap(),
        Some(upload)
    );
    assert!(repo.load_all_incomplete_jobs().unwrap().is_empty());
    repo.remove_multipart_upload(&JobId(1), 3, "upload-17")
        .unwrap();
    assert!(repo.job_ids().unwrap().is_empty());
    assert!(repo.load_multipart_upload(&JobId(1), 3).unwrap().is_none());
}

#[test]
fn saving_finished_job_removes_it() {
    let repo = JobStoreRepository::open_in_memory().unwrap();
    let mut job = make_test_job();
    repo.save_job(&job).unwrap();

    job.state = JobState::Completed;
    repo.save_job(&job).unwrap();
    assert!(repo.load_job(&JobId(1)).unwrap().is_none());
}
