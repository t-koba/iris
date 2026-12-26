use super::*;

/// Windows-only retained-retry consent guards (seq905): `try_start_retained_move`
/// (pending_ops.rs), `handle_retained_move_ready` and `handle_retained_move_confirm`
/// (file_actions.rs) each let the live failed pending operation stay installed
/// exactly when its job is the superseded one. These tests drive the real message
/// handlers through `crate::update::update` with real pinned proposals built like
/// `iris-transfer::executor::tests::proposal_parts`, so reverting any guard to
/// reject-all-pending fails them. They only run on Windows (CI windows-minimal);
/// elsewhere they compile out.
#[cfg(all(windows, test))]
async fn retained_retry_consent_proposal_parts() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    crate::state::PendingFileItem,
    crate::runtime::RetainedProposal,
    (String, String, String),
) {
    use iris_backends::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let source_root = tempfile::tempdir().expect("create retained-retry source tempdir");
    let destination_root = tempfile::tempdir().expect("create retained-retry destination tempdir");
    std::fs::write(
        source_root.path().join("source.bin"),
        b"retained retry consent",
    )
    .expect("write retained-retry source");
    std::fs::create_dir(destination_root.path().join("parent"))
        .expect("create retained-retry destination parent");
    let src_id = BackendId("local-pin-src".to_string());
    let source = std::sync::Arc::new(LocalFsAdapter::new(
        source_root.path().to_path_buf(),
        src_id.clone(),
    ));
    // Listings carry the exact directory-entry key the pin binds to.
    let root = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: src_id.clone(),
            stable_id: StableId("root".to_string()),
        },
        parent_stable_id: None,
        display_path: String::new(),
    };
    let page = source
        .list_names(&root, None)
        .await
        .expect("list retained-retry source entry");
    let unpinned = page
        .entries
        .iter()
        .find_map(|entry| {
            let named = entry.name();
            (named.name == "source.bin").then(|| named.object_ref.clone())
        })
        .expect("missing listed entry source.bin");
    let held = LocalFsAdapter::new(
        destination_root.path().to_path_buf(),
        BackendId("local-pin-dst".to_string()),
    )
    .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
    .expect("reserve retained-retry destination");
    let store = std::sync::Arc::new(
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite"))
            .expect("open retained-retry job store"),
    );
    let proposal =
        iris_transfer::executor::RetainedMoveProposal::propose(source, &unpinned, store, held)
            .await
            .expect("propose retained-retry move");
    let (source_physical, destination_physical, recovery_physical) = proposal.review();
    let review = (
        source_physical.to_string_lossy().into_owned(),
        destination_physical.to_string_lossy().into_owned(),
        recovery_physical.to_string_lossy().into_owned(),
    );
    let item = crate::state::PendingFileItem {
        replay_source: None,
        source: unpinned,
        destination_path: destination_root
            .path()
            .join("parent")
            .join("moved.bin")
            .to_string_lossy()
            .into_owned(),
        installed_path: None,
        undoable: true,
    };
    (
        source_root,
        destination_root,
        item,
        crate::runtime::RetainedProposal::Local(Box::new(proposal)),
        review,
    )
}

/// A live failed retained pending operation, as left by a failed retained Move.
#[cfg(all(windows, test))]
fn retained_retry_consent_failed_pending(
    job_id: &JobId,
    item: crate::state::PendingFileItem,
) -> crate::state::PendingFileOperation {
    let mut pending = crate::state::PendingFileOperation::new(
        job_id.clone(),
        vec![item],
        true,
        Some(crate::state::PendingUndoAction::RecordTransfer),
        1,
    );
    pending.retained_move = true;
    pending.persisted = true;
    pending.failed = vec![0];
    pending
}

/// The failed Jobs entry for a superseded job, as left by a failed retained Move.
#[cfg(all(windows, test))]
fn retained_retry_consent_seed_failed_job(state: &mut AppState, job_id: &JobId) {
    use crate::state::JobDisplayInfo;
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_core_domain::types::transfer::JobState;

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
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_ready_accepts_live_failed_pending() {
    use crate::messages::Message;
    use crate::state::DialogState;

    let old_id = JobId(9_801_101);
    let new_id = JobId(9_801_102);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.retained_move_preparing = Some(new_id.clone());
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(
        &mut state,
        Message::RetainedMoveReady(new_id.clone(), item, Ok(review), Some(old_id.clone())),
    );

    // Guard 2 accept: the live failed operation stays installed while the fresh
    // consent dialog opens for the superseding job.
    let dialog = state
        .active_dialog
        .as_ref()
        .expect("retained consent dialog for the superseding job");
    assert!(
        matches!(
            dialog,
            DialogState::RetainedMoveConfirm {
                job_id,
                supersedes: Some(superseded),
                ..
            } if *job_id == new_id && *superseded == old_id
        ),
        "dialog confirms the new job superseding the failed one, got {dialog:?}"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "the preparing marker resolves into the dialog"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("live failed operation stays installed");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    app_runtime().remove_retained_move_proposal(&new_id);
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_ready_rejects_different_pending() {
    use crate::messages::Message;

    let old_id = JobId(9_801_201);
    let other_id = JobId(9_801_202);
    let new_id = JobId(9_801_203);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);
    state.retained_move_preparing = Some(new_id.clone());
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(
        &mut state,
        Message::RetainedMoveReady(new_id.clone(), item, Ok(review), Some(old_id.clone())),
    );

    // Guard 2 reject: another job owns the lifecycle, so the prompt is stale.
    assert!(
        state.active_dialog.is_none(),
        "a stale retained prompt never opens a dialog"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "a stale prompt still resolves the preparing marker"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "a stale retained prompt notifies instead of consenting"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "the stale proposal is released"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_confirm_replaces_superseded_pending() {
    use crate::messages::Message;
    use crate::state::{DialogState, PendingFileItem};
    use crate::test_support::local_entry;
    use iris_core_domain::types::transfer::JobState;

    let old_id = JobId(9_801_301);
    let new_id = JobId(9_801_302);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    // The live operation still carries the old failed item; the dialog carries the
    // fresh consent item, so the test proves the replacement is installed.
    let stale_item = PendingFileItem::new(
        local_entry("/src/retained.txt", false).object_ref,
        "/dst/retained.txt".to_owned(),
    );
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, stale_item));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item: item.clone(),
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    // The persist task is async; the handler only installs the replacement, so the
    // returned task is discarded without executing it.
    let _ = crate::update::update(&mut state, Message::ConfirmRetainedMove(new_id.clone()));

    // Guard 3 accept: fresh consent replaces the superseded pending operation.
    assert!(
        state.active_dialog.is_none(),
        "confirming fresh consent closes the dialog"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("replacement pending operation");
    assert_eq!(pending.job_id, new_id);
    assert!(pending.retained_move);
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].destination_path, item.destination_path);
    assert_eq!(
        pending.items[0].source.display_path,
        item.source.display_path
    );
    let entry = state
        .jobs
        .iter()
        .find(|job| job.id == new_id)
        .expect("replacement job entry");
    assert_eq!(entry.state, JobState::Running);
    app_runtime().remove_retained_move_proposal(&new_id);
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_confirm_rejects_different_pending() {
    use crate::messages::Message;
    use crate::state::DialogState;

    let old_id = JobId(9_801_401);
    let other_id = JobId(9_801_402);
    let new_id = JobId(9_801_403);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item,
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    let _ = crate::update::update(&mut state, Message::ConfirmRetainedMove(new_id.clone()));

    // Guard 3 reject: another job owns the lifecycle, so nothing is replaced.
    assert!(
        state.active_dialog.is_none(),
        "the stale prompt is dismissed"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.title == tr("retained-move-unavailable-title")),
        "a stale retained confirm notifies instead of replacing"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "the stale proposal is released"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn retained_retry_consent_cancel_keeps_failed_pending_and_releases_proposal() {
    use crate::messages::{DialogMessage, Message};
    use crate::state::DialogState;
    use iris_core_domain::types::transfer::JobState;

    let old_id = JobId(9_801_501);
    let new_id = JobId(9_801_502);
    let (_source_root, _destination_root, item, proposal, review) =
        retained_retry_consent_proposal_parts().await;
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);
    state.active_dialog = Some(DialogState::RetainedMoveConfirm {
        job_id: new_id.clone(),
        source: review.0.clone(),
        destination: review.1.clone(),
        recovery: review.2.clone(),
        item,
        supersedes: Some(old_id.clone()),
    });
    app_runtime().store_retained_move_proposal(&new_id, proposal);

    state.mapped_move_tail = Some((
        new_id.clone(),
        vec![state.pending_operation.as_ref().expect("old job").items[0].clone()].into_iter(),
    ));
    // The dialog Cancel button sends `DialogMessage::Close`; the update garbage
    // collector then releases the proposal keyed by the dismissed dialog.
    let _ = crate::update::update(&mut state, Message::Dialog(DialogMessage::Close));

    assert!(
        state.active_dialog.is_none(),
        "canceling consent closes the dialog"
    );
    assert!(
        state.mapped_move_tail.is_none(),
        "cancel also stops the remaining selection"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "no prompt is left preparing after cancel"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the failed job stays retryable after cancel");
    assert_eq!(pending.job_id, old_id);
    assert!(pending.retained_move);
    assert_eq!(pending.failed, vec![0]);
    assert_eq!(
        state
            .jobs
            .iter()
            .find(|job| job.id == old_id)
            .map(|job| job.state.clone()),
        Some(JobState::Failed),
        "cancel never supersedes the failed job"
    );
    assert!(
        app_runtime().take_retained_move_proposal(&new_id).is_none(),
        "canceling consent releases the proposal"
    );
}

/// Serializes the parallel retained try-start guard tests sharing the `subst`
/// fixture: the guard is acquired before the free-letter probe and held in the
/// drive struct until unmap on drop, so two tests can never pick (or unmap)
/// the same letter concurrently.
#[cfg(all(windows, test))]
static SUBST_FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A second drive faked with `subst` for the cross-drive retained entry guard:
/// backend identity is derived per drive letter, so one drive letter can never
/// satisfy the distinct-backend gate. The mapping is removed on drop.
#[cfg(all(windows, test))]
struct RetainedRetryConsentSubstDrive {
    letter: char,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(all(windows, test))]
impl RetainedRetryConsentSubstDrive {
    fn map(target: &std::path::Path) -> Self {
        let guard = SUBST_FIXTURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // First free data letter, upper block first to avoid low-letter churn;
        // every `D..=Z` letter is probed via existence (`C` is skipped as the
        // system drive and never appears in the candidate list).
        for letter in [
            'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L',
            'M', 'N', 'O', 'P', 'Q', 'R',
        ] {
            if std::path::Path::new(&format!("{letter}:\\")).exists() {
                continue;
            }
            // Invoke subst.exe directly: wrapping in manually quoted
            // `cmd /C` arguments mangles the target path.
            let status = std::process::Command::new("subst")
                .arg(format!("{letter}:"))
                .arg(target)
                .status()
                .expect("run subst for retained-retry try-start");
            assert!(
                status.success(),
                "subst must map drive {letter}: for retained-retry try-start"
            );
            assert!(
                std::path::Path::new(&format!("{letter}:\\")).exists(),
                "the subst drive {letter}: is visible for retained-retry try-start"
            );
            return Self {
                letter,
                _guard: guard,
            };
        }
        panic!("no free drive letter for retained-retry try-start");
    }
}

#[cfg(all(windows, test))]
impl Drop for RetainedRetryConsentSubstDrive {
    fn drop(&mut self) {
        let spec = format!("{}:", self.letter);
        let _ = std::process::Command::new("subst")
            .args([spec.as_str(), "/D"])
            .status();
    }
}

/// Eligible cross-drive retained item shared by the try-start guard tests: an
/// existing regular source file with an absent destination on a subst-mapped
/// second drive, so `retained_move_applies` accepts it and only the guard under
/// test can reject the start.
#[cfg(all(windows, test))]
fn eligible_retained_fixture() -> (
    tempfile::TempDir,
    RetainedRetryConsentSubstDrive,
    crate::state::PendingFileItem,
) {
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    let dir = tempfile::tempdir().expect("create retained-retry try-start tempdir");
    let source_path = dir.path().join("source.bin");
    std::fs::write(&source_path, b"retained retry try-start")
        .expect("write retained-retry try-start source");
    let drive = RetainedRetryConsentSubstDrive::map(dir.path());
    let destination = format!("{}:\\moved.bin", drive.letter);
    // Backend identity mirrors `local_backend_for_path`: one id per drive letter.
    let src_drive = match source_path.components().next() {
        Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
                char::from(letter)
            }
            _ => panic!("retained-retry try-start source has no drive letter"),
        },
        _ => panic!("retained-retry try-start source has no drive prefix"),
    };
    let source = ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId(format!("local:{src_drive}:\\")),
            stable_id: StableId(source_path.to_string_lossy().into_owned()),
        },
        parent_stable_id: None,
        display_path: source_path.to_string_lossy().into_owned(),
    };
    let item = crate::state::PendingFileItem::new(source, destination);
    (dir, drive, item)
}

#[cfg(windows)]
#[test]
fn finishing_one_mapped_move_requires_new_consent_for_the_next() {
    let (_dir, _drive, item) = eligible_retained_fixture();
    let id = JobId(9_801_605);
    let mut state = AppState::default();
    let mut pending = retained_retry_consent_failed_pending(&id, item.clone());
    pending.failed.clear();
    pending.current_index = 1;
    state.pending_operation = Some(pending);
    state.mapped_move_tail = Some((id.clone(), vec![item].into_iter()));
    let _ = super::file_ops::process_pending_operation(&mut state);
    assert!(state.pending_operation.is_none());
    assert_ne!(state.retained_move_preparing.expect("next review"), id);
}

#[cfg(windows)]
#[test]
fn retained_retry_consent_try_start_accepts_pending_equal_to_supersedes() {
    use crate::state::PendingUndoAction;

    let (_dir, _drive, item) = eligible_retained_fixture();
    let old_id = JobId(9_801_601);
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(&old_id, item.clone()));
    retained_retry_consent_seed_failed_job(&mut state, &old_id);

    // Guard 1 accept: the live failed job is the superseded one, so the fresh
    // prompt starts preparing instead of being rejected as busy. The returned
    // task only prepares the proposal when polled; it is discarded here.
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(old_id.clone()),
    );
    assert!(
        task.is_some(),
        "fresh consent prepares while the superseded job stays installed"
    );
    let preparing = state
        .retained_move_preparing
        .clone()
        .expect("the preparing marker is set");
    assert_ne!(preparing, old_id);
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the superseded job stays installed");
    assert_eq!(pending.job_id, old_id);
    assert_eq!(pending.failed, vec![0]);
    drop(task);
}

#[cfg(windows)]
#[test]
fn retained_retry_consent_try_start_rejects_different_pending() {
    use crate::state::PendingUndoAction;

    let (_dir, _drive, item) = eligible_retained_fixture();
    let old_id = JobId(9_801_701);
    let other_id = JobId(9_801_702);
    let mut state = AppState::default();
    state.pending_operation = Some(retained_retry_consent_failed_pending(
        &other_id,
        item.clone(),
    ));
    retained_retry_consent_seed_failed_job(&mut state, &other_id);

    // Guard 1 reject: another job owns the lifecycle, so no fresh prompt starts.
    // The item is eligible, so only the pending guard can reject here.
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(old_id.clone()),
    );
    assert!(
        task.is_none(),
        "fresh consent never starts over a different pending job"
    );
    assert!(
        state.retained_move_preparing.is_none(),
        "a rejected start sets no preparing marker"
    );
    let pending = state
        .pending_operation
        .as_ref()
        .expect("the other job stays installed");
    assert_eq!(pending.job_id, other_id);
    assert_eq!(pending.failed, vec![0]);

    // A prompt that is already preparing also refuses a second start. The
    // pending job matches `supersedes` and the item is eligible, so only the
    // preparing guard can reject here.
    state.retained_move_preparing = Some(JobId(9_801_703));
    let task = super::file_ops::try_start_retained_move(
        &mut state,
        std::slice::from_ref(&item),
        true,
        &Some(PendingUndoAction::RecordTransfer),
        Some(other_id.clone()),
    );
    assert!(
        task.is_none(),
        "fresh consent never starts while a prompt is preparing"
    );
    state.retained_move_preparing = None;
}
