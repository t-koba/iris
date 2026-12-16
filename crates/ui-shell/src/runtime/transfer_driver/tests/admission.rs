use super::*;

#[tokio::test]
async fn cancel_before_first_transfer_registration_prevents_writes_and_source_deletion() {
    // Exercise the old preflight window where no control existed yet. Real preflight
    // now follows registration, so the hook holds admission immediately before it.
    assert_canceled_admission(AdmissionStage::BeforeRegistration, 9_100_000).await;
}

#[tokio::test]
async fn cancel_during_transfer_preflight_prevents_control_resurrection_and_writes() {
    assert_canceled_admission(AdmissionStage::Preflight, 9_100_010).await;
}

#[tokio::test]
async fn cancel_then_resume_rejects_a_stale_dispatched_item() {
    let runtime = app_runtime();
    let job_id = JobId(9_100_030);
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    std::fs::write(&source, b"source content").unwrap();

    let hook = AdmissionHook::install(&job_id, AdmissionStage::BeforeRegistration);

    let dispatch = || {
        Arc::clone(runtime).apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source: local_ref(&source),
                destination_path: destination.to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            },
            false,
            ConflictResolution::Overwrite,
            0,
        )
    };
    // Hold one dispatch immediately before admission and leave another unpolled.
    let stale = tokio::spawn(dispatch());
    let unpolled = dispatch();
    tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
        .await
        .unwrap();

    // Cancel then explicitly resume: a fresh lifecycle starts while the old dispatch
    // is still stalled before admission.
    runtime.cancel_job(&job_id);
    runtime.resume_job(&job_id);
    hook.release.notify_one();

    let result = tokio::time::timeout(StdDuration::from_secs(10), stale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result
            .expect_err("stale dispatch must not transfer")
            .message(),
        STALE_TRANSFER_DISPATCH
    );
    assert_eq!(
        unpolled
            .await
            .expect_err("queued dispatch must not transfer")
            .message(),
        STALE_TRANSFER_DISPATCH
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"source content");
    assert!(!destination.exists());

    dispatch()
        .await
        .expect("post-resume dispatch must transfer");
    assert_eq!(std::fs::read(&destination).unwrap(), b"source content");
    runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn resume_after_preflight_admission_makes_stale_cancellation_benign() {
    let runtime = app_runtime();
    let job_id = JobId(9_100_040);
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    std::fs::write(&source, b"source content").unwrap();

    let hook = AdmissionHook::install(&job_id, AdmissionStage::Preflight);
    let pending = tokio::spawn(Arc::clone(runtime).apply_pending_item(
        job_id.clone(),
        0,
        PendingFileItem {
            source: local_ref(&source),
            destination_path: destination.to_str().unwrap().to_owned(),
            installed_path: None,
            undoable: true,
        },
        true,
        ConflictResolution::Overwrite,
        0,
    ));
    tokio::time::timeout(StdDuration::from_secs(10), hook.entered.notified())
        .await
        .unwrap();
    assert!(has_active_transfer(&job_id));
    runtime.cancel_job(&job_id);
    runtime.resume_job(&job_id);
    hook.release.notify_one();

    let error = tokio::time::timeout(StdDuration::from_secs(10), pending)
        .await
        .unwrap()
        .unwrap()
        .expect_err("stale admission must not transfer");
    assert_eq!(error.message(), STALE_TRANSFER_DISPATCH);
    assert_eq!(std::fs::read(&source).unwrap(), b"source content");
    assert!(!destination.exists());
    runtime.cancel_job(&job_id);
}

#[tokio::test]
async fn transfer_admission_scopes_controls_and_preserves_pause_and_fresh_resume() {
    let runtime = app_runtime();
    let job_id = JobId(9_100_020);
    runtime
        .job_manager
        .track_job(job_id.clone(), JobState::Running, 1, None, vec![]);
    let first = runtime.admit_transfer(&job_id).unwrap();
    runtime.pause_job(&job_id);
    assert!(*first.control().pause_receiver().borrow());
    drop(first);
    assert!(!has_active_transfer(&job_id));
    let paused = runtime.admit_transfer(&job_id).unwrap();
    assert!(*paused.control().pause_receiver().borrow());
    let concurrent = runtime.admit_transfer(&job_id).unwrap();
    drop(paused);
    assert!(has_active_transfer(&job_id));
    runtime.resume_job(&job_id);
    assert!(!*concurrent.control().pause_receiver().borrow());
    runtime.cancel_job(&job_id);
    assert!(concurrent.control().cancel_token().is_cancelled());
    runtime.pause_job(&job_id);
    runtime.fail_job(&job_id);
    runtime.complete_job(&job_id);
    assert_eq!(
        runtime.job_manager.get_state(&job_id),
        Some(JobState::Canceled)
    );
    for state in [JobState::Running, JobState::WaitingRemote] {
        assert_eq!(
            runtime
                .set_transfer_job_state(&job_id, concurrent.control(), state)
                .unwrap_err(),
            "transfer canceled"
        );
    }
    runtime.resume_job(&job_id);
    let fresh = runtime.admit_transfer(&job_id).unwrap();
    assert!(!fresh.control().cancel_token().is_cancelled());
    assert!(concurrent.control().cancel_token().is_cancelled());
    drop(concurrent);
    assert!(has_active_transfer(&job_id));
    drop(fresh);
    assert!(!has_active_transfer(&job_id));

    let temp = tempfile::tempdir().unwrap();
    let error = Arc::clone(runtime)
        .apply_pending_item(
            job_id.clone(),
            0,
            PendingFileItem {
                source: local_ref(temp.path()),
                destination_path: temp.path().join("child").to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            },
            true,
            ConflictResolution::Overwrite,
            0,
        )
        .await
        .unwrap_err();
    assert!(error
        .message()
        .contains("into itself or one of its descendants"));
    assert!(!has_active_transfer(&job_id));
}
