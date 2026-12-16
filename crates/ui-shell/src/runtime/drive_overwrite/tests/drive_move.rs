use super::*;

#[tokio::test]
async fn drive_move_with_differing_content_preserves_destination_id_and_deletes_source() {
    let f = Fixture::new();
    let target_before = f.target.clone();
    let (bytes, item) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    let overwrite = item.drive_overwrite.as_ref().unwrap();
    assert!(overwrite.0.is_move);
    assert_ref(&overwrite.0.target, &target_before);
    // Destination ID is preserved, content is the captured source bytes.
    f.assert_target(&target_before, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    // Snapshots are retained by the journal entry.
    assert!(overwrite.0.before.test_path().is_file());
    assert!(overwrite.0.after.test_path().is_file());
}

#[tokio::test]
async fn drive_move_with_same_content_still_uses_snapshot_journal() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.target.bytes = AFTER.to_vec();
    }
    let target_before = f.target.clone();
    let (bytes, item) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    let overwrite = item.drive_overwrite.as_ref().unwrap();
    assert!(overwrite.0.is_move);
    // Same bytes: destination ID still preserved, source removed. The entry is a
    // DriveOverwrite (snapshot journal), never a generic newly-created path.
    f.assert_target(&target_before, AFTER, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_move_rejects_workspace_export_source_before_mutation() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.source_content_type = "application/vnd.google-apps.document".into();
        drive.source_metadata_size = None;
        drive.source_read_length = None;
    }
    let evidence = DestinationWriteEvidence::default();

    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();

    assert!(
        error.contains("binary files") || error.contains("known binary"),
        "{error}"
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_can_use_conditional_cleanup_without_permanent_delete() {
    let f = Fixture::new();
    lock(&f.drive.0).supports_delete = false;
    let (bytes, _) = f.drive_move().await.unwrap();
    assert_eq!(bytes, AFTER.len() as u64);
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_overwrite_refuses_pinned_move_sources_before_writing() {
    let f = Fixture::new();
    lock(&f.drive.0).can_pin_move_source = true;
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert_eq!(
        error,
        f.runtime
            .backend_error_guidance()
            .drive_existing_target_move_unsupported
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_refuses_missing_or_weak_source_etags_before_overwriting() {
    for etag in [None, Some("W/\"weak\"")] {
        let f = Fixture::new();
        lock(&f.drive.0).conditional_trash.as_mut().unwrap().etag = etag;
        let evidence = DestinationWriteEvidence::default();
        let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
        assert!(error.contains("strong ETag"), "{error}");
        assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
        f.assert_target(&f.target, BEFORE, 0);
        f.assert_source(true, AFTER);
        assert!(f.recovery().is_none());
    }
}

#[tokio::test]
async fn drive_move_refuses_permanent_delete_without_conditional_source_removal() {
    let f = Fixture::new();
    {
        let mut drive = lock(&f.drive.0);
        drive.conditional_trash = None;
        drive.supports_delete = true;
    }
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert_eq!(
        error,
        f.runtime
            .backend_error_guidance()
            .drive_existing_target_move_unsupported
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
    f.assert_source(true, AFTER);
    assert!(f.recovery().is_none());
}

#[tokio::test]
async fn drive_move_preserves_source_when_delete_fails() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_fault = true;
    let evidence = DestinationWriteEvidence::default();
    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();
    assert!(
        error.contains("Drive move") || error.contains("not reconciled"),
        "{error}"
    );
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    // Destination was overwritten (exact ID kept) but the source must survive.
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
    // Move recovery survives job cleanup and a new job can take over only after
    // checking the same exact source and one of the retained target snapshots.
    f.runtime
        .drive_overwrites
        .discard_unchanged(&JobId(1), Some(0));
    let saved = f.recovery().expect("move delete failure keeps recovery");
    assert!(saved.overwrite.is_move());
    assert!(!saved.uncertain);
    let (_, item) = f
        .drive_move_for_transfer(
            (JobId(2), 0),
            &DestinationWriteEvidence::default(),
            &TransferControl::default(),
        )
        .await
        .unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_undo_restores_destination_and_source_with_new_source_id() {
    let f = Fixture::new();
    let target_before = f.target.clone();
    let source_id_before = f.source_id();
    let (_, item) = f.drive_move().await.unwrap();
    f.assert_source(false, AFTER);
    f.replay(&item, true).await.unwrap();
    // Destination preimage restored with the exact ID (two destination writes so
    // far, plus the recreated source makes three total writes).
    f.assert_target(&target_before, BEFORE, 3);
    // Source recreated from the snapshot; Drive cannot keep the old file ID.
    f.assert_source(true, AFTER);
    let source_id_after = f.source_id();
    assert_ne!(source_id_before, source_id_after);
    // Redo re-applies the move: destination gets source bytes, source deleted.
    f.replay(&item, false).await.unwrap();
    f.assert_target(&target_before, AFTER, 4);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn a_new_move_job_recovers_a_completed_delete_with_pending_snapshots() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.drive_move().await.is_err());
    assert!(f.recovery().is_some_and(|saved| saved.overwrite.is_move()));
    // Model a task loss after source deletion but before it cleared recovery.
    lock(&f.drive.0).source_exists = false;

    let (_, item) = f
        .drive_move_for_transfer(
            (JobId(2), 0),
            &DestinationWriteEvidence::default(),
            &TransferControl::default(),
        )
        .await
        .unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_cancel_after_ambiguous_write_keeps_recovery_for_retry() {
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
            .drive_move_with_control(&task_evidence, &task_control)
            .await
    });
    target_read_notify.notified().await;
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    fixture.assert_target(&fixture.target, AFTER, 1);
    fixture.assert_source(true, AFTER);
    let recovery = fixture.recovery().expect("Move recovery retained");
    assert!(recovery.overwrite.is_move() && recovery.uncertain);

    lock(&fixture.drive.0).target_read_blocks = false;
    let (_, item) = fixture.drive_move().await.unwrap();
    fixture.assert_target(&fixture.target, AFTER, 1);
    fixture.assert_source(false, AFTER);
    assert!(fixture.recovery().is_none());
    fixture.replay(&item, true).await.unwrap();
    fixture.assert_target(&fixture.target, BEFORE, 3);
    fixture.assert_source(true, AFTER);
}

#[tokio::test]
async fn move_does_not_delete_a_source_replaced_during_the_destination_write() {
    let f = Fixture::new();
    lock(&f.drive.0).replace_source_after_target_write = true;
    let evidence = DestinationWriteEvidence::default();

    let error = f.drive_move_with_evidence(&evidence).await.unwrap_err();

    assert!(error.contains("source path"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::MayHaveWritten);
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, RACED);
    assert!(f.recovery().is_some_and(|saved| saved.overwrite.is_move()));
}

#[tokio::test]
async fn cancellation_after_source_delete_commit_keeps_the_move_undo_receipt() {
    let f = Arc::new(Fixture::new());
    let delete_notify = {
        let mut drive = lock(&f.drive.0);
        drive.delete_after_commit_wait = true;
        (
            drive.delete_after_commit_started.clone(),
            drive.delete_after_commit_continue.clone(),
        )
    };
    let control = Arc::new(TransferControl::default());
    let task_fixture = Arc::clone(&f);
    let task_control = Arc::clone(&control);
    let task = tokio::spawn(async move {
        task_fixture
            .drive_move_with_control(&DestinationWriteEvidence::default(), &task_control)
            .await
    });

    let (delete_started, continue_delete) = delete_notify;
    delete_started.notified().await;
    control.cancel();
    continue_delete.notify_one();
    let (_, item) = task.await.unwrap().unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_reconciles_a_lost_delete_acknowledgement() {
    let f = Fixture::new();
    lock(&f.drive.0).delete_after_commit_error = true;

    let (_, item) = f.drive_move().await.unwrap();
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(false, AFTER);
    assert!(f.recovery().is_none());

    f.replay(&item, true).await.unwrap();
    f.assert_target(&f.target, BEFORE, 3);
    f.assert_source(true, AFTER);
    f.replay(&item, false).await.unwrap();
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn redo_recovery_does_not_treat_a_source_moved_elsewhere_as_deleted() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.replay(&item, false).await.is_err());
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.overwrite.is_move() && !saved.undo));
    {
        let mut drive = lock(&f.drive.0);
        drive.source_at_original_path = false;
    }

    let error = f.replay(&item, false).await.unwrap_err();

    assert!(error.contains("still exists outside"), "{error}");
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.overwrite.is_move() && !saved.undo));
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn redo_recovery_keeps_uncertain_source_identity_probe() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    lock(&f.drive.0).delete_fault = true;
    assert!(f.replay(&item, false).await.is_err());
    {
        let mut drive = lock(&f.drive.0);
        drive.source_at_original_path = false;
        drive.source_stat_unknown = true;
    }

    assert!(f.replay(&item, false).await.is_err());
    assert!(f
        .recovery()
        .is_some_and(|saved| saved.overwrite.is_move() && !saved.undo));
    f.assert_target(&f.target, AFTER, 4);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn move_undo_refuses_a_replacement_at_the_source_path_before_mutating_target() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    {
        let mut drive = lock(&f.drive.0);
        drive.source.object.key.stable_id = StableId("replacement-source-id".into());
        drive.source.bytes = RACED.to_vec();
        drive.source_exists = true;
        drive.source_at_original_path = true;
    }

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("unexpected entry"), "{error}");
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, RACED);
}

#[tokio::test]
async fn move_undo_refuses_a_source_moved_to_another_path() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    {
        let mut drive = lock(&f.drive.0);
        drive.source.object.display_path = "moved.bin".into();
        drive.source_exists = true;
    }

    let error = f.replay(&item, true).await.unwrap_err();
    assert!(error.contains("original path"), "{error}");
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_undo_refuses_changed_destination() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();
    let error = f.replay(&item, true).await.unwrap_err();
    assert!(
        error.contains("destination") || error.contains("snapshot"),
        "{error}"
    );
    // Failed undo leaves the live bytes alone and keeps the source deleted.
    f.assert_target(&f.target, CHANGED, 1);
    f.assert_source(false, AFTER);
}

#[tokio::test]
async fn drive_move_redo_refuses_changed_source_bytes() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    // Corrupt the recreated source: undo must not have overwritten it, redo must refuse.
    lock(&f.drive.0).source.bytes = CHANGED.to_vec();
    // Undo again would see destination mismatch (already before) or source mismatch;
    // redo must verify source ID/content and refuse.
    let error = f.replay(&item, false).await.unwrap_err();
    assert!(
        error.contains("source") || error.contains("snapshot"),
        "{error}"
    );
}

#[tokio::test]
async fn drive_move_redo_verifies_source_and_preimage() {
    let f = Fixture::new();
    let (_, item) = f.drive_move().await.unwrap();
    f.replay(&item, true).await.unwrap();
    // Change the destination preimage: redo must refuse before writing/deleting.
    lock(&f.drive.0).target.bytes = CHANGED.to_vec();
    let error = f.replay(&item, false).await.unwrap_err();
    assert!(
        error.contains("preimage")
            || error.contains("snapshot")
            || error.contains("no longer match"),
        "{error}"
    );
    // Neither side is further mutated on a refused redo.
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_cancel_during_capture_keeps_no_write_and_no_recovery() {
    let fixture = Arc::new(Fixture::new());
    let source_read_notify = {
        let mut drive = lock(&fixture.drive.0);
        drive.source_read_blocks = true;
        drive.source_read_notify.clone()
    };
    let control = Arc::new(TransferControl::default());
    let evidence = DestinationWriteEvidence::default();
    let task_fixture = Arc::clone(&fixture);
    let task_control = Arc::clone(&control);
    let task_evidence = evidence.clone();
    let mut task = tokio::spawn(async move {
        task_fixture
            .drive_move_with_control(&task_evidence, &task_control)
            .await
    });
    if tokio::time::timeout(
        std::time::Duration::from_secs(2),
        source_read_notify.notified(),
    )
    .await
    .is_err()
    {
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await {
            Ok(Ok(Err(error))) => panic!("move failed before source read: {error}"),
            Ok(Ok(Ok(_))) => panic!("move completed before source read"),
            Ok(Err(error)) => panic!("move task failed before source read: {error}"),
            Err(_) => panic!("move blocked before source read"),
        }
    }
    control.cancel();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("transfer canceled"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    fixture.assert_target(&fixture.target, BEFORE, 0);
    fixture.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_copy_does_not_discard_pending_move_recovery() {
    let f = Fixture::new();
    // Create an uncertain move recovery via a delete failure.
    lock(&f.drive.0).delete_fault = true;
    assert!(f.drive_move().await.is_err());
    let saved = f.recovery().expect("move recovery kept");
    assert!(saved.overwrite.is_move() && !saved.uncertain);
    // A copy overwrite for the same target must fail closed, not discard the move.
    let error = f.overwrite().await.unwrap_err();
    assert!(
        error.contains("pending Drive move") || error.contains("reconciliation"),
        "{error}"
    );
    let still = f
        .recovery()
        .expect("move recovery must survive copy attempt");
    assert!(still.overwrite.is_move());
    // Destination still holds the move's source bytes; source still exists.
    f.assert_target(&f.target, AFTER, 1);
    f.assert_source(true, AFTER);
}

#[tokio::test]
async fn drive_move_rejects_self_move_before_mutation() {
    let f = Fixture::new();
    let dst = f.runtime.resolve_backend(&f.destination);
    let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
    let evidence = DestinationWriteEvidence::default();
    let self_source = ObjectRef {
        display_path: f.destination.to_str().unwrap().into(),
        ..f.target.clone()
    };
    let error = f
        .runtime
        .move_drive_file(
            &self_source,
            &f.destination,
            &dst,
            &f.target,
            TRANSFER,
            &progress,
            &TransferControl::default(),
            &evidence,
        )
        .await
        .unwrap_err();
    assert!(error.contains("itself"), "{error}");
    assert_eq!(evidence.current(), TransferWriteOutcome::NoWrite);
    f.assert_target(&f.target, BEFORE, 0);
}

#[tokio::test]
async fn conditional_overwrite_move_keeps_both_snapshots_when_same_bytes_have_a_new_revision() {
    let f = Fixture::new();
    lock(&f.drive.0).conditional_trash = Some(ConditionalTrash {
        etag: Some(ORIGINAL_REVISION),
        edit_on_overwrite: true,
        omit_create_etag: false,
    });
    let error = f.drive_move().await.unwrap_err();
    assert!(error.contains("conflict"), "{error}");
    f.assert_source(true, AFTER);
    f.assert_target(&f.target, AFTER, 1);
    assert!(lock(&f.drive.0).trashed_ids.is_empty());
    let saved = f.recovery().expect("overwrite snapshots retained");
    assert_eq!(saved.overwrite.source_etag(), Some(ORIGINAL_REVISION));
    assert_eq!(saved.overwrite.0.before.len(), BEFORE.len() as u64);
    assert_eq!(saved.overwrite.0.after.len(), AFTER.len() as u64);
}

#[tokio::test]
async fn conditional_overwrite_redo_uses_only_the_revision_created_by_undo() {
    for (edited, missing) in [(false, false), (true, false), (false, true)] {
        let f = Fixture::new();
        lock(&f.drive.0).conditional_trash = Some(ConditionalTrash {
            etag: Some(ORIGINAL_REVISION),
            edit_on_overwrite: false,
            omit_create_etag: missing,
        });
        let old_id = f.source_id();
        let (_, item) = f.drive_move().await.unwrap();
        f.assert_source(false, AFTER);
        f.replay(&item, true).await.unwrap();
        let new_id = f.source_id();
        assert_ne!(old_id, new_id);
        f.assert_target(&f.target, BEFORE, 3);
        lock(&f.drive.0)
            .conditional_trash
            .as_mut()
            .unwrap()
            .edit_on_overwrite = edited;
        let redo = f.replay(&item, false).await;
        f.assert_target(&f.target, AFTER, 4);
        if edited || missing {
            let error = redo.unwrap_err();
            assert!(
                error.contains(if edited { "conflict" } else { "strong ETag" }),
                "{error}"
            );
            f.assert_source(true, AFTER);
            assert!(f.recovery().is_some());
            assert_eq!(lock(&f.drive.0).trashed_ids, [old_id]);
        } else {
            redo.unwrap();
            f.assert_source(false, AFTER);
            assert_eq!(lock(&f.drive.0).trashed_ids, [old_id, new_id]);
        }
    }
}
