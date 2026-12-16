use super::*;

/// Windows-only Jobs-UI discard fixture: a real retained Move confirmed through
/// `RetainedMoveProposal::propose`/`confirm` (the same API the transfer crate's
/// `retained_proposal_*` tests use), journaled to `<source_root>/jobs.sqlite3`
/// so a fresh `AppRuntime::initialize_in` over the same store dir sees the row.
/// Returns the two roots, the previewed recovery sibling directory and the
/// moved payload for the end-state assertions.
#[cfg(all(windows, test))]
async fn retained_discard_jobs_lifecycle_parts() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    &'static [u8],
) {
    use iris_backends::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::BackendAdapter;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
    use iris_core_domain::types::progress::ProgressInfo;
    use iris_transfer::executor::{RetainedMoveProposal, TransferControl};

    const PAYLOAD: &[u8] = b"jobs ui discard lifecycle";
    let source_root = tempfile::tempdir().expect("create discard-lifecycle source tempdir");
    let destination_root =
        tempfile::tempdir().expect("create discard-lifecycle destination tempdir");
    std::fs::write(source_root.path().join("source.bin"), PAYLOAD)
        .expect("write discard-lifecycle source");
    std::fs::create_dir(destination_root.path().join("parent"))
        .expect("create discard-lifecycle destination parent");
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
        .expect("list discard-lifecycle source entry");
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
    .expect("reserve discard-lifecycle destination");
    // The reopened runtime below opens `<dir>/jobs.sqlite3`, so journal here.
    let store = std::sync::Arc::new(
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite3"))
            .expect("open discard-lifecycle job store"),
    );
    let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
        .await
        .expect("propose discard-lifecycle move");
    let sibling = proposal.review().2.to_owned();
    let control = TransferControl::new();
    let (tx, _) = tokio::sync::watch::channel(ProgressInfo::single_file(0, None, false));
    let result = proposal
        .confirm(&control, &tx)
        .await
        .expect("confirm discard-lifecycle move");
    assert!(
        result.removed_pinned_source,
        "confirming the retained move removes the pinned source"
    );
    assert_eq!(
        std::fs::read(destination_root.path().join("parent/moved.bin"))
            .expect("read the moved destination"),
        PAYLOAD,
        "the destination carries the moved bytes"
    );
    drop(store);
    (source_root, destination_root, sibling, PAYLOAD)
}

/// Windows-only Jobs-UI discard path: a user discards a retained original
/// through the real Move-records message flow — `InspectMoves`/`MoveLoaded`
/// then `SelectedMove` with `Check`/`Checked`/`Ask`/`Confirm`/`Finished` —
/// instead of the backend `check_selected`/`discard_selected` functions
/// directly (those stay covered by
/// `retained_proposal_discard_lifecycle_removes_empty_sibling_after_restart`
/// in the transfer crate, which this test complements without duplicating).
/// Every state transition below goes through `handle`: the listing reply is
/// the reopened runtime's own `move_record_after` bridge call, while the Check
/// and Confirm replies are the messages their returned `Task`s emit when
/// polled to completion, so the test fails if `handle` returns `Task::none`,
/// addresses the wrong record, or maps a completion to the wrong message.
#[cfg(windows)]
#[tokio::test]
async fn retained_discard_jobs_lifecycle_discard_through_records() {
    use crate::messages::JobMessage::*;
    use crate::messages::MoveAction::*;
    use crate::messages::MoveOperation::DiscardRetained;
    use iced::futures::StreamExt;
    use iris_transfer::move_recovery::VerifiedLocation::Retained;

    let (source_root, destination_root, sibling, payload) =
        retained_discard_jobs_lifecycle_parts().await;
    // Reopen: a fresh runtime over the same store dir sees the journaled row.
    // The Check/Confirm dispatches below bind their Tasks to it.
    let runtime = crate::runtime::AppRuntime::initialize_in(source_root.path());
    let mut state = AppState::default();
    let _ = sidebar::handle(&mut state, SidebarMessage::ToggleJobs);
    let listed_token = |state: &AppState| {
        let MoveInspection::Record { token, .. } = &state.move_inspection else {
            panic!("expected a listed move record");
        };
        token.clone()
    };

    // A user opens the Move records: exactly the one confirmed retained row.
    let _ = handle(&mut state, InspectMoves);
    let MoveInspection::Loading(request) = &state.move_inspection else {
        panic!("opening the records starts a listing");
    };
    let request = request.clone();
    let listed = runtime
        .move_record_after(None, false)
        .expect("list move records through the Jobs bridge")
        .expect("exactly the confirmed retained row");
    assert!(!listed.has_next, "the journal holds a single move record");
    let selected = listed.selected.clone();
    let _ = handle(&mut state, MoveLoaded(request, Ok(Some(listed))));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Unchecked,
                ..
            }
        ),
        "the listed record starts unchecked"
    );

    // A user runs Check: the returned Task verifies the retained copy through
    // the bridge against the reopened runtime.
    let request = listed_token(&state);
    let check_task = crate::runtime::with_test_jobs_runtime(&runtime, || {
        handle(&mut state, SelectedMove(request, Check))
    });
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Checking,
                ..
            }
        ),
        "check starts verifying the selected record"
    );
    let Some(mut check_stream) = iced_runtime::task::into_stream(check_task) else {
        panic!("Check must return a runnable Task, not Task::none");
    };
    let mut check_messages = Vec::new();
    while let Some(action) = check_stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            check_messages.push(message);
        }
    }
    assert_eq!(
        check_messages.len(),
        1,
        "the Check Task emits exactly its completion"
    );
    let Some(crate::messages::Message::Job(SelectedMove(check_token, Checked(verified)))) =
        check_messages.pop()
    else {
        panic!("the Check Task must complete with SelectedMove(_, Checked(_))");
    };
    assert!(
        Arc::ptr_eq(&check_token, &listed_token(&state)),
        "the Check completion addresses the dispatched attempt"
    );
    assert_eq!(
        verified,
        Some(Retained),
        "the retained copy verifies through the Jobs bridge"
    );
    let _ = handle(&mut state, SelectedMove(check_token, Checked(verified)));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Checked(Some(Retained)),
                ..
            }
        ),
        "the checked record offers the retained recovery"
    );

    // A user confirms the discard prompt: the returned Task removes the row
    // through the bridge against the reopened runtime.
    let request = listed_token(&state);
    let _ = handle(&mut state, SelectedMove(request, Ask(DiscardRetained)));
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Confirming(DiscardRetained),
                ..
            }
        ),
        "asking to discard prompts for confirmation"
    );
    let request = listed_token(&state);
    let confirm_task = crate::runtime::with_test_jobs_runtime(&runtime, || {
        handle(&mut state, SelectedMove(request, Confirm(DiscardRetained)))
    });
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Running(DiscardRetained),
                ..
            }
        ),
        "confirming the discard runs it"
    );
    let Some(mut confirm_stream) = iced_runtime::task::into_stream(confirm_task) else {
        panic!("Confirm must return a runnable Task, not Task::none");
    };
    let mut confirm_messages = Vec::new();
    while let Some(action) = confirm_stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            confirm_messages.push(message);
        }
    }
    assert_eq!(
        confirm_messages.len(),
        1,
        "the Confirm Task emits exactly its completion"
    );
    let Some(crate::messages::Message::Job(SelectedMove(confirm_token, Finished(op, discarded)))) =
        confirm_messages.pop()
    else {
        panic!("the Confirm Task must complete with SelectedMove(_, Finished(..))");
    };
    assert_eq!(
        op, DiscardRetained,
        "the Confirm Task completes the discard it was dispatched for"
    );
    assert!(
        discarded,
        "discarding through the Jobs bridge removes the row"
    );
    assert!(
        Arc::ptr_eq(&confirm_token, &listed_token(&state)),
        "the Confirm completion addresses the dispatched attempt"
    );
    let _ = handle(
        &mut state,
        SelectedMove(confirm_token, Finished(op, discarded)),
    );
    assert!(
        matches!(
            state.move_inspection,
            MoveInspection::Record {
                check: MoveCheck::Outcome(DiscardRetained, true),
                ..
            }
        ),
        "the discard completes through the records flow"
    );

    // Restart view: the row, the retained copy and its now-empty sibling are
    // gone while the destination keeps the moved bytes.
    drop(runtime);
    let store =
        iris_jobstore::writer_task::JobStore::open(&source_root.path().join("jobs.sqlite3"))
            .expect("reopen the discard-lifecycle job store");
    assert!(
        store
            .move_recoveries(None, 2)
            .expect("list move records after discard")
            .is_empty(),
        "the discarded row is gone after reopening the store"
    );
    let (_, retained) = selected
        .paths()
        .expect("recovery paths of the discarded row");
    assert!(
        !retained.try_exists().expect("probe the retained copy"),
        "the retained original is discarded"
    );
    assert!(
        !sibling.try_exists().expect("probe the recovery sibling"),
        "the now-empty sibling is removed"
    );
    assert_eq!(
        std::fs::read(destination_root.path().join("parent/moved.bin"))
            .expect("read the moved destination"),
        payload,
        "the destination keeps the moved bytes"
    );
}
