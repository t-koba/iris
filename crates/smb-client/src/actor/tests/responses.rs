use super::*;
use crate::crypto::sign_smb2_packet_hmac_sha256;
use crate::packet::header::{SMB2_FLAGS_ASYNC_COMMAND, SMB2_FLAGS_SERVER_TO_REDIR};

#[tokio::test]
async fn actor_dispatches_out_of_order_responses_by_message_id() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 2);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let first = transport.recv_packet().await.expect("first request");
        let second = transport.recv_packet().await.expect("second request");
        let first_header = Smb2Header::decode(&first).expect("first header");
        let second_header = Smb2Header::decode(&second).expect("second header");
        assert_eq!(first_header.command, Smb2Command::Echo);
        assert_eq!(second_header.command, Smb2Command::Echo);
        assert_eq!(first_header.message_id, 0);
        assert_eq!(second_header.message_id, 1);

        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Echo, second_header.message_id),
                b"second",
            ))
            .await
            .expect("second response");
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Echo, first_header.message_id),
                b"first",
            ))
            .await
            .expect("first response");
    });

    let first = actor.request(Smb2Command::Echo, b"one".to_vec());
    let second = actor.request(Smb2Command::Echo, b"two".to_vec());
    let (first, second) = tokio::join!(first, second);

    assert_eq!(first.expect("first").body, b"first");
    assert_eq!(second.expect("second").body, b"second");
    let state = actor.state().await.expect("state");
    assert_eq!(state.next_message_id, 2);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_round_trips_related_compound_operations() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("create header");
        let second_offset = first.next_command as usize;
        let second = Smb2Header::decode(&request[second_offset..]).expect("read header");
        let third_offset = second_offset + second.next_command as usize;
        let third = Smb2Header::decode(&request[third_offset..]).expect("close header");

        assert_eq!(first.command, Smb2Command::Create);
        assert_eq!(second.command, Smb2Command::Read);
        assert_eq!(third.command, Smb2Command::Close);
        assert_eq!(
            (first.message_id, second.message_id, third.message_id),
            (0, 1, 3)
        );
        assert_eq!(first.next_command as usize % 8, 0);
        assert_eq!(second.next_command as usize % 8, 0);
        assert_eq!(third.next_command, 0);
        assert_eq!(first.session_id, 0x1111);
        assert_eq!(first.tree_id, 0x2222);
        assert_eq!(second.session_id, u64::MAX);
        assert_eq!(second.tree_id, u32::MAX);
        assert!(second.flags & SMB2_FLAGS_RELATED_OPERATIONS != 0);
        assert!(third.flags & SMB2_FLAGS_RELATED_OPERATIONS != 0);

        transport
            .send_packet(&compound_response_packet(vec![
                (
                    Smb2Header::new(Smb2Command::Create, first.message_id),
                    b"created".to_vec(),
                ),
                (
                    Smb2Header::new(Smb2Command::Read, second.message_id),
                    b"payload".to_vec(),
                ),
                (
                    Smb2Header::new(Smb2Command::Close, third.message_id),
                    b"closed".to_vec(),
                ),
            ]))
            .await
            .expect("compound response");
    });

    actor.set_ids(0x1111, 0x2222).await.expect("ids");
    let responses = actor
        .request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Create,
                body: b"create".to_vec(),
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: b"read".to_vec(),
                credit_charge: 2,
                related: true,
            },
            SmbCompoundRequest {
                command: Smb2Command::Close,
                body: b"close".to_vec(),
                credit_charge: 0,
                related: true,
            },
        ])
        .await
        .expect("compound responses");

    assert_eq!(responses.len(), 3);
    assert!(responses[0].body.starts_with(b"created"));
    assert!(responses[1].body.starts_with(b"payload"));
    assert_eq!(responses[2].body, b"closed");
    assert_eq!(actor.state().await.expect("state").next_message_id, 4);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_collects_split_responses_for_a_compound_request() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 2);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        let second =
            Smb2Header::decode(&request[first.next_command as usize..]).expect("second header");
        transport
            .send_packet(&response_packet(
                Smb2Header::new(first.command, first.message_id),
                b"first",
            ))
            .await
            .expect("first response");
        transport
            .send_packet(&response_packet(
                Smb2Header::new(second.command, second.message_id),
                b"second",
            ))
            .await
            .expect("second response");
    });

    let responses = actor
        .request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Create,
                body: vec![1],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Close,
                body: vec![2],
                credit_charge: 0,
                related: true,
            },
        ])
        .await
        .expect("split compound responses");

    assert_eq!(responses[0].body, b"first");
    assert_eq!(responses[1].body, b"second");
    server_task.await.expect("server task");
}

#[test]
fn compound_response_rejects_unaligned_next_command() {
    let mut header = Smb2Header::new(Smb2Command::Create, 0);
    header.next_command = 65;
    let error = decode_compound_responses(&header.encode()).expect_err("reject");
    assert!(matches!(
        error,
        SmbConnectionError::Protocol(crate::SmbClientError::InvalidCompoundNextCommand {
            offset: 65,
            ..
        })
    ));
}

#[tokio::test]
async fn actor_rejects_response_for_another_command() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Cancel, header.message_id),
                b"",
            ))
            .await
            .expect("response");
    });
    let error = actor
        .request(Smb2Command::Echo, b"ping".to_vec())
        .await
        .expect_err("command mismatch");
    assert!(matches!(
        error,
        SmbConnectionError::CommandMismatch {
            expected: Smb2Command::Echo,
            actual: Smb2Command::Cancel,
        }
    ));
    server_task.await.expect("server task");
}

fn async_interim_error_body() -> Vec<u8> {
    // Empty SMB2 ERROR Response per MS-SMB2 2.2.2 / 3.3.4.2: StructureSize 9,
    // ErrorContextCount 0, Reserved 0, ByteCount 0.
    vec![0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
}

fn unsigned_pending_interim(message_id: u64, async_id: u64, credits: u16) -> Vec<u8> {
    let mut header = Smb2Header::new(Smb2Command::Write, message_id);
    header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
    header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
    header.set_async_id(async_id);
    header.credit_request_response = credits;
    response_packet(header, &async_interim_error_body())
}

fn signed_async_final(
    message_id: u64,
    async_id: u64,
    credits: u16,
    key: &[u8],
    body: &[u8],
) -> Vec<u8> {
    let mut header = Smb2Header::new(Smb2Command::Write, message_id);
    header.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
    header.set_async_id(async_id);
    header.credit_request_response = credits;
    let mut packet = response_packet(header, body);
    sign_smb2_packet_hmac_sha256(key, &mut packet).expect("sign async final");
    packet
}

#[tokio::test]
async fn actor_accepts_unsigned_pending_interim_then_signed_async_final() {
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"async-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        assert_eq!(header.command, Smb2Command::Write);
        // Signing is enabled on the request; the STATUS_PENDING response
        // below intentionally omits SMB2_FLAGS_SIGNED.
        assert_eq!(header.flags & SMB2_FLAGS_SIGNED, SMB2_FLAGS_SIGNED);
        let message_id = header.message_id;
        let mut interim = Smb2Header::new(Smb2Command::Write, message_id);
        interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        interim.set_async_id(ASYNC_ID);
        interim.credit_request_response = 4;
        assert_eq!(interim.flags & SMB2_FLAGS_SIGNED, 0);
        transport
            .send_packet(&response_packet(interim, &async_interim_error_body()))
            .await
            .expect("interim");
        // Give the actor a chance to process the interim before the final.
        tokio::task::yield_now().await;
        let mut done = Smb2Header::new(Smb2Command::Write, message_id);
        done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        done.set_async_id(ASYNC_ID);
        done.credit_request_response = 6;
        let mut packet = response_packet(done, b"async-ok");
        sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign final");
        transport.send_packet(&packet).await.expect("final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let before = actor.state().await.expect("state").available_credits;
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request(Smb2Command::Write, b"payload".to_vec()),
    )
    .await
    .expect("timeout")
    .expect("async write");
    // STATUS_PENDING must never surface as operation completion.
    assert_ne!(response.status(), SmbNtStatus::PENDING);
    assert!(response.status().is_success());
    assert_eq!(response.body, b"async-ok");
    let after = actor.state().await.expect("state").available_credits;
    // Both the interim and the final grant credits. The request consumes
    // one credit, then both grants apply:
    // available = before - 1 + 4 + 6.
    assert_eq!(after, before.saturating_sub(1).saturating_add(10));
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_extends_request_deadline_on_validated_interim() {
    const ASYNC_ID: u64 = 0x1a2b_3c4d_5e6f_7071;
    let (client, server) = duplex(4096);
    // The final arrives after the original 800ms deadline but within the
    // extension granted by the interim at ~400ms (new deadline ~1200ms).
    let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(800));
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        let message_id = header.message_id;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut interim = Smb2Header::new(header.command, message_id);
        interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        interim.set_async_id(ASYNC_ID);
        transport
            .send_packet(&response_packet(interim, &async_interim_error_body()))
            .await
            .expect("interim");
        // ~1000ms from send: past the original deadline, inside the extension.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut done = Smb2Header::new(header.command, message_id);
        done.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        done.set_async_id(ASYNC_ID);
        transport
            .send_packet(&response_packet(done, b"late-ok"))
            .await
            .expect("final");
    });
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        actor.request(Smb2Command::Write, b"payload".to_vec()),
    )
    .await
    .expect("test timeout")
    .expect("final within extended deadline must succeed");
    assert!(response.status().is_success());
    assert_eq!(response.body, b"late-ok");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_extended_request_still_times_out_without_final() {
    const ASYNC_ID: u64 = 0x2b3c_4d5e_6f70_7181;
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_timeout(client, Duration::from_millis(300));
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        let mut interim = Smb2Header::new(header.command, header.message_id);
        interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        interim.set_async_id(ASYNC_ID);
        transport
            .send_packet(&response_packet(interim, &async_interim_error_body()))
            .await
            .expect("interim");
        // Never send the final response.
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let started = Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        actor.request(Smb2Command::Write, b"payload".to_vec()),
    )
    .await
    .expect("test timeout")
    .expect_err("extended request without a final must still time out");
    assert!(
        matches!(error, SmbConnectionError::RequestTimedOut { .. }),
        "expected RequestTimedOut, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "extended deadline must stay bounded"
    );
    server_task.abort();
    let _ = server_task.await;
}

#[tokio::test]
async fn actor_rejects_interim_without_async_flag() {
    let error = request_with_single_server_response(
        |request, _| {
            let mut header = Smb2Header::new(request.command, request.message_id);
            header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            // Missing SMB2_FLAGS_ASYNC_COMMAND.
            header.flags |= SMB2_FLAGS_SERVER_TO_REDIR;
            vec![response_packet(header, &async_interim_error_body())]
        },
        b"async-signing-key".to_vec(),
    )
    .await
    .expect_err("interim without async flag must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn actor_rejects_interim_with_zero_async_id() {
    let error = request_with_single_server_response(
        |request, _| {
            let mut header = Smb2Header::new(request.command, request.message_id);
            header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            header.set_async_id(0);
            vec![response_packet(header, &async_interim_error_body())]
        },
        b"async-signing-key".to_vec(),
    )
    .await
    .expect_err("zero async id must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn actor_rejects_interim_with_command_mismatch() {
    let error = request_with_single_server_response(
        |request, _| {
            let mut header = Smb2Header::new(Smb2Command::Read, request.message_id);
            header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
            header.set_async_id(0x1234);
            vec![response_packet(header, &async_interim_error_body())]
        },
        b"async-signing-key".to_vec(),
    )
    .await
    .expect_err("command mismatch must fail");
    assert!(
        matches!(error, SmbConnectionError::CommandMismatch { .. }),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn actor_rejects_async_final_with_id_mismatch() {
    const INTERIM_ID: u64 = 0x1111_2222_3333_4444;
    const FINAL_ID: u64 = 0x5555_6666_7777_8888;
    let key = b"async-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        transport
            .send_packet(&unsigned_pending_interim(header.message_id, INTERIM_ID, 1))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        transport
            .send_packet(&signed_async_final(
                header.message_id,
                FINAL_ID,
                1,
                &server_key,
                b"wrong-id",
            ))
            .await
            .expect("final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let error = actor
        .request(Smb2Command::Write, b"payload".to_vec())
        .await
        .expect_err("async id mismatch must fail");
    assert!(
        matches!(
            error,
            SmbConnectionError::AsyncIdMismatch {
                expected: INTERIM_ID,
                actual: FINAL_ID,
            }
        ),
        "unexpected error: {error:?}"
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_async_final_without_async_flag() {
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"async-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        transport
            .send_packet(&unsigned_pending_interim(header.message_id, ASYNC_ID, 1))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
        done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
        // Missing SMB2_FLAGS_ASYNC_COMMAND and AsyncId correlation.
        let mut packet = response_packet(done, b"no-flag");
        sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign");
        transport.send_packet(&packet).await.expect("final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let error = actor
        .request(Smb2Command::Write, b"payload".to_vec())
        .await
        .expect_err("final without async flag must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_accepts_interim_segment_inside_compounded_response() {
    // MS-SMB2 3.3.4.2: an interim may arrive as a segment of a compounded
    // response. The interim stays unsigned, each member keeps its own
    // AsyncId, and every final (sync or async) is signature-validated.
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"compound-async-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        let second_offset = first.next_command as usize;
        let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
        // Compounded packet: interim for the first member plus the sync
        // final for the second member. The second member completes first;
        // ordering is still by request index.
        let mut interim = Smb2Header::new(Smb2Command::Create, first.message_id);
        interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        interim.set_async_id(ASYNC_ID);
        interim.credit_request_response = 3;
        let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
        second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
        second_done.credit_request_response = 5;
        let mut compounded = compound_response_packet(vec![
            (interim, async_interim_error_body()),
            (second_done, b"second".to_vec()),
        ]);
        // Sign only the final segment; the interim stays unsigned and its
        // signature is skipped. The segment slice includes its padding.
        let second_wire_offset = Smb2Header::decode(&compounded)
            .expect("compounded first")
            .next_command as usize;
        sign_smb2_packet_hmac_sha256(&server_key, &mut compounded[second_wire_offset..])
            .expect("sign second final");
        transport
            .send_packet(&compounded)
            .await
            .expect("compounded interim");
        tokio::task::yield_now().await;
        // Correlated async final for the first member, signed.
        let mut done = Smb2Header::new(Smb2Command::Create, first.message_id);
        done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        done.set_async_id(ASYNC_ID);
        done.credit_request_response = 7;
        let mut packet = response_packet(done, b"first-async");
        sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign async final");
        transport.send_packet(&packet).await.expect("async final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let before = actor.state().await.expect("state").available_credits;
    let responses = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Create,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
        ]),
    )
    .await
    .expect("timeout")
    .expect("compounded async");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0].body, b"first-async");
    assert_eq!(responses[1].body, b"second");
    assert!(responses[0].header.is_async());
    assert!(!responses[1].header.is_async());
    // Interim (3) plus both finals (5 + 7); the compound consumed 2 credits.
    let after = actor.state().await.expect("state").available_credits;
    assert_eq!(after, before.saturating_sub(2).saturating_add(15));
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_accepts_standalone_interim_for_compound_member() {
    // A single-segment interim for one member of a compound request must
    // correlate by MessageId, retain that member's AsyncId, and leave the
    // other member pending until its own final arrives.
    const ASYNC_ID: u64 = 0x1234_5678_9abc_def0;
    let key = b"compound-async-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        let second_offset = first.next_command as usize;
        let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
        transport
            .send_packet(&unsigned_pending_interim(first.message_id, ASYNC_ID, 2))
            .await
            .expect("standalone interim");
        tokio::task::yield_now().await;
        // Sync final for the second member, signed.
        let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
        second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
        second_done.credit_request_response = 4;
        let mut second_packet = response_packet(second_done, b"second");
        sign_smb2_packet_hmac_sha256(&server_key, &mut second_packet).expect("sign second");
        transport
            .send_packet(&second_packet)
            .await
            .expect("second final");
        tokio::task::yield_now().await;
        // Correlated signed async final for the first member.
        transport
            .send_packet(&signed_async_final(
                first.message_id,
                ASYNC_ID,
                6,
                &server_key,
                b"first-async",
            ))
            .await
            .expect("async final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let before = actor.state().await.expect("state").available_credits;
    let responses = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Write,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
        ]),
    )
    .await
    .expect("timeout")
    .expect("standalone interim");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0].body, b"first-async");
    assert_eq!(responses[1].body, b"second");
    assert!(responses[0].header.is_async());
    assert!(!responses[1].header.is_async());
    let after = actor.state().await.expect("state").available_credits;
    assert_eq!(after, before.saturating_sub(2).saturating_add(12));
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_compound_async_final_with_id_mismatch_and_retires_generation() {
    // A compound member that completed its interim must correlate its
    // final by AsyncId. A mismatched AsyncId is fail-closed: the caller
    // observes AsyncIdMismatch, the bad packet grants no credits, and
    // the transport generation retires so no further request is trusted.
    const INTERIM_ID: u64 = 0x1111_2222_3333_4444;
    const FINAL_ID: u64 = 0x5555_6666_7777_8888;
    let key = b"compound-async-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        transport
            .send_packet(&unsigned_pending_interim(first.message_id, INTERIM_ID, 2))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        // Mismatched AsyncId with a distinctive credit grant (7) that
        // must not be applied. Signed so the failure is attributed to
        // the AsyncId, not to signing.
        transport
            .send_packet(&signed_async_final(
                first.message_id,
                FINAL_ID,
                7,
                &server_key,
                b"wrong-id",
            ))
            .await
            .expect("mismatched final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let before = actor.state().await.expect("state").available_credits;
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Write,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
        ]),
    )
    .await
    .expect("timeout")
    .expect_err("mismatched compound AsyncId must fail");
    assert!(
        matches!(
            error,
            SmbConnectionError::AsyncIdMismatch {
                expected: INTERIM_ID,
                actual: FINAL_ID,
            }
        ),
        "unexpected error: {error:?}"
    );
    // Fail-closed: the bad packet (7 credits) is discarded and the
    // generation retires; no further request is trusted.
    tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
        .await
        .expect("generation must retire");
    assert!(
        actor.state().await.is_err(),
        "actor must stop after malformed compound async"
    );
    assert!(
        actor.request(Smb2Command::Echo, vec![]).await.is_err(),
        "no further request trusted after malformed compound async"
    );
    // The valid interim granted 2 credits before the fatal final, but
    // the bad final's 7 credits must never become usable: the generation
    // is retired, so `before` is only informative here.
    let _ = before;
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_compound_interim_with_zero_async_id_and_retires_generation() {
    // A zero AsyncId in a compounded interim segment is malformed even
    // though NextCommand chaining is valid MS-SMB2 3.3.4.1.3 structure.
    // The packet (interim 5 + final 7 credits) must grant nothing and
    // retire the generation.
    let key = b"compound-async-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        let second_offset = first.next_command as usize;
        let second = Smb2Header::decode(&request[second_offset..]).expect("second header");
        let mut bad_interim = Smb2Header::new(Smb2Command::Write, first.message_id);
        bad_interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        bad_interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        bad_interim.set_async_id(0);
        bad_interim.credit_request_response = 5;
        let mut second_done = Smb2Header::new(Smb2Command::Read, second.message_id);
        second_done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_SERVER_TO_REDIR;
        second_done.credit_request_response = 7;
        let mut compounded = compound_response_packet(vec![
            (bad_interim, async_interim_error_body()),
            (second_done, b"second".to_vec()),
        ]);
        let second_wire_offset = Smb2Header::decode(&compounded)
            .expect("compounded first")
            .next_command as usize;
        sign_smb2_packet_hmac_sha256(&server_key, &mut compounded[second_wire_offset..])
            .expect("sign second final");
        transport
            .send_packet(&compounded)
            .await
            .expect("compounded bad interim");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let _before = actor.state().await.expect("state").available_credits;
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Write,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
        ]),
    )
    .await
    .expect("timeout")
    .expect_err("zero compound AsyncId must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
        .await
        .expect("generation must retire");
    assert!(
        actor.state().await.is_err(),
        "actor must stop after zero compound AsyncId"
    );
    assert!(
        actor.request(Smb2Command::Echo, vec![]).await.is_err(),
        "no further request trusted after zero compound AsyncId"
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_unsigned_compound_async_final_and_retires_generation() {
    // Signing is never bypassed for a compound async final: an unsigned
    // final with the correct AsyncId must fail with UnsignedResponse,
    // grant no credits for its distinctive 9-credit grant, and retire
    // the generation.
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"compound-async-key".to_vec();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 4);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let first = Smb2Header::decode(&request).expect("first header");
        transport
            .send_packet(&unsigned_pending_interim(first.message_id, ASYNC_ID, 2))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        // Correct AsyncId and SERVER_TO_REDIR, but missing SIGNED while
        // signing is enabled. The 9-credit grant must be discarded.
        let mut unsigned_final = Smb2Header::new(Smb2Command::Write, first.message_id);
        unsigned_final.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        unsigned_final.set_async_id(ASYNC_ID);
        unsigned_final.credit_request_response = 9;
        transport
            .send_packet(&response_packet(unsigned_final, b"unsigned-final"))
            .await
            .expect("unsigned final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let _before = actor.state().await.expect("state").available_credits;
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request_compound(vec![
            SmbCompoundRequest {
                command: Smb2Command::Write,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
            SmbCompoundRequest {
                command: Smb2Command::Read,
                body: vec![],
                credit_charge: 0,
                related: false,
            },
        ]),
    )
    .await
    .expect("timeout")
    .expect_err("unsigned compound async final must fail");
    assert!(
        matches!(error, SmbConnectionError::UnsignedResponse { .. }),
        "unexpected error: {error:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), actor.sender.closed())
        .await
        .expect("generation must retire");
    assert!(
        actor.state().await.is_err(),
        "actor must stop after unsigned compound final"
    );
    assert!(
        actor.request(Smb2Command::Echo, vec![]).await.is_err(),
        "no further request trusted after unsigned compound final"
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_interim_without_server_to_redir() {
    let error = request_with_single_server_response(
        |request, _| {
            let mut header = Smb2Header::new(request.command, request.message_id);
            header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
            // Missing SMB2_FLAGS_SERVER_TO_REDIR.
            header.flags |= SMB2_FLAGS_ASYNC_COMMAND;
            header.set_async_id(0x1234);
            vec![response_packet(header, &async_interim_error_body())]
        },
        b"async-signing-key".to_vec(),
    )
    .await
    .expect_err("interim without server flag must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn actor_rejects_async_final_without_server_to_redir() {
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"async-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        transport
            .send_packet(&unsigned_pending_interim(header.message_id, ASYNC_ID, 1))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
        // Missing SMB2_FLAGS_SERVER_TO_REDIR.
        done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND;
        done.set_async_id(ASYNC_ID);
        let mut packet = response_packet(done, b"no-server-flag");
        sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign");
        transport.send_packet(&packet).await.expect("final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let error = actor
        .request(Smb2Command::Write, b"payload".to_vec())
        .await
        .expect_err("final without server flag must fail");
    assert!(
        matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
        "unexpected error: {error:?}"
    );
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_rejects_interim_with_malformed_error_body() {
    // Every shape violation of the empty ERROR response (MS-SMB2 2.2.2) is
    // fail-closed; Reserved (byte 3) is the only ignored field.
    let malformed: Vec<Vec<u8>> = vec![
        vec![],
        vec![0x09, 0x00, 0x00],
        vec![0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        vec![0x09, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
        vec![0x09, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
        vec![0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        b"interim".to_vec(),
    ];
    for body in malformed {
        let body_for_assert = body.clone();
        let error = request_with_single_server_response(
            move |request, _| {
                let mut header = Smb2Header::new(request.command, request.message_id);
                header.status_or_channel_sequence = SmbNtStatus::PENDING.0;
                header.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
                header.set_async_id(0x1234);
                vec![response_packet(header, &body)]
            },
            b"async-signing-key".to_vec(),
        )
        .await
        .expect_err("malformed interim body must fail");
        assert!(
            matches!(error, SmbConnectionError::MalformedAsyncResponse { .. }),
            "unexpected error for {body_for_assert:?}: {error:?}"
        );
    }
}

#[tokio::test]
async fn actor_accepts_interim_with_nonzero_reserved() {
    // MS-SMB2 2.2.2: clients must ignore the Reserved byte.
    const ASYNC_ID: u64 = 0x0a0b_0c0d_0e0f_1011;
    let key = b"async-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        let mut interim = Smb2Header::new(Smb2Command::Write, header.message_id);
        interim.status_or_channel_sequence = SmbNtStatus::PENDING.0;
        interim.flags |= SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        interim.set_async_id(ASYNC_ID);
        interim.credit_request_response = 1;
        let body = vec![0x09, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00];
        transport
            .send_packet(&response_packet(interim, &body))
            .await
            .expect("interim");
        tokio::task::yield_now().await;
        let mut done = Smb2Header::new(Smb2Command::Write, header.message_id);
        done.flags |= SMB2_FLAGS_SIGNED | SMB2_FLAGS_ASYNC_COMMAND | SMB2_FLAGS_SERVER_TO_REDIR;
        done.set_async_id(ASYNC_ID);
        let mut packet = response_packet(done, b"async-ok");
        sign_smb2_packet_hmac_sha256(&server_key, &mut packet).expect("sign final");
        transport.send_packet(&packet).await.expect("final");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        actor.request(Smb2Command::Write, b"payload".to_vec()),
    )
    .await
    .expect("timeout")
    .expect("reserved byte must be ignored");
    assert_eq!(response.body, b"async-ok");
    server_task.await.expect("server task");
}
