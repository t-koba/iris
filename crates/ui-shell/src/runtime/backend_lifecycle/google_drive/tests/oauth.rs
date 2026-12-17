use super::*;
use tokio::sync::Notify;

#[test]
fn cached_access_refreshes_before_expiry_with_a_bounded_short_token_margin() {
    let now = SystemTime::UNIX_EPOCH + StdDuration::from_secs(10_000);
    let long =
        CachedAccess::new_at(ACCESS.into(), now + StdDuration::from_secs(3600), now).unwrap();
    assert_eq!(
        long.refresh_at.duration_since(now).unwrap(),
        StdDuration::from_secs(3570)
    );
    assert!(long.is_fresh(now));
    assert!(!long.is_fresh(long.refresh_at));

    let short = CachedAccess::new_at(ACCESS.into(), now + StdDuration::from_secs(20), now).unwrap();
    assert_eq!(
        short.refresh_at.duration_since(now).unwrap(),
        StdDuration::from_secs(10)
    );
    assert!(short.is_fresh(now));
    assert!(!short.is_fresh(short.refresh_at));
}

#[tokio::test]
async fn concurrent_requests_share_a_refresh_and_persist_rotation_with_the_same_grant() {
    let (_temp, runtime, store) = test_runtime();
    seed_secret(&store, SCOPE.as_str());
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = Arc::new(provider(
        &runtime,
        FakeRefresh {
            gate: Some(gate.clone()),
            ..FakeRefresh::with_replies([
                (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
                (ROTATED, Ok(fake_tokens(None, SCOPE))),
            ])
        },
    ));
    let first = tokio::spawn({
        let provider = provider.clone();
        async move { provider.access_token().await }
    });
    tokio::time::timeout(StdDuration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    let mut second = std::pin::pin!(provider.access_token());
    // Poll the second caller while the first owns the refresh lock.
    std::future::poll_fn(|cx| {
        assert!(second.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    first.abort(); // Must not abandon rotation or release the refresh lock prematurely.
    assert!(first.await.unwrap_err().is_cancelled());
    gate.1.notify_one();
    assert_eq!(
        tokio::time::timeout(StdDuration::from_secs(5), second)
            .await
            .unwrap(),
        Ok(ACCESS.into())
    );
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert_eq!(
        store.load(ID).unwrap().into_parts(),
        (ROTATED.into(), SCOPE.as_str().into())
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);

    provider
        .0
        .validity
        .lock()
        .unwrap()
        .access
        .as_mut()
        .unwrap()
        .refresh_at = SystemTime::UNIX_EPOCH;
    gate.1.notify_one();
    assert_eq!(provider.access_token().await, Ok(ACCESS.into()));
    assert!(provider
        .0
        .session
        .refresher
        .replies
        .lock()
        .unwrap()
        .is_empty());
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn provider_fails_closed_on_scope_and_credential_errors() {
    let (_temp, runtime, store) = test_runtime();
    let provider = provider(
        &runtime,
        FakeRefresh::with_replies([
            (REFRESH, Err(OAuthError::TokenTimeout)),
            (
                REFRESH,
                Ok(fake_tokens(Some(ROTATED), DriveScope::FullDrive)),
            ),
            (REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE))),
        ]),
    );
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    seed_secret(&store, DriveScope::FullDrive.as_str());
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    seed_secret(&store, SCOPE.as_str());
    assert_eq!(provider.access_token().await, Err(DriveError::Timeout));
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    store.fail_save.store(true, Ordering::Relaxed);
    assert_eq!(
        provider.access_token().await,
        Err(DriveError::TokenUnavailable)
    );
    assert!(provider.0.validity.lock().unwrap().access.is_none());
    assert!(provider
        .0
        .session
        .refresher
        .replies
        .lock()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn refresh_racing_with_revocation_neither_returns_nor_persists_a_token() {
    let (_temp, runtime, store) = test_runtime();
    seed_secret(&store, SCOPE.as_str());
    let gate = Arc::new((Notify::new(), Notify::new()));
    let provider = provider(
        &runtime,
        FakeRefresh {
            gate: Some(gate.clone()),
            ..FakeRefresh::with_replies([(REFRESH, Ok(fake_tokens(Some(ROTATED), SCOPE)))])
        },
    );
    let revoker = provider.revoker();
    let request = tokio::spawn({
        let provider = provider.clone();
        async move { provider.access_token().await }
    });
    tokio::time::timeout(StdDuration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    revoker.revoke();
    gate.1.notify_one();

    assert_eq!(request.await.unwrap(), Err(DriveError::TokenUnavailable));
    assert_eq!(
        store.load(ID).unwrap().into_parts(),
        (REFRESH.into(), SCOPE.as_str().into())
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 0);
    assert!(provider.0.validity.lock().unwrap().access.is_none());
}
