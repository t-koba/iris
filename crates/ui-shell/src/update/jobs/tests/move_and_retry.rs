use super::*;

#[test]
fn move_inspection_binds_checks_and_operations_to_one_selection_and_attempt() {
    use JobMessage::*;
    let mut state = AppState::default();
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    use crate::messages::MoveAction::*;
    use iris_transfer::move_recovery::VerifiedLocation::{Original, Retained};
    let start = |state: &mut AppState| {
        let action = match &state.move_inspection {
            MoveInspection::Record { token, .. } => SelectedMove(token.clone(), Refresh),
            _ => InspectMoves,
        };
        let _ = handle(state, action);
        let MoveInspection::Loading(token) = &state.move_inspection else {
            panic!()
        };
        token.clone()
    };
    let old = start(&mut state);
    let _ = handle(&mut state, CloseMoves);
    let current = start(&mut state);
    assert_eq!(handle(&mut state, MoveLoaded(old, Ok(None))).units(), 0);
    assert!(matches!(state.move_inspection, MoveInspection::Loading(_)));
    let _ = handle(&mut state, MoveLoaded(current, Err(())));
    assert!(matches!(state.move_inspection, MoveInspection::Unavailable));
    let refreshed = start(&mut state);
    assert_eq!(
        handle(&mut state, MoveLoaded(refreshed, Ok(None))).units(),
        1
    );
    assert!(matches!(state.move_inspection, MoveInspection::Empty));
    let load = |state: &mut AppState| {
        let token = start(state);
        let record = crate::state::MoveRecord {
            original: "source".into(),
            recovery: "saved".into(),
            has_next: true,
            selected: iris_jobstore::repository::MoveRecovery {
                recovery_id: "same".into(),
                original_path: "private".into(),
                retained_path: "saved".into(),
                volume: 1,
                original_parent: 2,
                recovery_parent: 3,
                source: 4,
            },
        };
        assert_eq!(
            handle(state, MoveLoaded(token.clone(), Ok(Some(Arc::new(record))))).units(),
            1
        );
        token
    };
    // Drop tasks without polling; inject replies with the actual dispatch tokens.
    let token = |state: &AppState| {
        let MoveInspection::Record { token, .. } = &state.move_inspection else {
            panic!()
        };
        token.clone()
    };
    let send = |state: &mut AppState, action| {
        let request = token(state);
        assert_eq!(
            handle(state, SelectedMove(request.clone(), action)).units(),
            1
        );
        assert!(!Arc::ptr_eq(&request, &token(state)));
        request
    };
    let reject = |state: &mut AppState, request, action| {
        let current = token(state);
        assert_eq!(handle(state, SelectedMove(request, action)).units(), 0);
        assert!(Arc::ptr_eq(&current, &token(state)));
    };
    let first = load(&mut state);
    send(&mut state, Check);
    let late = token(&state);
    load(&mut state);
    reject(&mut state, first, Check);
    send(&mut state, Check);
    reject(&mut state, late, Checked(Some(Retained)));
    let previous = send(&mut state, Checked(Some(Original)));
    use crate::messages::MoveOperation::{ClearRecord, DiscardRetained, Restore};
    let original = token(&state);
    reject(&mut state, original.clone(), Ask(Restore));
    reject(&mut state, original, Ask(DiscardRetained));
    send(&mut state, Ask(ClearRecord));
    let hidden_prompt = token(&state);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleVisibility);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleVisibility);
    load(&mut state);
    reject(&mut state, hidden_prompt, Confirm(ClearRecord));
    send(&mut state, Check);
    reject(&mut state, previous, Checked(Some(Retained)));
    let checking = token(&state);
    reject(&mut state, checking, Ask(DiscardRetained));
    send(&mut state, Checked(None));
    let unverified = token(&state);
    reject(&mut state, unverified.clone(), Ask(Restore));
    reject(&mut state, unverified.clone(), Ask(ClearRecord));
    // Discard stays offered when nothing verifies: the recovery copy may
    // already be gone, and discard re-verifies before removing the record.
    send(&mut state, Ask(DiscardRetained));
    assert!(matches!(
        state.move_inspection,
        MoveInspection::Record {
            check: MoveCheck::Confirming(DiscardRetained),
            ..
        }
    ));
    send(&mut state, CancelPrompt);
    assert!(matches!(
        state.move_inspection,
        MoveInspection::Record {
            check: MoveCheck::Checked(None),
            ..
        }
    ));
    send(&mut state, Check);
    send(&mut state, Checked(Some(Retained)));
    let retained = token(&state);
    reject(&mut state, retained, Ask(ClearRecord));
    send(&mut state, Ask(Restore));
    let stale = token(&state);
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    assert!(matches!(state.move_inspection, MoveInspection::Closed));
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    load(&mut state);
    let unchecked = token(&state);
    reject(&mut state, unchecked.clone(), Ask(Restore));
    reject(&mut state, unchecked.clone(), Ask(ClearRecord));
    reject(&mut state, unchecked, Ask(DiscardRetained));
    for (op, other, at) in [
        (Restore, ClearRecord, Retained),
        (ClearRecord, Restore, Original),
        (DiscardRetained, ClearRecord, Retained),
        (ClearRecord, DiscardRetained, Original),
    ] {
        for success in [false, true] {
            send(&mut state, Check);
            send(&mut state, Checked(Some(at)));
            let checked = token(&state);
            reject(&mut state, checked, Ask(other));
            let asked = send(&mut state, Ask(op));
            let cancelled = send(&mut state, CancelPrompt);
            reject(&mut state, asked, Ask(op));
            send(&mut state, Ask(op));
            reject(&mut state, stale.clone(), Confirm(op));
            reject(&mut state, cancelled, Confirm(op));
            let prompt = token(&state);
            reject(&mut state, prompt.clone(), Confirm(other));
            // Restore and DiscardRetained share the Retained gate: neither may
            // confirm the other's attempt.
            let sibling = match op {
                Restore => Some(DiscardRetained),
                DiscardRetained => Some(Restore),
                ClearRecord => None,
            };
            if let Some(sib) = sibling {
                reject(&mut state, prompt, Confirm(sib));
            }
            let confirmed = send(&mut state, Confirm(op));
            reject(&mut state, confirmed, Confirm(op));
            let running = token(&state);
            for action in [
                Close,
                Refresh,
                Next,
                Check,
                Confirm(op),
                Finished(other, true),
            ] {
                reject(&mut state, running.clone(), action);
            }
            if let Some(sib) = sibling {
                reject(&mut state, running.clone(), Finished(sib, true));
            }
            let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
            send(&mut state, Finished(op, success));
            let hidden = token(&state);
            let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
            reject(&mut state, hidden, Refresh);
            reject(&mut state, running, Finished(op, !success));
            let outcome = token(&state);
            reject(&mut state, outcome.clone(), Ask(op));
            assert!(
                matches!(state.move_inspection, MoveInspection::Record { check: MoveCheck::Outcome(done, ok), .. } if done == op && ok == success)
            );
            assert_eq!(
                state.move_flush_required,
                (op == ClearRecord || op == DiscardRetained) && !success
            );
            if op == ClearRecord || op == DiscardRetained {
                if op == ClearRecord {
                    reject(&mut state, outcome.clone(), Check);
                    reject(&mut state, outcome, Next);
                }
                if !success {
                    let abandoned = start(&mut state);
                    let _ = handle(&mut state, CloseMoves);
                    let retry = start(&mut state);
                    let _ = handle(&mut state, MoveLoaded(abandoned, Ok(None)));
                    let _ = handle(&mut state, MoveLoaded(retry, Err(())));
                    assert!(state.move_flush_required);
                }
                let fresh = load(&mut state);
                assert!(!state.move_flush_required);
                reject(&mut state, fresh, Ask(op));
            }
        }
    }
}

#[test]
fn retained_retry_in_session_preserves_pending_and_notifies_unavailable() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_100);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    state.pending_operation = Some(pending);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    // The live failed operation stays installed while the fresh prompt is
    // prepared and shown, so a second Retry still finds failed retained items
    // instead of falling back to the unrestorable restored path.
    let pending = state
        .pending_operation
        .as_ref()
        .expect("retained Retry keeps the live failed operation");
    assert_eq!(pending.job_id, job_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    // Deferred supersede: Retry never cancels the old job; it stays Failed
    // and retryable until fresh consent confirms.
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "retained Retry without a live proposal notifies instead of writing"
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the Retry decision stays until fresh consent confirms"
    );
}

#[cfg(not(windows))]
#[test]
fn retained_retry_restored_routes_to_unavailable_on_linux() {
    use crate::state::{JobDisplayInfo, PendingFileItem};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"retained payload").unwrap();
    let job_id = JobId(9_800_200);
    let item = PendingFileItem {
        source: crate::test_support::local_entry(source.to_str().unwrap(), false).object_ref,
        destination_path: destination.to_str().unwrap().to_owned(),
        installed_path: None,
        undoable: true,
    };
    // Seed the earlier-session persisted job as retained.
    app_runtime()
        .persist_pending_job(
            &job_id,
            "retained move",
            std::slice::from_ref(&item),
            true,
            true,
        )
        .unwrap();

    let mut state = AppState::default();
    assert!(state.pending_operation.is_none());
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state.pending_operation.is_none(),
        "retained restored Retry must not resume the ordinary transfer path"
    );
    // Deferred supersede: the old job is not canceled at Retry time; it stays
    // Failed and retryable (cancel_job is runtime-side and unobservable here).
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "Linux retained Retry notifies unavailable without writes"
    );
    // Cleanup the seeded persisted job; Retry left it untouched.
    app_runtime().cancel_job(&job_id);
}

#[test]
fn retained_retry_restored_busy_with_running_operation_preserves_job() {
    use crate::state::{JobDisplayInfo, PendingFileItem};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("destination.txt");
    std::fs::write(&source, b"retained payload").unwrap();
    let job_id = JobId(9_800_300);
    let running_id = JobId(9_800_301);
    let item = PendingFileItem {
        source: crate::test_support::local_entry(source.to_str().unwrap(), false).object_ref,
        destination_path: destination.to_str().unwrap().to_owned(),
        installed_path: None,
        undoable: true,
    };
    // Seed the earlier-session persisted job as retained.
    app_runtime()
        .persist_pending_job(
            &job_id,
            "retained move",
            std::slice::from_ref(&item),
            true,
            true,
        )
        .unwrap();

    let mut state = AppState::default();
    // Another operation owns the lifecycle.
    let mut running = crate::state::PendingFileOperation::new(
        running_id.clone(),
        vec![item],
        false,
        Some(crate::state::PendingUndoAction::RecordTransfer),
        1,
    );
    running.persisted = true;
    state.pending_operation = Some(running);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("notification-operation-busy-title")),
        "busy retained Retry warns instead of starting consent"
    );
    assert!(
        !state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "busy Retry returns before fresh consent"
    );
    // Everything untouched: the running operation, the old job state and its
    // Retry decision.
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.job_id == running_id),
        "the running operation is preserved"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the Retry decision is preserved while busy"
    );
    // Cleanup the seeded persisted job; Retry left it untouched.
    app_runtime().cancel_job(&job_id);
}

#[cfg(windows)]
#[test]
fn retained_retry_in_session_busy_while_preparing_preserves_pending() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_400);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut pending = PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    state.pending_operation = Some(pending);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Failed,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    // A retained prompt is already preparing: the fresh prompt cannot start.
    state.retained_move_preparing = Some(JobId(9_800_401));

    let _ = handle(&mut state, JobMessage::Retry(job_id.clone()));

    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("notification-operation-busy-title")),
        "busy retained Retry warns instead of clearing the operation"
    );
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.job_id == job_id),
        "the live operation is preserved while busy"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed)
    );
    state.retained_move_preparing = None;
}
