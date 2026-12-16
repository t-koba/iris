use super::*;
use crate::crypto::{
    sign_smb2_packet_hmac_sha256, smb311_preauth_hash_sequence, verify_smb2_packet_hmac_sha256,
};
use crate::transform::{Smb3EncryptionContext, Smb3EncryptionKeys};

#[test]
fn pending_auth_key_verifies_only_status_qualified_setup_responses() {
    let mut state = ActorState::default();
    let key = SmbSigningKey::hmac_sha256([0x35; 16]);
    let mut header = Smb2Header::new(Smb2Command::SessionSetup, 7);
    header.status_or_channel_sequence = SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
    let validate = |header: &Smb2Header, state: &ActorState, signed: bool| {
        let mut packet = response_packet(header.clone(), b"setup");
        if signed {
            key.sign_packet(&mut packet).unwrap();
        }
        let decoded = Smb2Header::decode(&packet).unwrap();
        validate_response_segment(&packet, &decoded, header.command, 7, state, Some(&key))
    };
    assert!(validate(&header, &state, false).is_ok());
    header.flags |= SMB2_FLAGS_SIGNED;
    assert!(validate(&header, &state, true).is_ok());
    assert!(matches!(
        validate(&header, &state, false),
        Err(SmbConnectionError::SignatureVerificationFailed {
            command: Smb2Command::SessionSetup,
            status,
        }) if status == SmbNtStatus::MORE_PROCESSING_REQUIRED.0
    ));
    header.status_or_channel_sequence = SmbNtStatus::SUCCESS.0;
    assert!(matches!(
        validate(&header, &state, false),
        Err(SmbConnectionError::SignatureVerificationFailed {
            command: Smb2Command::SessionSetup,
            status,
        }) if status == SmbNtStatus::SUCCESS.0
    ));
    header.flags &= !SMB2_FLAGS_SIGNED;
    assert!(matches!(
        validate(&header, &state, false),
        Err(SmbConnectionError::UnsignedResponse { status: 0, .. })
    ));
    header.command = Smb2Command::Echo;
    header.status_or_channel_sequence = SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
    assert!(
        matches!(validate(&header, &state, false), Err(SmbConnectionError::UnsignedResponse { status, .. }) if status == SmbNtStatus::MORE_PROCESSING_REQUIRED.0)
    );
    header.command = Smb2Command::SessionSetup;
    state.signing_key = Some(SmbSigningKey::hmac_sha256([0x35; 16]));
    assert!(matches!(
        validate(&header, &state, false),
        Err(SmbConnectionError::UnsignedResponse { .. })
    ));
}

#[tokio::test]
async fn actor_encrypts_requests_and_requires_encrypted_responses() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let session_id = 0x0102_0304_0506_0708;
    let client_keys = Smb3EncryptionKeys::new([0x11; 16], [0x22; 16]);
    let server_keys = Smb3EncryptionKeys::new([0x22; 16], [0x11; 16]);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let mut encryption = Smb3EncryptionContext::new(server_keys).expect("encryption");
        let encrypted_request = transport.recv_packet().await.expect("request");
        assert!(is_smb3_transform(&encrypted_request));
        let request = encryption
            .decrypt(session_id, &encrypted_request)
            .expect("decrypt request");
        let request_header = Smb2Header::decode(&request).expect("request header");
        assert_eq!(request_header.command, Smb2Command::Echo);

        let response = response_packet(
            Smb2Header::new(Smb2Command::Echo, request_header.message_id),
            b"encrypted response",
        );
        let encrypted_response = encryption
            .encrypt(session_id, &response)
            .expect("encrypt response");
        transport
            .send_packet(&encrypted_response)
            .await
            .expect("response");
    });

    actor.set_ids(session_id, 0).await.expect("ids");
    actor
        .enable_encryption(client_keys)
        .await
        .expect("enable encryption");
    let response = actor
        .request(Smb2Command::Echo, b"secret".to_vec())
        .await
        .expect("echo");

    assert_eq!(response.body, b"encrypted response");
    assert!(actor.state().await.expect("state").encryption_enabled);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_preserves_encryption_dispatch_error_for_pending_request() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let session_id = 0x0102_0304_0506_0708;
    let client_keys = Smb3EncryptionKeys::new([0x11; 16], [0x22; 16]);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("encrypted request");
        assert!(is_smb3_transform(&request));
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Echo, 0),
                b"plaintext response",
            ))
            .await
            .expect("plaintext response");
    });

    actor.set_ids(session_id, 0).await.expect("ids");
    actor
        .enable_encryption(client_keys)
        .await
        .expect("enable encryption");
    let error = actor
        .request(Smb2Command::Echo, b"secret".to_vec())
        .await
        .expect_err("plaintext response must retire the encrypted generation");
    assert!(matches!(
        error,
        SmbConnectionError::ActorStopped { reason }
            if reason == "expected an encrypted SMB3 transform response"
    ));
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_tracks_preauth_hash_for_negotiate_and_session_setup() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let mut preauth_packets = Vec::new();

        let negotiate = transport.recv_packet().await.expect("negotiate request");
        let negotiate_header = Smb2Header::decode(&negotiate).expect("negotiate header");
        assert_eq!(negotiate_header.command, Smb2Command::Negotiate);
        preauth_packets.push(negotiate);
        let negotiate_response = response_packet(
            Smb2Header::new(Smb2Command::Negotiate, negotiate_header.message_id),
            b"negotiate-ok",
        );
        transport
            .send_packet(&negotiate_response)
            .await
            .expect("negotiate response");
        preauth_packets.push(negotiate_response);

        let session_setup = transport
            .recv_packet()
            .await
            .expect("session setup request");
        let session_setup_header =
            Smb2Header::decode(&session_setup).expect("session setup header");
        assert_eq!(session_setup_header.command, Smb2Command::SessionSetup);
        preauth_packets.push(session_setup);
        let mut session_setup_response_header =
            Smb2Header::new(Smb2Command::SessionSetup, session_setup_header.message_id);
        session_setup_response_header.session_id = 0x0102_0304_0506_0708;
        let session_setup_response = response_packet(session_setup_response_header, b"session-ok");
        transport
            .send_packet(&session_setup_response)
            .await
            .expect("session setup response");
        // The terminal successful SessionSetup response is excluded from the
        // session preauthentication hash used for key derivation.

        let echo = transport.recv_packet().await.expect("echo request");
        let echo_header = Smb2Header::decode(&echo).expect("echo header");
        assert_eq!(echo_header.command, Smb2Command::Echo);
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Echo, echo_header.message_id),
                b"echo-ok",
            ))
            .await
            .expect("echo response");

        smb311_preauth_hash_sequence(preauth_packets.iter().map(Vec::as_slice))
    });

    actor
        .request(Smb2Command::Negotiate, b"negotiate".to_vec())
        .await
        .expect("negotiate");
    actor
        .request_session_setup(b"session".to_vec(), None)
        .await
        .expect("session setup");
    let before_echo = actor
        .state()
        .await
        .expect("state before echo")
        .preauth_integrity_hash;
    actor
        .request(Smb2Command::Echo, b"probe".to_vec())
        .await
        .expect("echo");
    let after_echo = actor
        .state()
        .await
        .expect("state after echo")
        .preauth_integrity_hash;
    let expected = server_task.await.expect("server task");

    assert_eq!(before_echo, expected);
    assert_eq!(after_echo, expected);
}

// This actor-level packet test keeps SESSION_SETUP payloads opaque so it
// isolates the transcript-to-signature handoff from NTLM/SPNEGO parsing.
#[tokio::test]
async fn actor_uses_full_preauth_transcript_for_smb311_final_setup_signature() {
    const SESSION_ID: u64 = 0x0102_0304_0506_0708;
    const SESSION_KEY: [u8; 16] = [0x53; 16];
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);

        let negotiate = transport.recv_packet().await.expect("negotiate request");
        let negotiate_header = Smb2Header::decode(&negotiate).expect("negotiate header");
        assert_eq!(negotiate_header.command, Smb2Command::Negotiate);
        let negotiate_response = response_packet(
            Smb2Header::new(Smb2Command::Negotiate, negotiate_header.message_id),
            b"negotiate response",
        );
        transport
            .send_packet(&negotiate_response)
            .await
            .expect("negotiate response");

        let challenge_request = transport.recv_packet().await.expect("challenge request");
        let challenge_header =
            Smb2Header::decode(&challenge_request).expect("challenge request header");
        let mut challenge_response_header =
            Smb2Header::new(Smb2Command::SessionSetup, challenge_header.message_id);
        challenge_response_header.status_or_channel_sequence =
            SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
        challenge_response_header.session_id = SESSION_ID;
        let challenge_response = response_packet(challenge_response_header, b"challenge response");
        transport
            .send_packet(&challenge_response)
            .await
            .expect("challenge response");

        let authenticate_request = transport.recv_packet().await.expect("authenticate request");
        let authenticate_header =
            Smb2Header::decode(&authenticate_request).expect("authenticate header");
        assert_eq!(authenticate_header.command, Smb2Command::SessionSetup);
        assert_eq!(authenticate_header.session_id, SESSION_ID);
        assert_eq!(authenticate_header.flags & SMB2_FLAGS_SIGNED, 0);

        let preauth_hash = smb311_preauth_hash_sequence([
            negotiate.as_slice(),
            negotiate_response.as_slice(),
            challenge_request.as_slice(),
            challenge_response.as_slice(),
            authenticate_request.as_slice(),
        ]);
        let signing_key = derive_smb2_signing_key(
            &SESSION_KEY,
            crate::packet::negotiate::Smb2Dialect::Smb311,
            &preauth_hash,
        )
        .expect("derive signing key");
        let mut final_response_header =
            Smb2Header::new(Smb2Command::SessionSetup, authenticate_header.message_id);
        final_response_header.status_or_channel_sequence = SmbNtStatus::SUCCESS.0;
        final_response_header.session_id = SESSION_ID;
        final_response_header.flags |= SMB2_FLAGS_SIGNED;
        let mut final_response = response_packet(final_response_header, b"authentication complete");
        signing_key
            .sign_packet(&mut final_response)
            .expect("sign final session setup response");
        transport
            .send_packet(&final_response)
            .await
            .expect("final session setup response");
    });

    actor
        .request(Smb2Command::Negotiate, b"negotiate request".to_vec())
        .await
        .expect("negotiate");
    let challenge = actor
        .request_session_setup(b"challenge request".to_vec(), None)
        .await
        .expect("challenge session setup");
    assert_eq!(challenge.status(), SmbNtStatus::MORE_PROCESSING_REQUIRED);
    let authenticated = actor
        .request_session_setup(
            b"authenticate request".to_vec(),
            Some((
                SESSION_KEY.to_vec(),
                crate::packet::negotiate::Smb2Dialect::Smb311,
            )),
        )
        .await
        .expect("authenticate session setup");
    assert!(authenticated.status().is_success());
    server_task.await.expect("server task");
}

async fn echo_with_hmac_signing(
    respond: impl FnOnce(Smb2Header, &[u8]) -> Vec<u8> + Send + 'static,
) -> Result<SmbResponse, SmbConnectionError> {
    let key = b"session-signing-key".to_vec();
    let server_key = key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        assert_eq!(header.flags & SMB2_FLAGS_SIGNED, SMB2_FLAGS_SIGNED);
        assert!(verify_smb2_packet_hmac_sha256(&server_key, &request).expect("verify"));
        transport
            .send_packet(&respond(header, &server_key))
            .await
            .expect("response");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(key))
        .await
        .expect("signing key");
    let result = actor.request(Smb2Command::Echo, b"ping".to_vec()).await;
    server_task.await.expect("server task");
    result
}

fn signed_echo_response(request: Smb2Header, key: &[u8]) -> Vec<u8> {
    let mut header = Smb2Header::new(request.command, request.message_id);
    header.flags |= SMB2_FLAGS_SIGNED;
    let mut response = response_packet(header, b"pong");
    sign_smb2_packet_hmac_sha256(key, &mut response).expect("sign");
    response
}

#[tokio::test]
async fn actor_signs_requests_and_verifies_signed_responses() {
    let response = echo_with_hmac_signing(signed_echo_response)
        .await
        .expect("signed response");
    assert_eq!(response.body, b"pong");
}

#[tokio::test]
async fn actor_verifies_signature_over_original_response_bytes() {
    let response = echo_with_hmac_signing(|request, key| {
        let mut header = Smb2Header::new(request.command, request.message_id);
        header.flags |= SMB2_FLAGS_SIGNED;
        let mut response = response_packet(header, b"pong");
        // The semantic header does not model these reserved bytes, but the
        // signed wire message must remain byte-exact through verification.
        response[32..36].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        sign_smb2_packet_hmac_sha256(key, &mut response).expect("sign response");
        response
    })
    .await
    .expect("signature over original response bytes");
    assert_eq!(response.body, b"pong");
}

#[tokio::test]
async fn actor_rejects_bad_response_signature() {
    let error = echo_with_hmac_signing(|request, key| {
        let mut response = signed_echo_response(request, key);
        *response.last_mut().expect("byte") ^= 0xff;
        response
    })
    .await
    .expect_err("bad signature");
    assert!(matches!(
        error,
        SmbConnectionError::SignatureVerificationFailed {
            command: Smb2Command::Echo,
            status: 0,
        }
    ));
}

#[tokio::test]
async fn actor_rejects_unsigned_response_once_signing_is_enabled() {
    let error = echo_with_hmac_signing(|request, _| {
        let mut header = Smb2Header::new(request.command, request.message_id);
        header.status_or_channel_sequence =
            crate::packet::header::SmbNtStatus::MORE_PROCESSING_REQUIRED.0;
        response_packet(header, b"pong")
    })
    .await
    .expect_err("unsigned response");
    assert!(matches!(
        error,
        SmbConnectionError::UnsignedResponse {
            command: Smb2Command::Echo,
            status: 0xc000_0016,
        }
    ));
}

#[tokio::test]
async fn actor_rejects_unsigned_success_response_when_signing_enabled() {
    let error = request_with_single_server_response(
        |request, _| {
            vec![response_packet(
                Smb2Header::new(request.command, request.message_id),
                b"unsigned",
            )]
        },
        b"async-signing-key".to_vec(),
    )
    .await
    .expect_err("unsigned final must fail");
    assert!(
        matches!(
            error,
            SmbConnectionError::UnsignedResponse {
                command: Smb2Command::Write,
                status: 0,
            }
        ),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn invalid_unsigned_response_cannot_grant_credits() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let request_header = Smb2Header::decode(&request).expect("request header");
        let mut response_header =
            Smb2Header::new(request_header.command, request_header.message_id);
        response_header.credit_request_response = 5;
        transport
            .send_packet(&response_packet(response_header, b"unsigned"))
            .await
            .expect("response");
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(b"async-signing-key".to_vec()))
        .await
        .expect("signing key");
    let before = actor.state().await.expect("state").available_credits;
    let error = actor
        .request(Smb2Command::Write, b"payload".to_vec())
        .await
        .expect_err("unsigned response must fail");
    assert!(matches!(error, SmbConnectionError::UnsignedResponse { .. }));
    let after = actor.state().await.expect("state").available_credits;
    assert_eq!(after, before.saturating_sub(1));
    server_task.await.expect("server task");
}
