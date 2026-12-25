use super::replay::trash_redo_completed;
use super::*;
use crate::state::NotificationSeverity;
use std::fs;
use tempfile::TempDir;

#[test]
fn drive_move_overwrite_uses_move_undo_label() {
    assert_eq!(
        undo_operation_key(&UndoOpKind::DriveMoveOverwrite),
        "undo-operation-move"
    );
    assert_eq!(
        undo_operation_key(&UndoOpKind::DriveOverwrite),
        "undo-operation-copy"
    );
}

fn rename_item(original: &Path, renamed: &Path) -> UndoItem {
    let metadata = fs::metadata(renamed).unwrap();
    UndoItem {
        source_path: original.to_path_buf(),
        destination_path: renamed.to_path_buf(),
        size: Some(metadata.len()),
        mtime: metadata.modified().ok(),
        source_size: None,
        source_mtime: None,
        trashed_path: None,
        trash_id: None,
        normalized_path: None,
        deletion_instance: None,
        drive_overwrite: None,
        drive_transfer_move: None,
        exact_move: None,
        copy_undo_guard: None,
    }
}

// Receipt injection keeps this regression deterministic and avoids mutating OS/user Trash.
#[test]
fn trash_redo_passes_fresh_receipts_to_next_undo() {
    let old_items: Vec<_> = ["first.txt", "second.txt"]
        .into_iter()
        .map(|name| UndoItem {
            source_path: PathBuf::from(name),
            destination_path: PathBuf::from(name),
            size: Some(7),
            mtime: Some(std::time::SystemTime::UNIX_EPOCH),
            source_size: None,
            source_mtime: None,
            trashed_path: Some(PathBuf::from("trash").join(name)),
            trash_id: Some(name.into()),
            normalized_path: Some(PathBuf::from("backend").join(name)),
            deletion_instance: Some(format!("instance-{name}")),
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        })
        .collect();
    let op = UndoableOp {
        kind: UndoOpKind::TrashDelete,
        items: old_items.clone(),
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    let mut journal = crate::undo::UndoJournal::default();
    journal.record(op.clone());
    // Model the first undo, then a redo whose old IDs are now occupied by other items.
    let undone_op = journal.pop_undo().unwrap();
    journal.push_redo(undone_op);
    let fresh_items: Vec<_> = old_items
        .iter()
        .cloned()
        .map(|mut item| {
            let name = format!("{}.2", item.source_path.display());
            item.trashed_path = Some(PathBuf::from("trash").join(&name));
            item.normalized_path = Some(PathBuf::from("backend-after-redo").join(&name));
            let instance = format!("instance-{name}");
            item.trash_id = Some(name.into());
            item.deletion_instance = Some(instance);
            item
        })
        .collect();
    let message = trash_redo_completed(
        journal.pop_redo().unwrap(),
        Ok(TrashPathsOutcome {
            items: fresh_items.clone(),
            failures: Vec::new(),
        }),
        tr("notification-redo-failed-title"),
    );
    let Message::RedoCompleted {
        op: completed_op,
        undo_op,
        result,
        ..
    } = message
    else {
        panic!("expected redo completion");
    };
    assert_eq!(completed_op, op);
    assert_eq!(result, Ok(()));
    // This is the operation the RedoCompleted handler pushes, not the original operation.
    journal.push_undo_from_redo(undo_op.unwrap());
    let next_undo = journal.pop_undo().unwrap();
    assert_eq!(next_undo.items, fresh_items);
    assert_ne!(next_undo.items, old_items);
    for (receipt, item) in trash_receipts_for_undo(&next_undo.items)
        .iter()
        .zip(&fresh_items)
    {
        assert_eq!(receipt.original_path, item.source_path);
        assert_eq!(receipt.normalized_path, item.normalized_path);
        assert_ne!(
            receipt.normalized_path.as_ref(),
            Some(&receipt.original_path)
        );
        assert_eq!(receipt.trash_id, item.trash_id);
        assert_eq!(receipt.trashed_path, item.trashed_path);
        assert_eq!(receipt.deletion_instance, item.deletion_instance);
    }
    assert_eq!(next_undo.kind, op.kind);
    assert_eq!(next_undo.performed_at, op.performed_at);

    let Message::RedoCompleted {
        op: failed_op,
        undo_op,
        result,
        ..
    } = trash_redo_completed(
        next_undo.clone(),
        Err("delete failed".into()),
        tr("notification-redo-failed-title"),
    )
    else {
        panic!("expected redo completion");
    };
    assert_eq!(failed_op, next_undo);
    assert!(undo_op.is_none());
    assert_eq!(result, Err("delete failed".into()));
}

#[tokio::test]
async fn partial_trash_delete_preflight_keeps_valid_paths_when_one_is_stale() {
    let dir = TempDir::new().unwrap();
    let valid = dir.path().join("present.txt");
    let stale = dir.path().join("missing.txt");
    fs::write(&valid, "present").unwrap();

    let (paths, metadata, failures) =
        preflight_trash_paths(vec![(valid.clone(), None), (stale.clone(), None)]).await;

    assert_eq!(paths, vec![valid.clone()]);
    assert!(metadata.contains_key(&valid));
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].path, stale);
    assert!(failures[0].message.contains("is no longer valid"));
}

#[tokio::test]
async fn partial_trash_redo_keeps_stale_items_retryable_and_fresh_receipts_undoable() {
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.txt");
    let changed = dir.path().join("changed.txt");
    let missing = dir.path().join("missing.txt");
    fs::write(&first, "first item").unwrap();
    fs::write(&changed, "changed item").unwrap();
    let first_metadata = fs::metadata(&first).unwrap();
    let items = vec![
        UndoItem {
            source_path: first.clone(),
            destination_path: first.clone(),
            size: Some(first_metadata.len()),
            mtime: first_metadata.modified().ok(),
            source_size: None,
            source_mtime: None,
            trashed_path: Some(PathBuf::from("old-trash/first.txt")),
            trash_id: Some("old-first".into()),
            normalized_path: Some(PathBuf::from("old-root/first.txt")),
            deletion_instance: Some("old-first-instance".into()),
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        },
        UndoItem {
            source_path: changed.clone(),
            destination_path: changed.clone(),
            size: Some(1),
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: Some(PathBuf::from("old-trash/changed.txt")),
            trash_id: Some("old-changed".into()),
            normalized_path: Some(PathBuf::from("old-root/changed.txt")),
            deletion_instance: Some("old-changed-instance".into()),
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        },
        UndoItem {
            source_path: missing.clone(),
            destination_path: missing.clone(),
            size: Some(1),
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: Some(PathBuf::from("old-trash/missing.txt")),
            trash_id: Some("old-missing".into()),
            normalized_path: Some(PathBuf::from("old-root/missing.txt")),
            deletion_instance: Some("old-missing-instance".into()),
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        },
    ];
    let op = UndoableOp {
        kind: UndoOpKind::TrashDelete,
        items: items.clone(),
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    let (paths, _metadata, failures) = preflight_trash_paths(
        items
            .iter()
            .map(|item| (item.source_path.clone(), Some((item.size, item.mtime))))
            .collect(),
    )
    .await;
    assert_eq!(paths, vec![first]);
    assert_eq!(failures.len(), 2);
    assert_eq!(
        failures
            .iter()
            .map(|failure| &failure.path)
            .collect::<Vec<_>>(),
        vec![&changed, &missing]
    );

    let mut moved = items[0].clone();
    moved.trashed_path = Some(PathBuf::from("fresh-trash/first.txt"));
    moved.trash_id = Some("fresh-first".into());
    moved.normalized_path = Some(PathBuf::from("fresh-root/first.txt"));
    moved.deletion_instance = Some("fresh-first-instance".into());
    let message = trash_redo_completed(
        op.clone(),
        Ok(TrashPathsOutcome {
            items: vec![moved.clone()],
            failures,
        }),
        tr("notification-redo-failed-title"),
    );
    let Message::RedoCompleted {
        op: retry,
        undo_op,
        result,
        ..
    } = message
    else {
        panic!("expected redo completion");
    };
    assert_eq!(retry.items, vec![items[1].clone(), items[2].clone()]);
    let undo = undo_op.expect("successful Trash item must remain undoable");
    assert_eq!(undo.items, vec![moved]);
    assert_eq!(undo.kind, op.kind);
    assert!(matches!(
        result,
        Err(error)
            if error.contains("1 item succeeded")
                && error.contains("changed.txt")
                && error.contains("and 1 more item failed")
    ));
}

#[tokio::test]
async fn undo_metadata_enrichment_and_validation_rejects_changes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("target.txt");
    fs::write(&path, "before").unwrap();

    let mut state = AppState::default();
    let items = enrich_undo_items(
        UndoOpKind::Copy,
        vec![UndoItem {
            source_path: dir.path().join("source.txt"),
            destination_path: path.clone(),
            size: None,
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        }],
    )
    .await;
    record_undo_op(&mut state, UndoOpKind::Copy, items);

    let op = state.undo_journal.pop_undo().unwrap();
    assert_eq!(op.items[0].size, Some(6));
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());

    fs::write(&path, "after-change").unwrap();

    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_err());
}

#[tokio::test]
async fn copy_redo_validation_uses_source_metadata_not_destination_metadata() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("source.txt");
    let destination = dir.path().join("destination.txt");
    fs::write(&source, b"source").unwrap();
    fs::write(&destination, b"copied").unwrap();
    let source_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
    let destination_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20);
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(source_time))
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&destination)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(destination_time))
        .unwrap();

    let items = enrich_undo_items(
        UndoOpKind::Copy,
        vec![UndoItem::installed(
            source.clone(),
            destination.clone(),
            None,
        )],
    )
    .await;
    let item = items.into_iter().next().expect("one copy item");
    assert_eq!(item.source_size, Some(6));
    assert_eq!(item.size, Some(6));
    assert_ne!(item.source_mtime, item.mtime);
    let op = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![item],
        performed_at: std::time::SystemTime::now(),
    };

    assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_ok());
    fs::write(&source, b"changed source").unwrap();
    assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_err());
}

#[tokio::test]
async fn undo_validation_accepts_a_path_without_local_metadata() {
    // A copy to a virtual backend records no size or mtime (the path is not
    // on the local filesystem), so validation must not demand local metadata.
    let dir = TempDir::new().unwrap();
    let op = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![UndoItem {
            source_path: dir.path().join("source.txt"),
            destination_path: dir.path().join("remote-only.txt"),
            size: None,
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        }],
        performed_at: std::time::SystemTime::now(),
    };

    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
}

#[test]
fn copy_redo_validation_guards_only_the_remote_destination() {
    let dir = TempDir::new().unwrap();
    let local_path = dir.path().join("copy.txt");
    let remote_path = PathBuf::from("/__iris_remote__/s3:test/copy.txt");
    let remote_source = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![UndoItem {
            source_path: remote_path.clone(),
            destination_path: local_path.clone(),
            size: Some(4),
            mtime: Some(std::time::SystemTime::UNIX_EPOCH),
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        }],
        performed_at: std::time::SystemTime::now(),
    };
    assert!(is_remote_undo_path(&remote_source.items[0].source_path));
    assert!(validate_undo_op(&remote_source, UndoValidationTarget::Source).is_ok());

    let remote_destination = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![UndoItem {
            source_path: local_path,
            destination_path: remote_path,
            size: Some(4),
            mtime: Some(std::time::SystemTime::UNIX_EPOCH),
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
            exact_move: None,
            copy_undo_guard: None,
        }],
        performed_at: std::time::SystemTime::now(),
    };
    assert!(validate_undo_op(&remote_destination, UndoValidationTarget::Destination).is_err());
}

#[tokio::test]
async fn rename_path_round_trips_local_file() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let original = dir.path().join("old.txt");
    let renamed = dir.path().join("new.txt");
    fs::write(&original, "content").unwrap();

    rename_path(original.clone(), renamed.clone(), &guidance)
        .await
        .unwrap();
    assert!(!original.exists());
    assert_eq!(fs::read_to_string(&renamed).unwrap(), "content");

    rename_path(renamed.clone(), original.clone(), &guidance)
        .await
        .unwrap();
    assert!(original.exists());
    assert!(!renamed.exists());
}

#[tokio::test]
async fn batch_rename_undo_redo_replays_every_item() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    let first_renamed = dir.path().join("one.txt");
    let second_renamed = dir.path().join("two.txt");
    fs::write(&first, "first bytes").unwrap();
    fs::write(&second, "second bytes").unwrap();
    rename_path(first.clone(), first_renamed.clone(), &guidance)
        .await
        .unwrap();
    rename_path(second.clone(), second_renamed.clone(), &guidance)
        .await
        .unwrap();

    let op = UndoableOp {
        kind: UndoOpKind::Rename,
        items: vec![
            rename_item(&first, &first_renamed),
            rename_item(&second, &second_renamed),
        ],
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
    let mut state = AppState::default();
    state.undo_journal.record(op.clone());

    let undo = state.undo_journal.pop_undo().unwrap();
    let message = replay_rename(
        undo,
        RenameDirection::Undo,
        &guidance,
        tr("notification-undo-failed-title"),
    )
    .await;
    let _ = super::super::file_actions::handle(&mut state, message);

    assert_eq!(fs::read_to_string(&first).unwrap(), "first bytes");
    assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
    assert!(!first_renamed.exists());
    assert!(!second_renamed.exists());
    assert!(!state.undo_journal.can_undo());
    let redo = state.undo_journal.pop_redo().unwrap();
    assert_eq!(redo.items, op.items);
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].severity, NotificationSeverity::Info);

    assert!(validate_undo_op(&redo, UndoValidationTarget::Source).is_ok());
    let message = replay_rename(
        redo,
        RenameDirection::Redo,
        &guidance,
        tr("notification-redo-failed-title"),
    )
    .await;
    let _ = super::super::file_actions::handle(&mut state, message);

    assert!(!first.exists());
    assert!(!second.exists());
    assert_eq!(fs::read_to_string(&first_renamed).unwrap(), "first bytes");
    assert_eq!(fs::read_to_string(&second_renamed).unwrap(), "second bytes");
    assert!(!state.undo_journal.can_redo());
    assert_eq!(state.undo_journal.pop_undo().unwrap().items, op.items);
    assert_eq!(state.notifications.len(), 2);
    assert!(state
        .notifications
        .iter()
        .all(|note| note.severity == NotificationSeverity::Info));
}

#[tokio::test]
async fn batch_rename_undo_partial_keeps_failed_item_for_retry() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    let first_renamed = dir.path().join("one.txt");
    let second_renamed = dir.path().join("two.txt");
    fs::write(&first, "first bytes").unwrap();
    fs::write(&second, "second bytes").unwrap();
    rename_path(first.clone(), first_renamed.clone(), &guidance)
        .await
        .unwrap();
    rename_path(second.clone(), second_renamed.clone(), &guidance)
        .await
        .unwrap();
    fs::write(&first, "sentinel bytes").unwrap();

    let op = UndoableOp {
        kind: UndoOpKind::Rename,
        items: vec![
            rename_item(&first, &first_renamed),
            rename_item(&second, &second_renamed),
        ],
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
    let mut state = AppState::default();
    state.undo_journal.record(op.clone());

    let undo = state.undo_journal.pop_undo().unwrap();
    let message = replay_rename(
        undo,
        RenameDirection::Undo,
        &guidance,
        tr("notification-undo-failed-title"),
    )
    .await;
    let _ = super::super::file_actions::handle(&mut state, message);

    // The second replay step (the first item) hit the sentinel and stopped.
    assert_eq!(fs::read_to_string(&first).unwrap(), "sentinel bytes");
    assert!(first_renamed.exists());
    assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
    assert!(!second_renamed.exists());
    assert_eq!(
        state.undo_journal.pop_undo().unwrap().items,
        vec![op.items[0].clone()]
    );
    assert_eq!(
        state.undo_journal.pop_redo().unwrap().items,
        vec![op.items[1].clone()]
    );
    assert!(state.notifications.iter().all(|note| {
        note.severity == NotificationSeverity::Warning
            || note.severity == NotificationSeverity::Error
    }));
}

#[tokio::test]
async fn batch_rename_redo_partial_keeps_failed_item_for_retry() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    let first_renamed = dir.path().join("one.txt");
    let second_renamed = dir.path().join("two.txt");
    fs::write(&first_renamed, "first bytes").unwrap();
    fs::write(&second_renamed, "second bytes").unwrap();

    let op = UndoableOp {
        kind: UndoOpKind::Rename,
        items: vec![
            rename_item(&first, &first_renamed),
            rename_item(&second, &second_renamed),
        ],
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };
    for (renamed, original) in [
        (first_renamed.clone(), first.clone()),
        (second_renamed.clone(), second.clone()),
    ] {
        rename_path(renamed, original, &guidance).await.unwrap();
    }
    fs::write(&second_renamed, "sentinel bytes").unwrap();
    assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_ok());

    let mut state = AppState::default();
    state.undo_journal.push_redo(op.clone());
    let redo = state.undo_journal.pop_redo().unwrap();
    let message = replay_rename(
        redo,
        RenameDirection::Redo,
        &guidance,
        tr("notification-redo-failed-title"),
    )
    .await;
    let _ = super::super::file_actions::handle(&mut state, message);

    assert!(!first.exists());
    assert_eq!(fs::read_to_string(&first_renamed).unwrap(), "first bytes");
    assert_eq!(fs::read_to_string(&second).unwrap(), "second bytes");
    assert_eq!(
        fs::read_to_string(&second_renamed).unwrap(),
        "sentinel bytes"
    );
    assert_eq!(
        state.undo_journal.pop_undo().unwrap().items,
        vec![op.items[0].clone()]
    );
    assert_eq!(
        state.undo_journal.pop_redo().unwrap().items,
        vec![op.items[1].clone()]
    );
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(
        state.notifications[0].severity,
        NotificationSeverity::Warning
    );
}

#[tokio::test]
async fn batch_rename_all_failed_keeps_retry_on_original_stack() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    let first_renamed = dir.path().join("one.txt");
    let second_renamed = dir.path().join("two.txt");
    for path in [&first, &second, &first_renamed, &second_renamed] {
        fs::write(path, "sentinel bytes").unwrap();
    }
    let op = UndoableOp {
        kind: UndoOpKind::Rename,
        items: vec![
            rename_item(&first, &first_renamed),
            rename_item(&second, &second_renamed),
        ],
        performed_at: std::time::SystemTime::UNIX_EPOCH,
    };

    // Every destination is occupied, so the first replay step fails and
    // neither direction has any moved items to hand to the opposite stack.
    for direction in [RenameDirection::Undo, RenameDirection::Redo] {
        let mut state = AppState::default();
        match direction {
            RenameDirection::Undo => state.undo_journal.record(op.clone()),
            RenameDirection::Redo => state.undo_journal.push_redo(op.clone()),
        }
        let message = match direction {
            RenameDirection::Undo => {
                replay_rename(
                    state.undo_journal.pop_undo().unwrap(),
                    direction,
                    &guidance,
                    tr("notification-undo-failed-title"),
                )
                .await
            }
            RenameDirection::Redo => {
                replay_rename(
                    state.undo_journal.pop_redo().unwrap(),
                    direction,
                    &guidance,
                    tr("notification-redo-failed-title"),
                )
                .await
            }
        };
        let _ = super::super::file_actions::handle(&mut state, message);

        match direction {
            RenameDirection::Undo => {
                assert_eq!(state.undo_journal.pop_undo().unwrap(), op);
                assert!(!state.undo_journal.can_redo());
            }
            RenameDirection::Redo => {
                assert_eq!(state.undo_journal.pop_redo().unwrap(), op);
                assert!(!state.undo_journal.can_undo());
            }
        }
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(
            state.notifications[0].severity,
            NotificationSeverity::Warning
        );
    }
    for path in [&first, &second, &first_renamed, &second_renamed] {
        assert_eq!(fs::read_to_string(path).unwrap(), "sentinel bytes");
    }
}

#[tokio::test]
async fn batch_rename_three_item_middle_failure_splits_in_original_order() {
    let guidance = app_runtime().backend_error_guidance();
    for direction in [RenameDirection::Undo, RenameDirection::Redo] {
        let dir = TempDir::new().unwrap();
        let originals: Vec<_> = ["first.txt", "second.txt", "third.txt"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        let renamed: Vec<_> = ["one.txt", "two.txt", "three.txt"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        for (path, content) in renamed
            .iter()
            .zip(["first bytes", "second bytes", "third bytes"])
        {
            fs::write(path, content).unwrap();
        }
        let op = UndoableOp {
            kind: UndoOpKind::Rename,
            items: originals
                .iter()
                .zip(&renamed)
                .map(|(original, renamed)| rename_item(original, renamed))
                .collect(),
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        // Item 1 is blocked in both directions; items 0 and 2 are each
        // ready for only one direction, so the other one stays unattempted.
        fs::remove_file(&renamed[0]).unwrap();
        fs::write(&renamed[1], "sentinel bytes").unwrap();
        fs::write(&originals[0], "first bytes").unwrap();
        fs::write(&originals[1], "sentinel bytes").unwrap();

        let mut state = AppState::default();
        match direction {
            RenameDirection::Undo => state.undo_journal.record(op.clone()),
            RenameDirection::Redo => state.undo_journal.push_redo(op.clone()),
        }
        let message = match direction {
            RenameDirection::Undo => {
                replay_rename(
                    state.undo_journal.pop_undo().unwrap(),
                    direction,
                    &guidance,
                    tr("notification-undo-failed-title"),
                )
                .await
            }
            RenameDirection::Redo => {
                replay_rename(
                    state.undo_journal.pop_redo().unwrap(),
                    direction,
                    &guidance,
                    tr("notification-redo-failed-title"),
                )
                .await
            }
        };
        let _ = super::super::file_actions::handle(&mut state, message);

        assert_eq!(fs::read_to_string(&renamed[1]).unwrap(), "sentinel bytes");
        assert_eq!(fs::read_to_string(&originals[1]).unwrap(), "sentinel bytes");
        let (expected_moved, expected_retry, moved_content, unattempted) = match direction {
            RenameDirection::Undo => (
                vec![op.items[2].clone()],
                vec![op.items[0].clone(), op.items[1].clone()],
                (&renamed[2], &originals[2], "third bytes"),
                (&renamed[0], &originals[0], "first bytes"),
            ),
            RenameDirection::Redo => (
                vec![op.items[0].clone()],
                vec![op.items[1].clone(), op.items[2].clone()],
                (&originals[0], &renamed[0], "first bytes"),
                (&originals[2], &renamed[2], "third bytes"),
            ),
        };
        let (moved_from, moved_to, content) = moved_content;
        assert!(!moved_from.exists());
        assert_eq!(fs::read_to_string(moved_to).unwrap(), content);
        assert!(!unattempted.0.exists());
        assert_eq!(fs::read_to_string(unattempted.1).unwrap(), unattempted.2);

        match direction {
            RenameDirection::Undo => {
                assert_eq!(state.undo_journal.pop_undo().unwrap().items, expected_retry);
                assert_eq!(state.undo_journal.pop_redo().unwrap().items, expected_moved);
            }
            RenameDirection::Redo => {
                assert_eq!(state.undo_journal.pop_undo().unwrap().items, expected_moved);
                assert_eq!(state.undo_journal.pop_redo().unwrap().items, expected_retry);
            }
        }
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(
            state.notifications[0].severity,
            NotificationSeverity::Warning
        );
    }
}

#[tokio::test]
async fn create_folder_undo_removes_only_empty_local_folder() {
    let guidance = app_runtime().backend_error_guidance();
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("created");

    create_folder_path(folder.clone(), &guidance).await.unwrap();
    assert!(folder.is_dir());
    delete_empty_directories(vec![folder.clone()], &guidance)
        .await
        .unwrap();
    assert!(!folder.exists());

    create_folder_path(folder.clone(), &guidance).await.unwrap();
    fs::write(folder.join("child.txt"), "content").unwrap();
    assert!(delete_empty_directories(vec![folder.clone()], &guidance)
        .await
        .is_err());
    assert!(folder.exists());
}
