use super::batch_rename::refresh_batch_rename_preview;
use super::*;
use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

fn object_ref(path: &str) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId("local:test".to_string()),
            stable_id: StableId(path.to_string()),
        },
        parent_stable_id: None,
        display_path: path.to_string(),
    }
}

fn batch_item(path: &str, name: &str) -> BatchRenameEntry {
    BatchRenameEntry {
        target: object_ref(path),
        original_name: name.to_string(),
        original_path: PathBuf::from(path),
        mtime: None,
    }
}

fn dialog_with_items(items: Vec<BatchRenameEntry>) -> BatchRenameDialogState {
    let existing_paths = items
        .iter()
        .map(|item| item.original_path.clone())
        .collect::<Vec<_>>();
    BatchRenameDialogState {
        pane: 0,
        items,
        existing_paths,
        mode: BatchRenameMode::NumberSequence,
        pattern_input: String::new(),
        replacement_input: String::new(),
        start_input: "1".to_string(),
        number_first: false,
        separator_input: String::new(),
        padding_input: "2".to_string(),
        max_padding: crate::config::default_batch_rename_max_padding(),
        date_request: None,
        date_format_input: "%Y%m%d".to_string(),
        preview: Vec::new(),
        error_message: None,
    }
}

#[tokio::test]
async fn delayed_backend_failure_keeps_notification_in_launch_locale() {
    use iced::futures::StreamExt;

    crate::i18n::initialize(Some("ja-JP"));
    let expected_title = tr("notification-create-folder-failed-title");
    // The backend error guidance supplies this localized backend failure text.
    let expected_body = tr("backend-error-not-found");
    let failure_body = expected_body.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = create_folder_completion_task(async move {
        started_tx.send(()).expect("test receiver remains alive");
        release_rx.await.expect("test releases delayed backend");
        Err(failure_body)
    });
    let mut messages = Box::pin(async move {
        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                messages.push(message);
            }
        }
        messages
    });

    tokio::select! {
        _ = &mut messages => panic!("injected backend operation completed before release"),
        started = started_rx => started.expect("backend operation reached delay"),
    }
    crate::i18n::initialize(Some("en-US"));
    release_tx
        .send(())
        .expect("backend operation is still waiting");
    let completion = messages
        .await
        .into_iter()
        .find(|message| matches!(message, Message::CreateFolderCompleted { .. }))
        .expect("create-folder completion");

    let mut state = AppState::default();
    let _ = handle(&mut state, completion);
    assert_eq!(state.notifications.len(), 1);
    let notification = &state.notifications[0];
    assert_eq!(notification.title, expected_title);
    assert_eq!(notification.message, expected_body);
    assert_eq!(notification.severity, NotificationSeverity::Error);
    assert!(matches!(
        notification.actions.as_slice(),
        [NotificationAction::Dismiss]
    ));
    crate::i18n::initialize(None);
}

#[tokio::test]
async fn create_folder_completion_records_encoded_path_and_exact_drive_identity() {
    use iced::futures::StreamExt;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    let path = "/__iris_remote__/google-drive:fixture/Sales%2FEMEA";
    let key = ObjectKey {
        backend_id: BackendId("google-drive:fixture".into()),
        stable_id: StableId("created-id".into()),
    };
    let parent = Some(StableId("root".into()));
    let created = CreatedFolder::Drive(ObjectRef {
        key: key.clone(),
        parent_stable_id: parent.clone(),
        display_path: path.into(),
        context: None,
        local_path_is_lossy: false,
    });
    // The user may have navigated away while mkdir was running; journal the completed path.
    let mut state = AppState::default();
    let task = handle(
        &mut state,
        Message::CreateFolderCompleted {
            failure_title: String::new(),
            result: Ok(created),
        },
    );
    let mut stream = iced_runtime::task::into_stream(task).unwrap();
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            let _ = handle(&mut state, message);
        }
    }
    let op = state.undo_journal.peek_undo().unwrap();
    assert_eq!(op.kind, UndoOpKind::CreateDriveFolder { key, parent });
    assert_eq!(op.items[0].destination_path, Path::new(path));
}

#[test]
fn batch_rename_number_preview_preserves_extensions_and_builds_operations() {
    let mut dialog = dialog_with_items(vec![
        batch_item("/tmp/a.txt", "a.txt"),
        batch_item("/tmp/b.txt", "b.txt"),
    ]);
    dialog.replacement_input = "Photo ".to_string();
    dialog.start_input = "7".to_string();
    dialog.padding_input = "3".to_string();
    refresh_batch_rename_preview(&mut dialog);

    assert!(dialog.can_apply());
    assert_eq!(dialog.preview[0].new_name, "Photo 007.txt");
    assert_eq!(dialog.preview[1].new_name, "Photo 008.txt");
    let operations = batch_rename_operations(&dialog);
    assert_eq!(operations.len(), 2);
    assert_eq!(
        operations[0].renamed_path,
        PathBuf::from("/tmp/Photo 007.txt")
    );
}

#[test]
fn batch_rename_numbers_follow_item_order_and_use_literal_separator() {
    let mut dialog = dialog_with_items(vec![
        batch_item("/tmp/IMG_9321.jpg", "IMG_9321.jpg"),
        batch_item("/tmp/A.png", "A.png"),
    ]);
    refresh_batch_rename_preview(&mut dialog);
    assert_eq!(dialog.preview[0].new_name, "IMG_932101.jpg");

    dialog.number_first = true;
    dialog.separator_input = "-".into();
    refresh_batch_rename_preview(&mut dialog);
    assert!(dialog.can_apply());
    assert_eq!(dialog.preview[0].new_name, "01-IMG_9321.jpg");
    assert_eq!(dialog.preview[1].new_name, "02-A.png");

    dialog.replacement_input = "Trip".into();
    dialog.separator_input = " $1 ".into();
    refresh_batch_rename_preview(&mut dialog);
    assert_eq!(dialog.preview[0].new_name, "01 $1 Trip.jpg");
    dialog.number_first = false;
    refresh_batch_rename_preview(&mut dialog);
    assert_eq!(dialog.preview[1].new_name, "Trip $1 02.png");
}

#[test]
fn batch_rename_padding_respects_limit_and_recovers() {
    let mut dialog = dialog_with_items(vec![batch_item("/tmp/a", "a")]);
    dialog.start_input = "-7".into();
    dialog.max_padding = 14;
    for width in ["15", "18446744073709551616"] {
        dialog.padding_input = width.into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(!dialog.can_apply());
        assert!(dialog.error_message.as_ref().unwrap().contains("14"));
    }
    for (width, expected) in [("14", "a-00000000000007"), ("0", "a-7")] {
        dialog.padding_input = width.into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(dialog.can_apply());
        assert_eq!(dialog.preview[0].new_name, expected);
    }
}

#[test]
fn batch_rename_checks_sequence_bounds() {
    let mut dialog = dialog_with_items(vec![batch_item("/tmp/a", "a"), batch_item("/tmp/b", "b")]);
    dialog.start_input = i64::MAX.to_string();
    refresh_batch_rename_preview(&mut dialog);
    assert!(!dialog.can_apply());
    dialog.start_input = i64::MIN.to_string();
    refresh_batch_rename_preview(&mut dialog);
    assert!(dialog.can_apply());
    assert_eq!(dialog.preview[0].new_name, "a-9223372036854775808");
}

#[test]
fn batch_rename_blocks_unsafe_separator() {
    let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
    dialog.separator_input = "/".into();
    refresh_batch_rename_preview(&mut dialog);
    assert!(dialog.preview[0].blocking);
    assert!(!dialog.can_apply());
}

#[test]
fn batch_rename_regex_preview_uses_capture_replacements() {
    let mut dialog = dialog_with_items(vec![
        batch_item("/tmp/IMG_0001.jpg", "IMG_0001.jpg"),
        batch_item("/tmp/IMG_0002.jpg", "IMG_0002.jpg"),
    ]);
    dialog.mode = BatchRenameMode::Regex;
    dialog.pattern_input = r"IMG_(\d+)".to_string();
    dialog.replacement_input = "Photo_$1".to_string();
    refresh_batch_rename_preview(&mut dialog);

    assert!(dialog.can_apply());
    assert_eq!(dialog.preview[0].new_name, "Photo_0001.jpg");
    assert_eq!(dialog.preview[1].new_name, "Photo_0002.jpg");
}

#[test]
fn batch_rename_invalid_regex_is_reported_without_panicking() {
    let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
    dialog.mode = BatchRenameMode::Regex;
    dialog.pattern_input = r"([".to_string();

    refresh_batch_rename_preview(&mut dialog);

    assert!(!dialog.can_apply());
    let error = dialog.error_message.as_deref().unwrap();
    assert!(error.starts_with(&tr("batch-rename-error-regex")));
    assert_eq!(dialog.preview[0].new_name, "a.txt");
}

#[test]
fn batch_rename_date_preview_recovers_from_invalid_edits() {
    let mut dialog = dialog_with_items(vec![batch_item("/tmp/a.txt", "a.txt")]);
    dialog.mode = BatchRenameMode::Date;
    refresh_batch_rename_preview(&mut dialog);
    assert!(!dialog.can_apply());
    assert_eq!(
        dialog.error_message,
        Some(tr("batch-rename-error-missing-date"))
    );
    dialog.items[0].mtime = Some(SystemTime::UNIX_EPOCH);
    for pattern in ["%", "%Y%", "%#z"] {
        dialog.date_format_input = pattern.into();
        refresh_batch_rename_preview(&mut dialog);
        assert!(!dialog.can_apply());
        assert_eq!(
            dialog.error_message,
            Some(tr("batch-rename-error-invalid-date-format"))
        );
        assert_eq!(dialog.preview[0].new_name, "a.txt");
    }
    dialog.date_format_input = "-%%-%s".into();
    refresh_batch_rename_preview(&mut dialog);
    assert!(dialog.can_apply());
    assert_eq!(dialog.preview[0].new_name, "a-%-0.txt");
}

#[test]
fn batch_rename_preview_blocks_existing_destination() {
    let mut dialog = dialog_with_items(vec![
        batch_item("/tmp/a.txt", "a.txt"),
        batch_item("/tmp/c.txt", "c.txt"),
    ]);
    dialog.existing_paths.push(PathBuf::from("/tmp/b.txt"));
    dialog.mode = BatchRenameMode::Replace;
    dialog.pattern_input = "a".to_string();
    dialog.replacement_input = "b".to_string();
    refresh_batch_rename_preview(&mut dialog);

    assert!(!dialog.can_apply());
    assert!(dialog.preview[0].blocking);
    assert_eq!(
        dialog.preview[0].status,
        Some(tr("batch-rename-status-conflict"))
    );
}
