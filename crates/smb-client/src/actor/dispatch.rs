use super::*;

pub(super) fn dispatch_response(
    response_packet: Vec<u8>,
    state: &mut ActorState,
    pending: &mut HashMap<u64, PendingRequest>,
    request_timeout: Duration,
) -> Result<(), SmbConnectionError> {
    let response_packet = match &state.encryption {
        Some(encryption) if is_smb3_transform(&response_packet) => {
            encryption.decrypt(state.session_id, &response_packet)?
        }
        Some(_) => return Err(crate::SmbClientError::ExpectedEncryptedTransform.into()),
        None => response_packet,
    };
    let responses = decode_compound_response_segments(&response_packet)?;
    // MS-SMB2 3.3.4.2: an interim STATUS_PENDING response carries NextCommand
    // 0 only when it is not part of a compounded response; inside a compounded
    // response NextCommand chains per 3.3.4.1.3. Compounding structure is
    // already validated by decode, so async handling below is per segment and
    // must not reject compounded or standalone interims by NextCommand.
    let mut granted_credits = 0u16;
    for decoded in responses {
        let DecodedSmbResponse {
            response,
            wire_packet,
        } = decoded;
        let message_id = response.header.message_id;
        let Some(pending_request) = pending.remove(&message_id) else {
            return Err(SmbConnectionError::UnexpectedMessageId { actual: message_id });
        };
        match pending_request {
            PendingRequest::Single {
                command,
                response_state_update,
                response_tx,
                signing_key,
                async_id,
                deadline,
            } => {
                // MS-SMB2 3.2.5.1.3: signature validation MUST be skipped for an
                // interim STATUS_PENDING response. The request stays pending and
                // the final response is correlated by AsyncId. This holds for a
                // standalone interim and for an interim segment inside a
                // compounded response (MS-SMB2 3.3.4.2).
                if response.header.status() == SmbNtStatus::PENDING {
                    match validate_async_interim(
                        &response.header,
                        &response.body,
                        command,
                        message_id,
                        async_id,
                    ) {
                        Ok(interim_async_id) => {
                            extend_deadline(&deadline, request_timeout);
                            granted_credits = granted_credits
                                .saturating_add(response.header.credit_request_response);
                            pending.insert(
                                message_id,
                                PendingRequest::Single {
                                    command,
                                    response_state_update,
                                    response_tx,
                                    signing_key,
                                    async_id: Some(interim_async_id),
                                    deadline,
                                },
                            );
                        }
                        Err(error) => {
                            let _ = response_tx.send(Err(error));
                        }
                    }
                    continue;
                }
                if let Some(expected_async_id) = async_id {
                    if let Err(error) = validate_async_final(&response.header, expected_async_id) {
                        let _ = response_tx.send(Err(error));
                        continue;
                    }
                } else if response.header.is_async() {
                    let _ = response_tx.send(Err(SmbConnectionError::MalformedAsyncResponse {
                        reason: "unsolicited async response without interim",
                    }));
                    continue;
                }
                let response_credits = response.header.credit_request_response;
                let result = validate_response_segment(
                    wire_packet,
                    &response.header,
                    command,
                    message_id,
                    state,
                    signing_key.as_ref(),
                )
                .map(|()| {
                    if response.header.status().is_success() {
                        if let Some(key) = signing_key {
                            state.signing_key = Some(key);
                        }
                    }
                    state.update_preauth_response(command, response.header.status(), wire_packet);
                    // The async header replaces the sync tree slot with the high
                    // half of AsyncId, so a tree update from an async final
                    // would corrupt state. Async TreeConnect is not used; keep
                    // the session update (its offset is unchanged) and skip the
                    // tree update.
                    let effective_update = if response.header.is_async()
                        && response_state_update == ResponseStateUpdate::SetTreeIdFromResponse
                    {
                        ResponseStateUpdate::None
                    } else {
                        response_state_update
                    };
                    apply_response_state_update(state, &response.header, effective_update);
                    response
                });
                if result.is_ok() {
                    granted_credits = granted_credits.saturating_add(response_credits);
                }
                let _ = response_tx.send(result);
            }
            PendingRequest::Compound {
                command,
                index,
                shared,
                async_id,
                deadline,
            } => {
                // MS-SMB2 3.3.4.2: an interim may arrive as a segment of a
                // compounded response or as a standalone packet for one member
                // of a compound request. Signature validation is skipped only
                // for a validated interim; every final is signature-validated.
                if response.header.status() == SmbNtStatus::PENDING {
                    match validate_async_interim(
                        &response.header,
                        &response.body,
                        command,
                        message_id,
                        async_id,
                    ) {
                        Ok(interim_async_id) => {
                            extend_deadline(&deadline, request_timeout);
                            granted_credits = granted_credits
                                .saturating_add(response.header.credit_request_response);
                            pending.insert(
                                message_id,
                                PendingRequest::Compound {
                                    command,
                                    index,
                                    shared,
                                    async_id: Some(interim_async_id),
                                    deadline,
                                },
                            );
                        }
                        Err(error) => {
                            // Fail-closed: report the specific validation
                            // failure and retire the transport generation
                            // without granting credits for this packet.
                            // A malformed compound interim must not be
                            // trusted for further requests on this
                            // connection (pre-change compound validation
                            // was fatal via dispatch_response).
                            return Err(fail_compound_fatal(&shared, error));
                        }
                    }
                    continue;
                }
                if let Some(expected_async_id) = async_id {
                    if let Err(error) = validate_async_final(&response.header, expected_async_id) {
                        return Err(fail_compound_fatal(&shared, error));
                    }
                } else if response.header.is_async() {
                    return Err(fail_compound_fatal(
                        &shared,
                        SmbConnectionError::MalformedAsyncResponse {
                            reason: "unsolicited async response without interim",
                        },
                    ));
                }
                let response_credits = response.header.credit_request_response;
                match validate_response_segment(
                    wire_packet,
                    &response.header,
                    command,
                    message_id,
                    state,
                    None,
                ) {
                    Ok(()) => {
                        granted_credits = granted_credits.saturating_add(response_credits);
                        let completed = {
                            let mut compound =
                                shared.lock().unwrap_or_else(|error| error.into_inner());
                            compound.responses[index] = Some(response);
                            if compound.responses.iter().all(Option::is_some) {
                                let responses = compound
                                    .responses
                                    .iter_mut()
                                    .map(|response| response.take().expect("all responses present"))
                                    .collect::<Vec<_>>();
                                compound
                                    .response_tx
                                    .take()
                                    .map(|response_tx| (response_tx, responses))
                            } else {
                                None
                            }
                        };
                        if let Some((response_tx, responses)) = completed {
                            let _ = response_tx.send(Ok(responses));
                        }
                    }
                    Err(error) => {
                        // Fail-closed: an invalid compound final signature
                        // (unsigned, bad signature, identity mismatch) must
                        // retire the generation without granting credits,
                        // consistent with pre-change compound validation.
                        return Err(fail_compound_fatal(&shared, error));
                    }
                }
            }
        }
    }
    state.available_credits = state.available_credits.saturating_add(granted_credits);
    Ok(())
}

pub(super) fn fail_compound(shared: &Arc<Mutex<PendingCompound>>, error: SmbConnectionError) {
    // Fail the whole compound without granting credits for the invalid
    // segment. The caller observes the specific error; the fatal wrapper
    // below additionally retires the actor generation.
    if let Some(response_tx) = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .response_tx
        .take()
    {
        let _ = response_tx.send(Err(error));
    }
}

pub(super) fn fail_compound_fatal(
    shared: &Arc<Mutex<PendingCompound>>,
    error: SmbConnectionError,
) -> SmbConnectionError {
    // Report the specific validation failure to the compound caller, then
    // retire the transport generation fail-closed: no credits for this
    // packet are applied (dispatch returns before granting) and no further
    // request is trusted on this connection. The dispatch error carries the
    // specific failure as its reason for diagnostics.
    let reason = error.to_string();
    fail_compound(shared, error);
    SmbConnectionError::ActorStopped { reason }
}

pub(super) fn close_pending(
    pending: &mut HashMap<u64, PendingRequest>,
    config: SmbActorConfig,
    termination_error: Option<&SmbConnectionError>,
) {
    let now = Instant::now();
    for (_, request) in pending.drain() {
        let error = if request.deadline() <= now {
            config.timeout_error()
        } else {
            SmbConnectionError::ActorStopped {
                reason: termination_error
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "transport generation stopped".into()),
            }
        };
        match request {
            PendingRequest::Single { response_tx, .. } => {
                let _ = response_tx.send(Err(error));
            }
            PendingRequest::Compound { shared, .. } => {
                let response_tx = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .response_tx
                    .take();
                if let Some(response_tx) = response_tx {
                    let _ = response_tx.send(Err(error));
                }
            }
        }
    }
}

pub(super) fn send_ack(ack_tx: oneshot::Sender<Result<(), SmbConnectionError>>) {
    let _ = ack_tx.send(Ok(()));
}
