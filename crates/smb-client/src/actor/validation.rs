//! Validation and decoding of SMB2 responses received by the connection actor.

use super::*;

pub(super) fn validate_async_interim(
    header: &Smb2Header,
    body: &[u8],
    expected_command: Smb2Command,
    expected_message_id: u64,
    existing_async_id: Option<u64>,
) -> Result<u64, SmbConnectionError> {
    validate_response_identity(header, expected_command, expected_message_id)?;
    if !header.is_async() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response without SMB2_FLAGS_ASYNC_COMMAND",
        });
    }
    if !header.is_server_to_redir() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response without SMB2_FLAGS_SERVER_TO_REDIR",
        });
    }
    // NextCommand is compounding structure (MS-SMB2 3.3.4.1.3 / 3.3.4.2), not
    // async state: decode already validates chaining, so no check here.
    let async_id = header.async_id();
    if async_id == 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with zero async id",
        });
    }
    if let Some(expected) = existing_async_id {
        if async_id != expected {
            return Err(SmbConnectionError::AsyncIdMismatch {
                expected,
                actual: async_id,
            });
        }
    }
    validate_interim_error_body(body)?;
    Ok(async_id)
}

pub(super) fn validate_interim_error_body(body: &[u8]) -> Result<(), SmbConnectionError> {
    // MS-SMB2 3.3.4.2 appends an empty SMB2 ERROR Response to the interim.
    // MS-SMB2 2.2.2 defines it as StructureSize (u16 == 9), ErrorContextCount
    // (u8 == 0 outside 3.1.1), Reserved (u8, ignored by clients), ByteCount
    // (u32 == 0): exactly 8 bytes with no variable part.
    if body.len() != 8 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    if u16::from_le_bytes([body[0], body[1]]) != 9 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    if body[2] != 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    // body[3] is Reserved and must be ignored by clients.
    if u32::from_le_bytes([body[4], body[5], body[6], body[7]]) != 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "interim response with malformed error body",
        });
    }
    Ok(())
}

pub(super) fn validate_async_final(
    header: &Smb2Header,
    expected_async_id: u64,
) -> Result<(), SmbConnectionError> {
    if !header.is_async() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response without SMB2_FLAGS_ASYNC_COMMAND",
        });
    }
    if !header.is_server_to_redir() {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response without SMB2_FLAGS_SERVER_TO_REDIR",
        });
    }
    // NextCommand is compounding structure, already validated by decode.
    let actual_async_id = header.async_id();
    if actual_async_id == 0 {
        return Err(SmbConnectionError::MalformedAsyncResponse {
            reason: "async final response with zero async id",
        });
    }
    if actual_async_id != expected_async_id {
        return Err(SmbConnectionError::AsyncIdMismatch {
            expected: expected_async_id,
            actual: actual_async_id,
        });
    }
    Ok(())
}

pub(super) fn credit_request_for_state(state: &ActorState) -> u16 {
    state
        .credit_request
        .saturating_sub(state.available_credits)
        .max(1)
}

pub fn decode_compound_responses(packet: &[u8]) -> Result<Vec<SmbResponse>, SmbConnectionError> {
    Ok(decode_compound_response_segments(packet)?
        .into_iter()
        .map(|decoded| decoded.response)
        .collect())
}

pub(super) struct DecodedSmbResponse<'a> {
    pub(super) response: SmbResponse,
    pub(super) wire_packet: &'a [u8],
}

pub(super) fn decode_compound_response_segments(
    packet: &[u8],
) -> Result<Vec<DecodedSmbResponse<'_>>, SmbConnectionError> {
    let mut responses = Vec::new();
    let mut offset = 0usize;
    loop {
        let remaining = packet.len().saturating_sub(offset);
        if remaining < SMB2_HEADER_BYTES {
            return Err(crate::SmbClientError::ShortFrame {
                expected: offset + SMB2_HEADER_BYTES,
                actual: packet.len(),
            }
            .into());
        }
        let header = Smb2Header::decode(&packet[offset..])?;
        let next_command = header.next_command as usize;
        let segment_end = if next_command == 0 {
            packet.len()
        } else {
            if next_command < SMB2_HEADER_BYTES
                || !next_command.is_multiple_of(8)
                || next_command > remaining
            {
                return Err(crate::SmbClientError::InvalidCompoundNextCommand {
                    offset: next_command,
                    remaining,
                }
                .into());
            }
            offset + next_command
        };
        responses.push(DecodedSmbResponse {
            response: SmbResponse {
                header,
                body: packet[offset + SMB2_HEADER_BYTES..segment_end].to_vec(),
            },
            wire_packet: &packet[offset..segment_end],
        });
        if next_command == 0 {
            break;
        }
        offset = segment_end;
    }
    Ok(responses)
}

pub(super) fn apply_response_state_update(
    state: &mut ActorState,
    response_header: &Smb2Header,
    update: ResponseStateUpdate,
) {
    match update {
        ResponseStateUpdate::None => {}
        ResponseStateUpdate::SetSessionIdFromResponse => {
            if response_header.session_id != 0 {
                state.session_id = response_header.session_id;
            }
        }
        ResponseStateUpdate::SetTreeIdFromResponse => {
            state.tree_id = response_header.tree_id;
        }
    }
}

pub(super) fn validate_response_segment(
    response_packet: &[u8],
    response_header: &Smb2Header,
    expected_command: Smb2Command,
    expected_message_id: u64,
    state: &ActorState,
    pending_signing_key: Option<&SmbSigningKey>,
) -> Result<(), SmbConnectionError> {
    validate_response_identity(response_header, expected_command, expected_message_id)?;
    if state.encryption.is_none() {
        let response_signed = response_header.flags & SMB2_FLAGS_SIGNED != 0;
        // An incomplete initial authentication has no established SMB signing key.
        // If the server does sign its continuation, it must use this request's key.
        if expected_command == Smb2Command::SessionSetup
            && response_header.status() == SmbNtStatus::MORE_PROCESSING_REQUIRED
            && state.signing_key.is_none()
            && !response_signed
        {
            return Ok(());
        }
        let Some(signing_key) = pending_signing_key.or(state.signing_key.as_ref()) else {
            if response_signed && expected_command == Smb2Command::SessionSetup {
                return Err(SmbConnectionError::SignatureVerificationFailed {
                    command: response_header.command,
                    status: response_header.status().0,
                });
            }
            return Ok(());
        };
        let response_signed = response_header.flags & SMB2_FLAGS_SIGNED == SMB2_FLAGS_SIGNED;
        if !response_signed {
            return Err(SmbConnectionError::UnsignedResponse {
                command: expected_command,
                status: response_header.status().0,
            });
        }
        if !signing_key.verify_packet(response_packet)? {
            return Err(SmbConnectionError::SignatureVerificationFailed {
                command: response_header.command,
                status: response_header.status().0,
            });
        }
    }
    Ok(())
}

pub(super) fn validate_response_identity(
    response_header: &Smb2Header,
    expected_command: Smb2Command,
    expected_message_id: u64,
) -> Result<(), SmbConnectionError> {
    if response_header.command != expected_command {
        return Err(SmbConnectionError::CommandMismatch {
            expected: expected_command,
            actual: response_header.command,
        });
    }
    if response_header.message_id != expected_message_id {
        return Err(SmbConnectionError::MessageIdMismatch {
            expected: expected_message_id,
            actual: response_header.message_id,
        });
    }
    Ok(())
}
