use super::*;
use crate::messages::DirectoryMessage;
use crate::runtime::{
    install_cancel_after_destination_write, install_post_resolution_pause, remove_pause_hook,
    TransferFailure, TransferWriteOutcome,
};
use crate::state::DirectoryTarget;
use crate::test_support::{local_entry, synthetic_remote_entry};

use iris_core_domain::types::transfer::{JobId, TaskState};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::{PendingFileItem, PendingFileOperation, PendingUndoAction, ThumbnailCacheKey};
use crate::undo::{UndoItem, UndoOpKind, UndoableOp};

#[test]
fn unavailable_job_recovery_is_distinct_from_an_empty_queue_and_browsing_continues() {
    let mut state = AppState::default();
    let target = state.pane(0).directory_target();

    let _ = update(
        &mut state,
        DirectoryMessage::RestoredJobsLoaded(Err("journal read failed".into())).into(),
    );
    assert!(state.jobs.is_empty());
    assert_eq!(
        state.notifications[0].title,
        tr("job-recovery-unavailable-title")
    );

    let _ = update(
        &mut state,
        DirectoryMessage::Polled {
            target,
            request: None,
            entries: Vec::new(),
        }
        .into(),
    );
    assert!(matches!(state.pane(0).load_state, PaneLoadState::Loaded));
    assert_eq!(state.notifications.len(), 1);
}

mod filters_and_gps;
mod navigation;
mod palettes_and_menus;
mod preview_and_rename;
mod settings_and_connections;
mod transfers;
mod undo_replay;

fn running_transfer(state: &mut AppState, item_count: usize, max_in_flight: usize) -> JobId {
    static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(8_000_000);
    let job_id = JobId(NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed));
    let items = (0..item_count)
        .map(|index| {
            PendingFileItem::new(
                local_entry(&format!("/src/{index}"), false).object_ref,
                format!("/dst/{index}"),
            )
        })
        .collect();
    let mut pending = PendingFileOperation::new(job_id.clone(), items, false, None, max_in_flight);
    pending.persisted = true;
    pending.remember_resolution = Some(ConflictResolution::Overwrite);
    state.pending_operation = Some(pending);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Running,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(item_count as u64),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    job_id
}

/// Collects a task's output messages so a test can dispatch the one it is exercising.
async fn collect_task_messages(task: Task<Message>) -> Vec<Message> {
    use iced::futures::StreamExt;

    let Some(mut stream) = iced_runtime::task::into_stream(task) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    while let Some(action) = stream.next().await {
        let iced_runtime::Action::Output(message) = action else {
            continue;
        };
        messages.push(message);
    }
    messages
}

/// Drives a copy up to its completion message without applying it.
async fn start_one_item_copy(
    state: &mut AppState,
    source: &std::path::Path,
    destination: &std::path::Path,
    expect_conflict: bool,
    undo_action: Option<PendingUndoAction>,
) -> (JobId, Message) {
    let (job_id, checked) = check_one_item_copy(state, source, destination, undo_action).await;
    let transfer = update(state, checked);
    assert_eq!(state.active_dialog.is_some(), expect_conflict);
    let task = if expect_conflict {
        // Overwrite merges the children into the directory that was already there.
        file_ops::apply_conflict_resolution(state, ConflictResolution::Overwrite)
    } else {
        transfer
    };
    let completion = collect_task_messages(task)
        .await
        .into_iter()
        .find(|message| matches!(message, Message::PendingItemCompleted(..)))
        .expect("item completion");
    (job_id, completion)
}

async fn check_one_item_copy(
    state: &mut AppState,
    source: &std::path::Path,
    destination: &std::path::Path,
    undo_action: Option<PendingUndoAction>,
) -> (JobId, Message) {
    let start = start_pending_file_operation_with_undo_action(
        state,
        vec![PendingFileItem::new(
            local_entry(source.to_str().unwrap(), source.is_dir()).object_ref,
            destination.to_str().unwrap().to_owned(),
        )],
        false,
        undo_action,
    );
    let job_id = state
        .pending_operation
        .as_ref()
        .expect("pending job")
        .job_id
        .clone();
    let persisted = collect_task_messages(start)
        .await
        .into_iter()
        .find(|message| {
            matches!(
                message,
                Message::Job(crate::messages::JobMessage::Persisted(_))
            )
        })
        .expect("persisted job");
    let checked = collect_task_messages(update(state, persisted))
        .await
        .into_iter()
        .find(|message| matches!(message, Message::ConflictCheckCompleted(..)))
        .expect("conflict check");
    (job_id, checked)
}

fn next_job(state: &mut AppState, base: u64) -> JobId {
    static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_600_000);
    let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed) + base);
    state.jobs.push(JobDisplayInfo {
        id: job_id.clone(),
        description: String::new(),
        state: JobState::Running,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: Some(1),
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
    job_id
}
