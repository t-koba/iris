use crate::actor::SmbConnectionActor;
use crate::auth::ntlmssp::{
    default_negotiate_flags, mech_list_mic, ntlm_v2_authenticate_message, verify_mech_list_mic,
    NtlmV2AuthenticateRequest, NtlmsspChallenge, NtlmsspNegotiate, NtlmsspNegotiateFlags,
};
use crate::auth::spnego::{
    decode_neg_token_resp, encode_neg_token_resp, ntlm_mech_type_list,
    spnego_initial_context_token_ntlm, SpnegoNegState,
};
use crate::connection::SmbConnectionError;
use crate::packet::header::SmbNtStatus;
use crate::packet::negotiate::{Smb2Dialect, Smb2EncryptionCipher};
use crate::packet::session_setup::{
    Smb2SessionSetupRequest, Smb2SessionSetupResponse, Smb2SessionSetupSecurityMode,
};
use crate::transform::derive_smb3_encryption_keys;
use crate::SmbClientError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NtlmV2SessionSetup {
    pub user: String,
    pub domain: String,
    pub password: String,
    pub workstation: String,
    pub timestamp: u64,
    pub client_challenge: [u8; 8],
    pub target_name: String,
    pub security: Option<NtlmV2SecurityConfig>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NtlmV2SecurityConfig {
    pub dialect: Smb2Dialect,
    pub encrypt: bool,
    pub cipher: Smb2EncryptionCipher,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NtlmV2Session {
    pub session_id: u64,
    pub session_base_key: [u8; 16],
}

#[derive(Debug, thiserror::Error)]
pub enum SmbSessionError {
    #[error(transparent)]
    Connection(#[from] SmbConnectionError),

    #[error(transparent)]
    Protocol(#[from] SmbClientError),

    #[error("SMB session setup {step} returned unexpected status 0x{status:08x}")]
    UnexpectedStatus { step: &'static str, status: u32 },

    #[error("SMB session setup response did not include an NTLM challenge token")]
    MissingChallengeToken,

    #[error("SMB authenticated session was downgraded to guest or null authentication")]
    AuthenticationDowngraded,

    #[error("SMB server did not establish the explicitly requested guest or null session")]
    GuestSessionNotGranted,
}

pub async fn authenticate_guest(connection: &SmbConnectionActor) -> Result<u64, SmbSessionError> {
    let exchange = send_session_setup(connection, Vec::new(), false, None).await?;
    if !exchange.response.status().is_success() {
        return Err(SmbSessionError::UnexpectedStatus {
            step: "guest",
            status: exchange.response.status().0,
        });
    }
    if exchange.body.session_flags & 0x0003 == 0 {
        return Err(SmbSessionError::GuestSessionNotGranted);
    }

    Ok(connection.state().await?.session_id)
}

pub async fn authenticate_ntlm_v2(
    connection: &SmbConnectionActor,
    setup: &NtlmV2SessionSetup,
) -> Result<NtlmV2Session, SmbSessionError> {
    let negotiate = NtlmsspNegotiate {
        flags: default_negotiate_flags(),
    }
    .encode()?;
    let security_buffer = spnego_initial_context_token_ntlm(&negotiate)?;
    let first = send_session_setup(connection, security_buffer, true, None).await?;
    if first.response.status() != SmbNtStatus::MORE_PROCESSING_REQUIRED {
        return Err(SmbSessionError::UnexpectedStatus {
            step: "challenge",
            status: first.response.status().0,
        });
    }

    let spnego = decode_neg_token_resp(&first.body.security_buffer)?;
    if !matches!(
        spnego.neg_state,
        Some(SpnegoNegState::AcceptIncomplete | SpnegoNegState::RequestMic)
    ) || spnego.mech_list_mic.is_some()
    {
        return Err(unsupported_continuation());
    }
    // RequestMic asks the peer to send its MIC; it neither promises nor requires
    // a MIC from the other side. Verify any server MIC that is present, but do
    // not require one on final success.
    let client_mic_sent = spnego.neg_state == Some(SpnegoNegState::RequestMic);
    let challenge_token = spnego
        .response_token
        .as_deref()
        .ok_or(SmbSessionError::MissingChallengeToken)?;
    let challenge = NtlmsspChallenge::decode(challenge_token)?;
    let authenticate = ntlm_v2_authenticate_message(NtlmV2AuthenticateRequest {
        user: &setup.user,
        domain: &setup.domain,
        password: &setup.password,
        workstation: &setup.workstation,
        challenge: &challenge,
        timestamp: setup.timestamp,
        client_challenge: setup.client_challenge,
        negotiate_message: &negotiate,
        target_name: &setup.target_name,
    })?;
    let flags = NtlmsspNegotiateFlags(challenge.flags.0 & default_negotiate_flags().0);
    let mech_list = ntlm_mech_type_list();
    let client_mic = if client_mic_sent {
        Some(mech_list_mic(
            &authenticate.exported_session_key,
            flags,
            false,
            &mech_list,
        )?)
    } else {
        None
    };
    let authenticate_security = encode_neg_token_resp(
        None,
        None,
        Some(&authenticate.message),
        client_mic.as_ref().map(|mic| mic.as_slice()),
    )?;
    let signing = || {
        setup
            .security
            .map(|security| (authenticate.exported_session_key.to_vec(), security.dialect))
    };
    let mut second = send_session_setup(connection, authenticate_security, true, signing()).await?;
    let mut server_mic_verified = false;
    let needs_mic = process_ntlm_completion(
        &second,
        &authenticate.exported_session_key,
        flags,
        &mut server_mic_verified,
    )?;
    if needs_mic {
        // NTLM has no further mechanism token after AUTHENTICATE. The only
        // supported extra leg is the Samba-style AcceptIncomplete response
        // carrying a verified server MIC; an initial RequestMic was already
        // handled on the AUTHENTICATE token above.
        if client_mic_sent {
            // The client MIC was already sent (initial RequestMic); a second
            // MIC request has no supported continuation.
            return Err(unsupported_continuation());
        }
        let mic = mech_list_mic(&authenticate.exported_session_key, flags, false, &mech_list)?;
        let security_buffer = encode_neg_token_resp(None, None, None, Some(&mic))?;
        second = send_session_setup(connection, security_buffer, true, signing()).await?;
        if process_ntlm_completion(
            &second,
            &authenticate.exported_session_key,
            flags,
            &mut server_mic_verified,
        )? {
            return Err(unsupported_continuation());
        }
    }
    // A peer-provided MIC is verified when present; it does not by itself
    // require a client MIC after the peer has declared SPNEGO complete.
    // A requested client MIC does not require a server MIC on final success:
    // RequestMic asks the peer to send a MIC, it does not itself demand one.
    if second.body.session_flags & 0x0003 != 0 {
        return Err(SmbSessionError::AuthenticationDowngraded);
    }
    if let Some(security) = setup.security {
        let preauth_integrity_hash = connection.state().await?.preauth_integrity_hash;
        if security.encrypt {
            let keys = derive_smb3_encryption_keys(
                &authenticate.exported_session_key,
                security.dialect,
                &preauth_integrity_hash,
                security.cipher,
            )?;
            connection.enable_encryption(keys).await?;
        }
    }

    Ok(NtlmV2Session {
        session_id: connection.state().await?.session_id,
        session_base_key: authenticate.exported_session_key,
    })
}

fn unsupported_continuation() -> SmbSessionError {
    SmbClientError::InvalidAsn1Value {
        kind: "spnego.ntlm.continuation",
    }
    .into()
}

/// Feed GSS on both SMB success and MORE_PROCESSING_REQUIRED. SMB success is
/// final only if SPNEGO also completed; never treat an NTLM MIC leg as success.
fn process_ntlm_completion(
    exchange: &SessionSetupExchange,
    key: &[u8; 16],
    flags: NtlmsspNegotiateFlags,
    server_mic_verified: &mut bool,
) -> Result<bool, SmbSessionError> {
    let status = exchange.response.status();
    if !status.is_success() && status != SmbNtStatus::MORE_PROCESSING_REQUIRED {
        return Err(SmbSessionError::UnexpectedStatus {
            step: "authenticate",
            status: status.0,
        });
    }
    if exchange.body.security_buffer.is_empty() {
        return if status.is_success() {
            Ok(false)
        } else {
            Err(unsupported_continuation())
        };
    }
    let token = decode_neg_token_resp(&exchange.body.security_buffer)?;
    if token
        .response_token
        .as_ref()
        .is_some_and(|token| !token.is_empty())
    {
        return Err(unsupported_continuation());
    }
    if let Some(mic) = token.mech_list_mic {
        if *server_mic_verified {
            return Err(unsupported_continuation());
        }
        verify_mech_list_mic(key, flags, &ntlm_mech_type_list(), &mic)?;
        *server_mic_verified = true;
    }
    if status.is_success() {
        if !matches!(
            token.neg_state,
            None | Some(SpnegoNegState::AcceptCompleted)
        ) {
            return Err(unsupported_continuation());
        }
        Ok(false)
    } else if token.neg_state == Some(SpnegoNegState::AcceptIncomplete) && *server_mic_verified {
        Ok(true)
    } else {
        Err(unsupported_continuation())
    }
}

struct SessionSetupExchange {
    response: crate::SmbResponse,
    body: Smb2SessionSetupResponse,
}

/// `signing` supplies a pending response verification key; only final SMB
/// success installs it. It implies SIGNING_REQUIRED.
async fn send_session_setup(
    connection: &SmbConnectionActor,
    security_buffer: Vec<u8>,
    signing_required: bool,
    signing: Option<(Vec<u8>, Smb2Dialect)>,
) -> Result<SessionSetupExchange, SmbSessionError> {
    let request = Smb2SessionSetupRequest {
        flags: 0,
        security_mode: if signing_required || signing.is_some() {
            Smb2SessionSetupSecurityMode::SIGNING_REQUIRED
        } else {
            Smb2SessionSetupSecurityMode::SIGNING_ENABLED
        },
        capabilities: 0,
        channel: 0,
        // This is a new authentication; the continuation session ID belongs in the SMB2 header.
        previous_session_id: 0,
        security_buffer,
    };
    let response = connection
        .request_session_setup(request.encode(), signing)
        .await?;
    if !response.status().is_success() && response.status() != SmbNtStatus::MORE_PROCESSING_REQUIRED
    {
        return Err(SmbSessionError::UnexpectedStatus {
            step: "response",
            status: response.status().0,
        });
    }
    let body = Smb2SessionSetupResponse::decode_packet(&response.to_packet())?;
    Ok(SessionSetupExchange { response, body })
}

#[cfg(test)]
mod tests;
