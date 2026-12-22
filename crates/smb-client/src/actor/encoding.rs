use super::*;

pub(super) fn encode_compound_request_packet(
    requests: &[SmbCompoundRequest],
    message_ids: &[u64],
    state: &ActorState,
) -> Result<Vec<u8>, SmbConnectionError> {
    let mut packet = Vec::new();
    for (index, (request, message_id)) in requests.iter().zip(message_ids).enumerate() {
        let is_last = index + 1 == requests.len();
        let unpadded_len = SMB2_HEADER_BYTES + request.body.len();
        let segment_len = if is_last {
            unpadded_len
        } else {
            unpadded_len.checked_add(7).ok_or(
                crate::SmbClientError::InvalidCompoundNextCommand {
                    offset: unpadded_len,
                    remaining: usize::MAX,
                },
            )? & !7
        };
        let next_command = if is_last {
            0
        } else {
            u32::try_from(segment_len).map_err(|_| crate::SmbClientError::FieldTooLarge {
                field: "compound.next_command",
                length: segment_len,
                max: u32::MAX as usize,
            })?
        };
        let mut header = Smb2Header::new(request.command, *message_id);
        header.credit_charge = request.credit_charge;
        header.credit_request_response = credit_request_for_state(state);
        header.next_command = next_command;
        if request.related && index > 0 {
            header.flags |= SMB2_FLAGS_RELATED_OPERATIONS;
            header.session_id = u64::MAX;
            header.tree_id = u32::MAX;
        } else {
            header.session_id = state.session_id;
            header.tree_id = state.tree_id;
        }
        if state.signing_key.is_some() && state.encryption.is_none() {
            header.flags |= SMB2_FLAGS_SIGNED;
        }

        let segment_start = packet.len();
        packet.extend_from_slice(&header.encode());
        packet.extend_from_slice(&request.body);
        packet.resize(segment_start + segment_len, 0);
        if state.encryption.is_none() {
            if let Some(signing_key) = &state.signing_key {
                signing_key.sign_packet(&mut packet[segment_start..segment_start + segment_len])?;
            }
        }
    }
    Ok(packet)
}

pub(super) fn encode_request_packet(
    command: Smb2Command,
    message_id: u64,
    state: &ActorState,
    body: &[u8],
    credit_charge: u16,
    header_tree_id: Option<u32>,
    signing_key_override: Option<&SmbSigningKey>,
) -> Result<Vec<u8>, SmbConnectionError> {
    let mut header = Smb2Header::new(command, message_id);
    header.credit_charge = credit_charge;
    header.credit_request_response = credit_request_for_state(state);
    header.session_id = state.session_id;
    header.tree_id = header_tree_id.unwrap_or(state.tree_id);
    let signing_key = signing_key_override.or(state.signing_key.as_ref());
    if signing_key.is_some() && state.encryption.is_none() {
        header.flags |= SMB2_FLAGS_SIGNED;
    }

    let mut packet = Vec::with_capacity(SMB2_HEADER_BYTES + body.len());
    packet.extend_from_slice(&header.encode());
    packet.extend_from_slice(body);
    if state.encryption.is_none() {
        if let Some(signing_key) = signing_key {
            signing_key.sign_packet(&mut packet)?;
        }
    }
    Ok(packet)
}
