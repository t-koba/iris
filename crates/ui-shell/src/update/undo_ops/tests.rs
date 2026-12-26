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
        install_receipt: None,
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
            install_receipt: None,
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
            install_receipt: None,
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
            install_receipt: None,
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
            install_receipt: None,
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

#[test]
fn stopped_copy_undo_retries_only_the_failed_and_unattempted_files() {
    let items: Vec<_> = ["first", "failed", "last"]
        .into_iter()
        .map(|name| UndoItem::installed("source".into(), name.into(), None))
        .collect();
    for count in [0, 1] {
        let mut state = AppState::default();
        let message = batch_completion(
            ReplayDirection::Undo,
            UndoableOp {
                kind: UndoOpKind::Copy,
                items: items.clone(),
                performed_at: std::time::SystemTime::now(),
            },
            Err((0..count, "delete failed".into())),
            tr("notification-undo-failed-title"),
        );
        let _ = super::super::file_actions::handle(&mut state, message);
        assert_eq!(state.undo_journal.pop_undo().unwrap().items, items[count..]);
        assert_eq!(
            state.undo_journal.pop_redo().map(|op| op.items),
            (count > 0).then(|| items[..count].to_vec())
        );
    }
}

#[tokio::test]
async fn transfer_undo_rejects_replacement_before_batch_completion() {
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    let install = |path: &Path| {
        fs::write(path, b"copied").unwrap();
        let mut item = UndoItem::installed(dir.path().join("source"), path.into(), None);
        item.install_receipt = InstallReceipt::local(path, false);
        item
    };
    let a = install(&first);
    fs::remove_file(&first).unwrap();
    fs::create_dir(&first).unwrap();
    let unrelated = first.join("unrelated");
    fs::write(&unrelated, b"keep").unwrap();
    let b = install(&second);
    // A Move must not sample the replacement at batch completion either.
    let mut moved = UndoableOp {
        kind: UndoOpKind::Move,
        items: enrich_undo_items(UndoOpKind::Move, vec![a.clone(), b.clone()]).await,
        performed_at: std::time::SystemTime::now(),
    };
    assert!(validate_undo_op(&moved, UndoValidationTarget::Destination).is_err());
    moved.items.remove(0);
    assert!(validate_undo_op(&moved, UndoValidationTarget::Destination).is_ok());
    let items = enrich_undo_items(UndoOpKind::Copy, vec![a, b]).await;
    let mut op = UndoableOp {
        kind: UndoOpKind::Copy,
        items,
        performed_at: std::time::SystemTime::now(),
    };
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_err());
    assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    op.items.remove(0);
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_ok());
    // Moving B elsewhere and undoing that move changes Unix ctime, not B's identity.
    let third = dir.path().join("third");
    fs::rename(&second, &third).unwrap();
    fs::rename(&third, &second).unwrap();
    assert!(validate_undo_op(&moved, UndoValidationTarget::Destination).is_ok());
    // A later item changes after successful preflight, while Undo is in progress.
    fs::write(&second, b"after-change").unwrap();
    assert!(validate_undo_op(&moved, UndoValidationTarget::Destination).is_err());
    let runtime = app_runtime();
    let error = runtime
        .delete_copy_revision(
            &second,
            op.items[0].install_receipt.as_ref().unwrap(),
            &runtime.backend_error_guidance(),
        )
        .await
        .unwrap_err();
    assert!(error.contains("changed since"), "{error}");
    assert_eq!(fs::read(second).unwrap(), b"after-change");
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

    let mut item = UndoItem::installed(source.clone(), destination.clone(), None);
    item.install_receipt = InstallReceipt::local(&destination, false);
    let item = enrich_undo_item_async(UndoOpKind::Copy, item).await;
    assert_eq!(item.source_size, Some(6));
    assert_eq!(item.source_mtime, Some(source_time));
    let op = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![item],
        performed_at: std::time::SystemTime::now(),
    };

    assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_ok());
    fs::write(&source, b"changed source").unwrap();
    assert!(validate_undo_op(&op, UndoValidationTarget::Source).is_err());
}

#[test]
fn copy_undo_refuses_a_path_without_an_install_receipt() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("replacement");
    fs::write(&path, b"keep").unwrap();
    let op = UndoableOp {
        kind: UndoOpKind::Copy,
        items: vec![UndoItem::installed(dir.path().join("source"), path, None)],
        performed_at: std::time::SystemTime::now(),
    };
    assert!(validate_undo_op(&op, UndoValidationTarget::Destination).is_err());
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
            install_receipt: None,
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
            install_receipt: None,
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
        ReplayDirection::Undo,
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
        ReplayDirection::Redo,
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
async fn batch_rename_stops_at_conflict_and_preserves_journal_order() {
    use ReplayDirection::{Redo, Undo};
    let guidance = app_runtime().backend_error_guidance();
    for (direction, blocked, moved) in [
        (Undo, 2, None),
        (Redo, 0, None),
        (Undo, 1, Some(2)),
        (Redo, 1, Some(0)),
    ] {
        let dir = TempDir::new().unwrap();
        let mut items = Vec::new();
        for i in 0..3 {
            let original = dir.path().join(format!("before{i}"));
            let renamed = dir.path().join(format!("after{i}"));
            fs::write(&renamed, [i]).unwrap();
            items.push(rename_item(&original, &renamed));
            if matches!(direction, Redo) {
                fs::rename(&renamed, &original).unwrap();
            }
        }
        let mut op = UndoableOp {
            kind: UndoOpKind::Rename,
            items,
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        let (target, sentinel) = match direction {
            Undo => (
                UndoValidationTarget::Destination,
                &op.items[blocked].source_path,
            ),
            Redo => (
                UndoValidationTarget::Source,
                &op.items[blocked].destination_path,
            ),
        };
        fs::write(sentinel, b"keep").unwrap();
        validate_undo_op(&op, target).unwrap();
        let message = replay_rename(op.clone(), direction, &guidance, "failed".into()).await;
        let mut state = AppState::default();
        let _ = super::super::file_actions::handle(&mut state, message);
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(
            state.notifications[0].severity,
            NotificationSeverity::Warning
        );
        assert_eq!(fs::read(sentinel).unwrap(), b"keep");
        for (i, item) in op.items.iter().enumerate() {
            let (from, to) = match direction {
                Undo => (&item.destination_path, &item.source_path),
                Redo => (&item.source_path, &item.destination_path),
            };
            if Some(i) == moved {
                assert!(!from.exists());
                assert_eq!(fs::read(to).unwrap(), [i as u8]);
            } else {
                assert_eq!(fs::read(from).unwrap(), [i as u8]);
                assert_eq!(to.exists(), i == blocked);
            }
        }
        let (undo, redo) = (state.undo_journal.pop_undo(), state.undo_journal.pop_redo());
        let (retry, completed) = match direction {
            Undo => (undo, redo),
            Redo => (redo, undo),
        };
        assert_eq!(
            completed.map(|o| o.items),
            moved.map(|i| vec![op.items.remove(i)])
        );
        assert_eq!(retry, Some(op));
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
