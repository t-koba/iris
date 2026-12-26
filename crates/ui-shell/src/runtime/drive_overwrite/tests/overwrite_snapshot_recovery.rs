use super::*;

#[tokio::test]
async fn exact_overwrite_undo_and_redo_keep_the_target_identity() {
    let f = Fixture::new();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    assert_ref(&item.drive_overwrite.as_ref().unwrap().0.target, &f.target);
    f.assert_target(&f.target, AFTER, 1);

    // Redo must use the captured bytes, not the live source.
    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
    f.replay(&item, false).await.unwrap();
    f.assert_target(&f.target, AFTER, 3);
}

#[tokio::test]
async fn cancel_interrupts_a_blocked_snapshot_capture_before_any_write() {
    let fixture = Fixture::new();
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_content_type = "application/vnd.google-apps.document".into();
        drive.source_metadata_size = None;
        drive.source_read_length = None;
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_control = control.clone();
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    source_read_notify.notified().await;
    control.cancel();
    assert_eq!(task.await.unwrap().unwrap_err(), "transfer canceled");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
}

#[tokio::test]
async fn unknown_length_workspace_export_source_is_staged_before_overwrite() {
    let f = Fixture::new();
    {
        let mut state = lock(&f.drive.0);
        state.source_content_type = "application/vnd.google-apps.document".into();
        state.source_metadata_size = None;
        state.source_read_length = None;
    }

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn undo_refuses_changed_bytes_before_writing() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("bytes no longer match"), "{error}");
    f.assert_target(&f.target, CHANGED, 1);
}

#[tokio::test]
async fn undo_refuses_a_different_stable_id_even_with_matching_bytes() {
    let f = Fixture::new();
    let (_, item) = f.overwrite().await.unwrap();
    let mut replacement = f.target.clone();
    replacement.key.stable_id = StableId("replacement-id".into());
    lock(&f.drive.0).target.object = replacement.clone();

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(
        error.contains("file identity changed") || error.contains("not found"),
        "{error}"
    );
    f.assert_target(&replacement, AFTER, 1);
}

#[tokio::test]
async fn a_committed_write_with_a_lost_acknowledgement_is_applied_once() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::AfterCommit;

    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 2);
}

#[tokio::test]
async fn a_new_transfer_reconciles_an_abandoned_write_and_captures_current_source() {
    for (fault, before) in [
        (WriteFault::BeforeCommitUnreadable, BEFORE),
        (WriteFault::AfterCommitUnreadable, AFTER),
    ] {
        let fixture = Fixture::new();
        lock(&fixture.drive.0).write_fault = fault;
        let first_evidence = DestinationWriteEvidence::default();
        assert!(fixture
            .overwrite_with_evidence(&first_evidence)
            .await
            .is_err());
        assert_eq!(
            first_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture
            .recovery()
            .is_some_and(|recovery| recovery.uncertain));

        {
            let mut drive = lock(&fixture.drive.0);
            drive.source.bytes = CHANGED.to_vec();
            drive.target_read_fault = None;
        }
        let second_evidence = DestinationWriteEvidence::default();
        let (bytes, item) = fixture
            .overwrite_for_transfer((JobId(2), 0), &second_evidence, &TransferControl::default())
            .await
            .unwrap();

        assert_eq!(bytes, CHANGED.len() as u64);
        assert_eq!(
            item.drive_overwrite.as_ref().unwrap().0.before.len(),
            before.len() as u64
        );
        assert_eq!(
            second_evidence.current(),
            TransferWriteOutcome::MayHaveWritten
        );
        assert!(fixture.recovery().is_none());
        fixture.assert_target(&fixture.target, CHANGED, 2);
    }
}

#[tokio::test]
async fn a_target_change_during_fresh_capture_keeps_the_old_recovery() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    {
        let mut drive = lock(&fixture.drive.0);
        drive.source.bytes = CHANGED.to_vec();
        drive.target_read_fault = None;
        drive.mutate_target_after_source_read = true;
    }

    let evidence = DestinationWriteEvidence::default();
    let error = fixture
        .overwrite_for_transfer((JobId(2), 0), &evidence, &TransferControl::default())
        .await
        .unwrap_err();

    assert!(error.contains("captured Drive target"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain && recovery.transfer == Some(TRANSFER)));
    fixture.assert_target(&fixture.target, RACED, 1);
}

#[tokio::test]
async fn a_new_transfer_keeps_uncertain_recovery_when_target_matches_neither_snapshot() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    {
        let mut drive = lock(&fixture.drive.0);
        drive.target.bytes = CHANGED.to_vec();
        drive.target_read_fault = None;
        drive.source.bytes = b"new payload".to_vec();
    }
    let evidence = DestinationWriteEvidence::default();
    let error = fixture
        .overwrite_for_transfer((JobId(2), 0), &evidence, &TransferControl::default())
        .await
        .unwrap_err();

    assert!(error.contains("neither retained snapshot"));
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, CHANGED, 1);
}

#[tokio::test]
async fn cancel_at_post_eof_source_identity_keeps_previous_uncertain_recovery() {
    let fixture = Fixture::new();
    lock(&fixture.drive.0).write_fault = WriteFault::AfterCommitUnreadable;
    assert!(fixture.overwrite().await.is_err());
    let previous = fixture.recovery().unwrap();
    assert!(previous.uncertain);
    lock(&fixture.drive.0).target_read_fault = None;
    let entered = fixture.block_post_eof_source_identity();
    let control = TransferControl::default();
    let evidence = DestinationWriteEvidence::default();
    let overwrite = fixture.overwrite_for_transfer((JobId(2), 0), &evidence, &control);
    tokio::pin!(overwrite);

    tokio::select! {
        result = &mut overwrite => panic!("overwrite returned before the probe blocked: {:?}", result.err()),
        probe = tokio::time::timeout(PROBE_TIMEOUT, entered.notified()) =>
            probe.expect("source identity probe did not block after EOF"),
    }
    control.cancel();
    let error = tokio::time::timeout(PROBE_TIMEOUT, &mut overwrite)
        .await
        .expect("cancellation did not interrupt the post-EOF identity probe")
        .unwrap_err();
    assert_eq!(error, "transfer canceled");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    let retained = fixture.recovery().unwrap();
    assert!(retained.uncertain && retained.transfer == Some(TRANSFER));
    assert_eq!(retained.overwrite, previous.overwrite);
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn pause_restarts_post_eof_identity_without_recapturing_source_bytes() {
    let fixture = Fixture::new();
    let entered = fixture.block_post_eof_source_identity();
    let control = TransferControl::default();
    let evidence = DestinationWriteEvidence::default();
    let overwrite = fixture.overwrite_with_control(&evidence, &control);
    tokio::pin!(overwrite);

    tokio::select! {
        result = &mut overwrite => panic!("overwrite returned before the probe blocked: {:?}", result.err()),
        probe = tokio::time::timeout(PROBE_TIMEOUT, entered.notified()) =>
            probe.expect("source identity probe did not block after EOF"),
    }
    control.pause();
    // Reopening the source now would produce a stream that never yields bytes.
    lock(&fixture.drive.0).source_read_blocks = true;
    tokio::select! {
        biased;
        result = &mut overwrite => panic!("overwrite returned while paused: {:?}", result.err()),
        () = std::future::ready(()) => {}
    }
    fixture.assert_target(&fixture.target, BEFORE, 0);
    control.resume();
    tokio::time::timeout(PROBE_TIMEOUT, &mut overwrite)
        .await
        .expect("resume did not retry the post-EOF probe using the staged bytes")
        .unwrap();
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn cancel_during_ambiguous_reconciliation_keeps_recovery_snapshots() {
    let fixture = Arc::new(Fixture::new());
    let target_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.write_fault = WriteFault::AfterCommitReadBlocks;
        drive.target_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let task = tokio::spawn(async move {
        task_fixture
            .overwrite_with_control(&task_evidence, &task_control)
            .await
    });

    target_read_notify.notified().await;
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"));
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    assert!(fixture
        .recovery()
        .is_some_and(|recovery| recovery.uncertain));
    fixture.assert_target(&fixture.target, AFTER, 1);
}

#[tokio::test]
async fn an_unchanged_failed_write_keeps_snapshots_for_retry() {
    let f = Fixture::new();
    lock(&f.drive.0).write_fault = WriteFault::BeforeCommit;

    let evidence = DestinationWriteEvidence::default();
    let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
    assert!(error.contains("synthetic write timeout"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    f.assert_target(&f.target, BEFORE, 1);
    let paths = {
        let saved = f
            .recovery()
            .expect("failed transfer should retain recovery");
        assert!(!saved.uncertain);
        let change = &saved.overwrite.0;
        [
            change.before.test_path().to_owned(),
            change.after.test_path().to_owned(),
        ]
    };
    assert!(paths.iter().all(|path| path.is_file()));

    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    let (bytes, item) = f.overwrite().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 2);
    assert!(f.recovery().is_none());
    assert!(paths.iter().all(|path| path.is_file()));
    drop(item);
    assert!(paths.iter().all(|path| !path.exists()));
}

#[tokio::test]
async fn malformed_or_truncated_target_capture_leaves_the_target_untouched() {
    let f = Fixture::new();
    for (fault, message) in [
        (
            ReadFault::WrongLengthHeader,
            "full stream matching the file size",
        ),
        (
            ReadFault::Truncated,
            "stream did not match its declared size",
        ),
    ] {
        lock(&f.drive.0).target_read_fault = Some(fault);
        let evidence = DestinationWriteEvidence::default();
        let error = f.overwrite_with_evidence(&evidence).await.unwrap_err();
        assert!(error.contains(message), "{error}");
        assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
        f.assert_target(&f.target, BEFORE, 0);
        assert!(f.recovery().is_none());
    }
}

#[tokio::test]
async fn snapshot_files_follow_undo_history_eviction_and_redo_clearing() {
    async fn snapshot_pair(fixture: &Fixture) -> (DriveOverwrite, [PathBuf; 2]) {
        let store = lock(&fixture.runtime.drive_overwrites.store)
            .as_ref()
            .unwrap()
            .clone();
        let before = store.capture(BEFORE).await.unwrap();
        let after = store.capture(AFTER).await.unwrap();
        let paths = [before.test_path().to_owned(), after.test_path().to_owned()];
        let overwrite = DriveOverwrite(Arc::new(Change {
            source: fixture.source.clone(),
            target: fixture.target.clone(),
            before,
            after,
            before_mtime: None,
            after_mtime: None,
            is_move: false,
            source_etag: None,
            recreated_source: Mutex::new(None),
        }));
        (overwrite, paths)
    }

    fn operation(
        source: &ObjectRef,
        target: &ObjectRef,
        overwrite: Option<DriveOverwrite>,
    ) -> UndoableOp {
        UndoableOp {
            kind: if overwrite.is_some() {
                UndoOpKind::DriveOverwrite
            } else {
                UndoOpKind::Copy
            },
            items: vec![UndoItem {
                source_path: PathBuf::from(&source.display_path),
                destination_path: PathBuf::from(&target.display_path),
                size: None,
                mtime: None,
                source_size: None,
                source_mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: overwrite,
                drive_transfer_move: None,
                exact_move: None,
                install_receipt: None,
            }],
            performed_at: SystemTime::UNIX_EPOCH,
        }
    }

    let fixture = Fixture::new();
    let mut journal = UndoJournal::with_limit(1);

    let (overwrite, redo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(redo_paths.iter().all(|path| path.is_file()));
    let redo_op = journal.pop_undo().unwrap();
    journal.push_redo(redo_op);
    assert!(redo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(redo_paths.iter().all(|path| !path.exists()));

    let (overwrite, undo_paths) = snapshot_pair(&fixture).await;
    journal.record(operation(&fixture.source, &fixture.target, Some(overwrite)));
    assert!(undo_paths.iter().all(|path| path.is_file()));
    journal.record(operation(&fixture.source, &fixture.target, None));
    assert!(undo_paths.iter().all(|path| !path.exists()));
}
