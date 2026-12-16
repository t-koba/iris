use super::*;

// Poll once to establish queue order without sleeps or task scheduling assumptions.
async fn poll_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    let mut future = future;
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn actor_expired_credit_starved_head_releases_live_close() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(20));
    let mut blocked = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
    poll_pending(blocked.as_mut()).await;
    let mut longer = actor.clone();
    longer.config.request_timeout = Duration::from_secs(2);
    let mut close = Box::pin(longer.request(Smb2Command::Close, vec![]));
    poll_pending(close.as_mut()).await;
    let mut transport = DirectTcpTransport::new(server);
    let packet = tokio::time::timeout(Duration::from_secs(1), transport.recv_packet())
        .await
        .unwrap()
        .unwrap();
    let header = Smb2Header::decode(&packet).unwrap();
    assert_eq!(header.command, Smb2Command::Close);
    assert_eq!(header.message_id, 0); // expired READ never reached the wire
    assert!(matches!(
        blocked.await,
        Err(SmbConnectionError::RequestTimedOut { .. })
    ));
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Close, header.message_id),
            b"closed",
        ))
        .await
        .unwrap();
    assert_eq!(close.await.unwrap().body, b"closed");
    actor.shutdown();
}

#[tokio::test]
async fn actor_cancellation_discards_head_and_preserves_live_fifo() {
    tokio::time::timeout(Duration::from_secs(2), async {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let mut blocked = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
        poll_pending(blocked.as_mut()).await;
        let mut first = Box::pin(actor.request(Smb2Command::Echo, b"first".to_vec()));
        poll_pending(first.as_mut()).await;
        let mut cancelled = Box::pin(actor.request_compound(vec![SmbCompoundRequest {
            command: Smb2Command::Read,
            body: vec![],
            credit_charge: 2,
            related: false,
        }]));
        poll_pending(cancelled.as_mut()).await;
        let mut close = Box::pin(actor.request(Smb2Command::Close, vec![]));
        poll_pending(close.as_mut()).await;
        drop(cancelled);
        drop(blocked);
        let mut transport = DirectTcpTransport::new(server);
        for command in [Smb2Command::Echo, Smb2Command::Close] {
            let packet = transport.recv_packet().await.unwrap();
            let header = Smb2Header::decode(&packet).unwrap();
            assert_eq!(header.command, command);
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(command, header.message_id),
                    b"ok",
                ))
                .await
                .unwrap();
        }
        first.await.unwrap();
        close.await.unwrap();
        actor.shutdown();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn actor_queue_bound_includes_deferred_and_admission_wait_times_out() {
    let (client, _server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_config(
        client,
        SmbActorConfig {
            queue_depth: NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        },
    );
    let mut head = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
    poll_pending(head.as_mut()).await;
    let mut cancelled = Box::pin(actor.request_with_credit_charge(Smb2Command::Read, vec![], 2));
    poll_pending(cancelled.as_mut()).await;
    let mut short = actor.clone();
    short.config.request_timeout = Duration::from_millis(20);
    assert!(matches!(
        short.request(Smb2Command::Close, vec![]).await,
        Err(SmbConnectionError::RequestTimedOut { .. })
    ));
    // mpsc has been drained, but its two deferred commands still own capacity.
    assert_eq!(actor.capacity.available_permits(), 0);
    drop(cancelled);
    tokio::time::timeout(Duration::from_secs(1), async {
        while actor.capacity.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // A cancelled non-head command releases capacity without waiting for the head.
    assert_eq!(actor.capacity.available_permits(), 1);
    drop(head);
    actor.shutdown();
}

#[tokio::test]
async fn actor_shutdown_tears_down_with_stale_clones_and_waiters() {
    tokio::time::timeout(Duration::from_secs(2), async {
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn_with_config(
            client,
            SmbActorConfig {
                queue_depth: NonZeroUsize::new(1).unwrap(),
                ..Default::default()
            },
        );
        let stale = actor.clone();
        let mut pending = Box::pin(stale.request(Smb2Command::Echo, vec![]));
        poll_pending(pending.as_mut()).await;
        let mut transport = DirectTcpTransport::new(server);
        transport.recv_packet().await.unwrap();
        let mut deferred = Box::pin(stale.request_with_credit_charge(Smb2Command::Read, vec![], 2));
        poll_pending(deferred.as_mut()).await;
        let mut waiting = Box::pin(stale.state());
        poll_pending(waiting.as_mut()).await;
        actor.shutdown();
        assert!(transport.recv_packet().await.is_err());
        assert!(matches!(
            pending.await,
            Err(SmbConnectionError::ActorStopped { reason })
                if reason == "transport generation stopped"
        ));
        assert!(deferred.await.is_err());
        assert!(waiting.await.is_err());
        assert!(matches!(
            stale.request(Smb2Command::Close, vec![]).await,
            Err(SmbConnectionError::RequestQueueClosed)
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn actor_preserves_partial_response_across_command_wakeups() {
    use tokio::io::AsyncWriteExt;
    tokio::time::timeout(Duration::from_secs(2), async {
        let (client, server) = duplex(4);
        let actor = SmbConnectionActor::spawn(client);
        let mut request = Box::pin(actor.request(Smb2Command::Echo, vec![]));
        poll_pending(request.as_mut()).await;
        let (partial_tx, partial_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut transport = DirectTcpTransport::new(server);
            let request = transport.recv_packet().await.unwrap();
            let header = Smb2Header::decode(&request).unwrap();
            let packet = response_packet(
                Smb2Header::new(Smb2Command::Echo, header.message_id),
                b"complete",
            );
            let framing = crate::netbios::encode_direct_tcp_header(packet.len()).unwrap();
            let bytes = [framing.as_slice(), packet.as_slice()].concat();
            let mut stream = transport.into_inner();
            // Five bytes into a four-byte duplex guarantees a partial read.
            stream.write_all(&bytes[..5]).await.unwrap();
            partial_tx.send(()).unwrap();
            resume_rx.await.unwrap();
            stream.write_all(&bytes[5..]).await.unwrap();
        });
        partial_rx.await.unwrap();
        actor.state().await.unwrap();
        resume_tx.send(()).unwrap();
        assert_eq!(request.await.unwrap().body, b"complete");
        server.await.unwrap();
        actor.shutdown();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn actor_shutdown_interrupts_blocked_transport_write() {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(Duration::from_secs(2), async {
        let (client, mut server) = duplex(4);
        let actor = SmbConnectionActor::spawn(client);
        let stale = actor.clone();
        let mut request = Box::pin(stale.request(Smb2Command::Echo, vec![0; 128]));
        poll_pending(request.as_mut()).await;
        // Reading the framing header proves the actor is inside send_packet.
        let mut header = [0; 4];
        server.read_exact(&mut header).await.unwrap();
        actor.shutdown();
        let mut remaining = Vec::new();
        server.read_to_end(&mut remaining).await.unwrap();
        assert!(remaining.len() < SMB2_HEADER_BYTES + 128);
        assert!(request.await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn actor_expires_requests_without_a_response() {
    let (client, mut server) = duplex(1024);
    let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(10));
    let server_task = tokio::spawn(async move {
        let mut packet = [0u8; 128];
        let _ = tokio::io::AsyncReadExt::read(&mut server, &mut packet).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let error = actor
        .request(Smb2Command::Echo, b"no-response".to_vec())
        .await
        .expect_err("request should time out");
    assert!(matches!(error, SmbConnectionError::RequestTimedOut { .. }));
    tokio::time::timeout(Duration::from_secs(1), actor.sender.closed())
        .await
        .unwrap();
    assert!(actor.state().await.is_err());
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_applies_state_updates_before_following_requests() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        assert_eq!(header.session_id, 0x1010);
        assert_eq!(header.tree_id, 0x2020);
        let mut response_header = Smb2Header::new(Smb2Command::Echo, header.message_id);
        response_header.credit_request_response = 32;
        transport
            .send_packet(&response_packet(response_header, b"ok"))
            .await
            .expect("response");
    });

    actor.set_ids(0x1010, 0x2020).await.expect("ids");
    let response = actor
        .request(Smb2Command::Echo, b"probe".to_vec())
        .await
        .expect("response");

    assert_eq!(response.body, b"ok");
    let state = actor.state().await.expect("state");
    assert_eq!(state.available_credits, 32);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_preserves_transport_receive_error_for_pending_request() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        transport.recv_packet().await.expect("request");
        // Drop the peer with a response outstanding to force a receive error.
    });

    let error = actor
        .request(Smb2Command::Echo, b"disconnect".to_vec())
        .await
        .expect_err("peer disconnect must retire the generation");
    assert!(matches!(
        error,
        SmbConnectionError::ActorStopped { reason }
            if reason.starts_with("SMB transport I/O error:")
    ));
    server_task.await.expect("server task");
}
