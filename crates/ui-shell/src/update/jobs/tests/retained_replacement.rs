use super::*;

#[test]
fn supersede_retained_job_marks_old_job_canceled_and_dismisses_decisions() {
    use crate::state::JobDisplayInfo;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let job_id = JobId(9_800_500);
    let mut speed_samples = std::collections::VecDeque::new();
    speed_samples.push_back((std::time::Instant::now(), 1024));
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
        speed_samples,
        speed_bps: Some(1.0),
    });
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(job_id.clone())],
    );

    // UI-side remainder only: the durable cancellation runs in the confirm
    // path's blocking persist task strictly after the replacement is stored,
    // which unit tests cannot observe, so only the Jobs entry, its speed and
    // the dismissed decisions are asserted here.
    supersede_retained_job(&mut state, &job_id);

    let entry = state
        .jobs
        .iter()
        .find(|job| job.id == job_id)
        .expect("superseded job entry");
    assert_eq!(entry.state, JobState::Canceled);
    assert!(
        entry.speed_samples.is_empty() && entry.speed_bps.is_none(),
        "the superseded entry stops reporting speed"
    );
    assert!(
        !state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&job_id))),
        "the superseded decision is dismissed"
    );
}

#[test]
fn retained_replacement_persisted_supersedes_only_after_successful_persist() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    fn seed() -> (AppState, JobId, JobId) {
        let mut state = AppState::default();
        let old_id = JobId(9_800_600);
        let new_id = JobId(9_800_601);
        let item = PendingFileItem {
            source: local_entry("/src/retained.txt", false).object_ref,
            destination_path: "/dst/retained.txt".to_owned(),
            installed_path: None,
            undoable: true,
        };
        let mut pending = PendingFileOperation::new(
            new_id.clone(),
            vec![item],
            true,
            Some(PendingUndoAction::RecordTransfer),
            1,
        );
        pending.retained_move = true;
        state.pending_operation = Some(pending);
        for (id, job_state) in [
            (old_id.clone(), JobState::Failed),
            (new_id.clone(), JobState::Running),
        ] {
            state.jobs.push(JobDisplayInfo {
                id,
                description: String::new(),
                state: job_state,
                progress: ProgressInfo {
                    bytes_completed: 0,
                    bytes_total: None,
                    files_completed: 0,
                    files_total: Some(1),
                },
                speed_samples: std::collections::VecDeque::new(),
                speed_bps: None,
            });
        }
        state.add_notification(
            NotificationSeverity::Error,
            "failed".to_string(),
            "failed".to_string(),
            vec![NotificationAction::Retry(old_id.clone())],
        );
        (state, new_id, old_id)
    }

    fn job_state_of(state: &AppState, job_id: &JobId) -> Option<JobState> {
        state
            .jobs
            .iter()
            .find(|job| job.id == *job_id)
            .map(|job| job.state.clone())
    }

    fn has_decision_for(state: &AppState, job_id: &JobId) -> bool {
        state.notifications.iter().any(|notice| {
            notice
                .actions
                .iter()
                .any(|action| action.job_id() == Some(job_id))
        })
    }

    // Successful persist: the old job is superseded and the replacement's
    // pending operation is processed exactly as the plain Persisted arm does.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: true,
        },
    );
    assert_eq!(job_state_of(&state, &old_id), Some(JobState::Canceled));
    assert!(
        !has_decision_for(&state, &old_id),
        "the superseded decision is dismissed"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert!(pending.persisted, "the replacement is marked persisted");
    assert!(
        pending.conflict_check_pending,
        "the replacement's pending operation is processed as the Persisted arm does"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);

    // Failed persist without a backup (the old job was never in memory here):
    // the old job stays retryable, while the replacement's pending operation
    // is still processed as a plain persist failure does.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );
    assert_eq!(
        job_state_of(&state, &old_id),
        Some(JobState::Failed),
        "a failed persist must not supersede the old job"
    );
    assert!(
        has_decision_for(&state, &old_id),
        "the old job stays retryable after a failed persist"
    );
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.persisted),
        "the replacement still continues after a failed persist"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);

    // No superseded job: only the replacement's pending operation is processed.
    let (mut state, new_id, old_id) = seed();
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: None,
            persisted_ok: true,
        },
    );
    assert_eq!(job_state_of(&state, &old_id), Some(JobState::Failed));
    assert!(
        state
            .pending_operation
            .as_ref()
            .is_some_and(|pending| pending.persisted),
        "the replacement is marked persisted without a superseded job"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[cfg(test)]
fn stash_retained_retry_backup(
    state: &mut AppState,
    replacement: &JobId,
    saved: PendingFileOperation,
) {
    state.retained_retry_backup = Some(crate::state::RetainedRetryBackup {
        replacement_job_id: replacement.clone(),
        saved: Box::new(saved),
    });
}

#[test]
fn retained_replacement_persist_success_clears_backup_and_starts_replacement() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_630);
    let new_id = JobId(9_800_631);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.persisted = true;
    old_pending.failed = vec![0];
    // Stashed by the confirm path before installing the replacement.
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    let mut replacement = PendingFileOperation::new(
        new_id.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    replacement.retained_move = true;
    state.pending_operation = Some(replacement);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(old_id.clone())],
    );

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: true,
        },
    );

    assert!(
        state.retained_retry_backup.is_none(),
        "a successful persist consumes the backup"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Canceled)
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert_eq!(pending.job_id, new_id);
    assert!(pending.persisted);
    assert!(
        pending.conflict_check_pending,
        "the replacement is processed as the Persisted arm does"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[test]
fn retained_replacement_persist_failure_restores_backup_and_retry_routes_to_fresh_consent() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_620);
    let new_id = JobId(9_800_621);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    // The live failed operation, in memory only: the confirm path stashes a
    // clone before installing the replacement pending operation.
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.persisted = true;
    old_pending.failed = vec![0];
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    let mut replacement = PendingFileOperation::new(
        new_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    replacement.retained_move = true;
    state.pending_operation = Some(replacement);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Running),
    ] {
        let mut speed_samples = std::collections::VecDeque::new();
        if id == new_id {
            speed_samples.push_back((std::time::Instant::now(), 1024));
        }
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples,
            speed_bps: Some(1.0),
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(old_id.clone())],
    );

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );

    // The backup is restored verbatim; the replacement never starts.
    assert!(
        state.retained_retry_backup.is_none(),
        "the failed persist consumes the backup"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("restored failed operation");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].destination_path, item.destination_path);
    assert_eq!(
        pending.items[0].source.display_path,
        item.source.display_path
    );
    let replacement_entry = state
        .jobs
        .iter()
        .find(|job| job.id == new_id)
        .expect("replacement job entry");
    assert_eq!(
        replacement_entry.state,
        JobState::Failed,
        "the unpersisted replacement must not stay Running"
    );
    assert!(
        replacement_entry.speed_samples.is_empty() && replacement_entry.speed_bps.is_none(),
        "the replacement entry stops reporting speed"
    );
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "the old job stays retryable"
    );
    assert!(
        state.notifications.iter().any(|notice| notice
            .actions
            .iter()
            .any(|action| action.job_id() == Some(&old_id))),
        "the old Retry decision stays until fresh consent confirms"
    );
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-replacement-not-saved-title")),
        "a failed replacement persist notifies instead of starting"
    );

    // Retry(old) must route to the retained fresh-consent entry: the restored
    // pending stays installed and, on Linux, notifies unavailable without
    // writes (mirrors retained_retry_in_session_preserves_pending_and_notifies_unavailable).
    let _ = handle(&mut state, JobMessage::Retry(old_id.clone()));
    let pending = state
        .pending_operation
        .as_ref()
        .expect("retained Retry keeps the restored failed operation");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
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
            .any(|action| action.job_id() == Some(&old_id))),
        "the Retry decision stays until fresh consent confirms"
    );
    app_runtime().cancel_job(&new_id);
    app_runtime().cancel_job(&old_id);
}

#[test]
fn retained_replacement_late_failure_does_not_overwrite_newer_operation() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let old_id = JobId(9_800_640);
    let new_id = JobId(9_800_641);
    let other_id = JobId(9_800_642);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut old_pending = PendingFileOperation::new(
        old_id.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    old_pending.retained_move = true;
    old_pending.failed = vec![0];
    stash_retained_retry_backup(&mut state, &new_id, old_pending);
    // The replacement was canceled while its persist was pending, and a
    // different operation now owns the live slot.
    let other = PendingFileOperation::new(other_id.clone(), vec![item], false, None, 1);
    state.pending_operation = Some(other);
    for (id, job_state) in [
        (old_id.clone(), JobState::Failed),
        (new_id.clone(), JobState::Canceled),
        (other_id.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }

    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: new_id.clone(),
            supersedes: Some(old_id.clone()),
            persisted_ok: false,
        },
    );

    // The newer operation is untouched, the backup is dropped, and the
    // canceled replacement is not resurrected as Failed.
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(other_id.clone())
    );
    assert!(state.retained_retry_backup.is_none());
    let replacement = state.jobs.iter().find(|job| job.id == new_id).unwrap();
    assert_eq!(replacement.state, JobState::Canceled);
}

#[test]
fn retained_replacement_stale_success_leaves_newer_backup_untouched() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let a_old = JobId(9_800_660);
    let a_new = JobId(9_800_661);
    let b_old = JobId(9_800_662);
    let b_new = JobId(9_800_663);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut b_saved = PendingFileOperation::new(
        b_old.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_saved.retained_move = true;
    b_saved.persisted = true;
    b_saved.failed = vec![0];
    // Retry B stashed its backup and installed its replacement.
    stash_retained_retry_backup(&mut state, &b_new, b_saved);
    let mut b_pending = PendingFileOperation::new(
        b_new.clone(),
        vec![item],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_pending.retained_move = true;
    state.pending_operation = Some(b_pending);
    for (id, job_state) in [
        (a_old.clone(), JobState::Failed),
        (a_new.clone(), JobState::Running),
        (b_old.clone(), JobState::Failed),
        (b_new.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }

    // A delayed success for the superseded retry A arrives after B stashed.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: a_new.clone(),
            supersedes: Some(a_old.clone()),
            persisted_ok: true,
        },
    );

    // B's backup survives with its tag and saved operation intact, and B's
    // replacement still owns the live slot.
    let backup = state
        .retained_retry_backup
        .as_ref()
        .expect("newer retry backup survives a stale success");
    assert_eq!(backup.replacement_job_id, b_new);
    assert_eq!(backup.saved.job_id, b_old);
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(b_new.clone())
    );
    app_runtime().cancel_job(&a_new);
    app_runtime().cancel_job(&a_old);
    app_runtime().cancel_job(&b_new);
    app_runtime().cancel_job(&b_old);
}

#[test]
fn retained_replacement_stale_failure_preserves_newer_backup_until_own_failure() {
    use crate::state::{JobDisplayInfo, PendingFileItem, PendingFileOperation, PendingUndoAction};
    use crate::test_support::local_entry;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

    let mut state = AppState::default();
    let a_old = JobId(9_800_670);
    let a_new = JobId(9_800_671);
    let b_old = JobId(9_800_672);
    let b_new = JobId(9_800_673);
    let item = PendingFileItem {
        source: local_entry("/src/retained.txt", false).object_ref,
        destination_path: "/dst/retained.txt".to_owned(),
        installed_path: None,
        undoable: true,
    };
    let mut b_saved = PendingFileOperation::new(
        b_old.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_saved.retained_move = true;
    b_saved.persisted = true;
    b_saved.failed = vec![0];
    stash_retained_retry_backup(&mut state, &b_new, b_saved);
    let mut b_pending = PendingFileOperation::new(
        b_new.clone(),
        vec![item.clone()],
        true,
        Some(PendingUndoAction::RecordTransfer),
        1,
    );
    b_pending.retained_move = true;
    state.pending_operation = Some(b_pending);
    for (id, job_state) in [
        (b_old.clone(), JobState::Failed),
        (b_new.clone(), JobState::Running),
    ] {
        state.jobs.push(JobDisplayInfo {
            id,
            description: String::new(),
            state: job_state,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
    }
    state.add_notification(
        NotificationSeverity::Error,
        "failed".to_string(),
        "failed".to_string(),
        vec![NotificationAction::Retry(b_old.clone())],
    );

    // A delayed failure for the superseded retry A arrives while B owns the
    // live slot: B's backup must survive.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: a_new.clone(),
            supersedes: Some(a_old.clone()),
            persisted_ok: false,
        },
    );
    let backup = state
        .retained_retry_backup
        .as_ref()
        .expect("newer retry backup survives a stale failure");
    assert_eq!(backup.replacement_job_id, b_new);
    assert_eq!(backup.saved.job_id, b_old);
    assert_eq!(
        state.pending_operation.as_ref().map(|p| p.job_id.clone()),
        Some(b_new.clone())
    );

    // B's own persist failure still restores B's superseded operation.
    let _ = handle(
        &mut state,
        JobMessage::RetainedReplacementPersisted {
            job_id: b_new.clone(),
            supersedes: Some(b_old.clone()),
            persisted_ok: false,
        },
    );
    assert!(
        state.retained_retry_backup.is_none(),
        "the owning failure consumes the backup"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("restored failed operation");
    assert_eq!(pending.job_id, b_old);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == b_new)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "the unpersisted replacement must not stay Running"
    );
    app_runtime().cancel_job(&b_new);
    app_runtime().cancel_job(&b_old);
}
