use super::{
    jobstore_error_to_backend_error, plan_chunked_transfer, range_checksum, read_range_chunk,
    request_budget, require_exact_chunked_destination, retry_backend_operation,
    wait_for_resume_or_cancel, ChunkFuture, ChunkRetryControls, ChunkStateRecorder,
    ChunkedRangeWriteRequest, ChunkedTransferPlan, CHUNKED_RANGE_CHUNK_BYTES,
    TRANSFER_MEMORY_BUDGET_EXCEEDED_OPERATION,
};
use futures_util::stream::{FuturesUnordered, StreamExt};
use iris_core_domain::backend_adapter::RangeWriteSession;
use iris_core_domain::memory_budget::MemoryBudget;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::JobId;
use iris_jobstore::repository::{PersistedChunkState, PersistedRangeSession};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

fn range_session_source_version_changed(
    session: &PersistedRangeSession,
    job_id: &JobId,
    entry_index: u64,
    src: &ObjectRef,
    source_identity: &str,
    dst: &ObjectRef,
) -> Result<bool, BackendError> {
    let (
        saved_job_id,
        saved_entry_index,
        saved_source_backend,
        saved_source_stable_id,
        saved_source_display_path,
        saved_source_identity,
        saved_destination_backend,
        saved_destination_stable_id,
        saved_destination_display_path,
        saved_total_len,
        saved_chunk_size,
    ): (
        u64,
        u64,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        u64,
        u64,
    ) = serde_json::from_str(&session.binding)
        .map_err(|error| BackendError::Internal(Box::new(error)))?;

    Ok(saved_job_id == job_id.0
        && saved_entry_index == entry_index
        && saved_source_backend == src.key.backend_id.0
        && saved_source_stable_id == src.key.stable_id.0
        && saved_source_display_path == src.display_path
        && saved_source_identity != source_identity
        && saved_destination_backend == dst.key.backend_id.0
        && saved_destination_stable_id == dst.key.stable_id.0
        && saved_destination_display_path == dst.display_path
        && saved_total_len == session.total_len
        && saved_chunk_size == CHUNKED_RANGE_CHUNK_BYTES)
}

/// Verify a resumed session's persisted chunk rows against the staging bytes:
/// mark every reusable range in `resumed` and return the ranges whose checksum
/// no longer matches, so the caller can discard and reopen the stage.
async fn seed_resumed_ranges(
    staging: &dyn RangeWriteSession,
    recorder: &mut ChunkStateRecorder,
    session_id: &str,
    plan: &ChunkedTransferPlan,
    resumed: &mut [bool],
) -> Result<Vec<usize>, BackendError> {
    // The nonce in each range row binds it to this stage, not to similarly
    // shaped ranges left by an earlier attempt or bytes at the public path.
    recorder.etag = Some(format!("stage:{session_id}"));
    recorder
        .job_store
        .flush()
        .map_err(jobstore_error_to_backend_error)?;
    let rows = recorder
        .job_store
        .load_chunk_states(&recorder.job_id)
        .map_err(jobstore_error_to_backend_error)?;
    let rows: HashMap<_, _> = rows
        .into_iter()
        .filter(|row| row.entry_index == recorder.entry_index)
        .map(|row| (row.offset, row))
        .collect();
    let mut invalid_ranges = Vec::new();
    for (index, range) in plan.ranges.iter().enumerate() {
        if let Some(row) = rows.get(&range.offset).filter(|row| {
            row.len == range.length.unwrap_or(0)
                && row.etag == recorder.etag
                && row.state == PersistedChunkState::Completed
        }) {
            if let Some(checksum) = &row.checksum {
                let _permit = MemoryBudget::global()
                    .acquire(row.len as usize)
                    .await
                    .ok_or(BackendError::Unsupported {
                        operation: TRANSFER_MEMORY_BUDGET_EXCEEDED_OPERATION,
                    })?;
                let bytes = staging.read_range(range.clone()).await?;
                if range_checksum(&bytes) != *checksum {
                    recorder.record(range, PersistedChunkState::Pending, None)?;
                    invalid_ranges.push(index);
                    continue;
                }
                resumed[index] = true;
                continue;
            }
        }
        recorder.record(range, PersistedChunkState::Pending, None)?;
    }
    if staging.is_installed() && (!invalid_ranges.is_empty() || resumed.iter().any(|done| !done)) {
        return Err(BackendError::Internal(Box::new(std::io::Error::other(
            "installed range session requires every completed chunk checksum",
        ))));
    }
    Ok(invalid_ranges)
}

pub(crate) async fn copy_chunked_with_range_writes(
    request: ChunkedRangeWriteRequest<'_>,
) -> Result<Option<iris_core_domain::types::object::StableId>, BackendError> {
    let ChunkedRangeWriteRequest {
        src_backend,
        src,
        dst_backend,
        dst,
        on_conflict,
        total_len,
        requested_in_flight,
        mut recorder,
        source_identity,
        progress_tx,
        pause_rx,
        cancel_token,
        retry_policy,
    } = request;
    require_exact_chunked_destination(&on_conflict)?;
    let plan = plan_chunked_transfer(total_len, CHUNKED_RANGE_CHUNK_BYTES, requested_in_flight);
    let _request_budget = request_budget(plan.max_in_flight).await?;
    let retry = ChunkRetryControls {
        policy: retry_policy,
        pause_rx: pause_rx.clone(),
        cancel_token: cancel_token.clone(),
    };
    wait_for_resume_or_cancel(pause_rx.clone(), cancel_token.clone()).await?;
    // Persistent range sessions only support no-replace installation. Use a
    // fresh owned stage when the caller requests a different policy.
    if !matches!(on_conflict, ConflictResolution::Fail) {
        recorder = None;
    }
    if source_identity.is_none() {
        if let Some(recorder) = &recorder {
            // No stable source version means no persisted ranges are reusable.
            if let Some(session) = recorder
                .job_store
                .load_range_session(&recorder.job_id, recorder.entry_index)
                .map_err(jobstore_error_to_backend_error)?
            {
                recorder
                    .job_store
                    .discard_range_session(&session)
                    .map_err(jobstore_error_to_backend_error)?;
            }
        }
        recorder = None;
    }
    let mut persisted_session = None;
    let mut resumed = vec![false; plan.ranges.len()];
    let staging = if let (Some(recorder), Some(source_identity)) = (&mut recorder, source_identity)
    {
        let binding = serde_json::to_string(&(
            recorder.job_id.0,
            recorder.entry_index,
            &src.key.backend_id.0,
            &src.key.stable_id.0,
            &src.display_path,
            &source_identity,
            &dst.key.backend_id.0,
            &dst.key.stable_id.0,
            &dst.display_path,
            total_len,
            CHUNKED_RANGE_CHUNK_BYTES,
        ))
        .map_err(|e| BackendError::Internal(Box::new(e)))?;
        let mut retried_stage = false;
        let staging = loop {
            let mut session = match recorder
                .job_store
                .load_range_session(&recorder.job_id, recorder.entry_index)
                .map_err(jobstore_error_to_backend_error)?
            {
                Some(session) => {
                    if session.staging_path
                        != dst_backend.range_staging_path(dst, &session.session_id)?
                    {
                        return Err(BackendError::Internal(Box::new(std::io::Error::other(
                            "persisted range session identity mismatch",
                        ))));
                    }
                    if session.binding != binding {
                        if retried_stage
                            || !range_session_source_version_changed(
                                &session,
                                &recorder.job_id,
                                recorder.entry_index,
                                &src,
                                &source_identity,
                                dst,
                            )?
                        {
                            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                                "persisted range session identity mismatch",
                            ))));
                        }
                        recorder
                            .job_store
                            .discard_range_session(&session)
                            .map_err(jobstore_error_to_backend_error)?;
                        resumed.fill(false);
                        retried_stage = true;
                        continue;
                    }
                    if session.total_len != total_len {
                        return Err(BackendError::Internal(Box::new(std::io::Error::other(
                            "persisted range session identity mismatch",
                        ))));
                    }
                    session
                }
                None => {
                    static NEXT: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let session_id = format!(
                        "{:x}-{:x}-{:x}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos(),
                        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    let session = PersistedRangeSession {
                        file_identity: None,
                        job_id: recorder.job_id.clone(),
                        entry_index: recorder.entry_index,
                        staging_path: dst_backend.range_staging_path(dst, &session_id)?,
                        session_id,
                        binding: binding.clone(),
                        total_len,
                    };
                    recorder
                        .job_store
                        .save_range_session(&session)
                        .map_err(jobstore_error_to_backend_error)?;
                    session
                }
            };
            let staging = match dst_backend
                .open_range_write(
                    dst,
                    total_len,
                    &session.session_id,
                    &session.binding,
                    session.file_identity.as_deref(),
                )
                .await
            {
                Ok(staging) => staging,
                Err(error) => {
                    // Cleanup validates ownership and excludes live owners. Missing or
                    // incomplete owned staging is discarded with its chunk rows, never
                    // reconstructed from public destination bytes.
                    recorder
                        .job_store
                        .discard_range_session(&session)
                        .map_err(jobstore_error_to_backend_error)?;
                    if retried_stage {
                        return Err(error);
                    }
                    retried_stage = true;
                    continue;
                }
            };
            if session.file_identity.is_none() {
                if let Some(identity) = staging.file_identity()? {
                    recorder
                        .job_store
                        .bind_range_file_identity(&session, &identity)
                        .map_err(jobstore_error_to_backend_error)?;
                    session.file_identity = Some(identity);
                }
            }
            let invalid_ranges = seed_resumed_ranges(
                staging.as_ref(),
                recorder,
                &session.session_id,
                &plan,
                &mut resumed,
            )
            .await?;
            if !invalid_ranges.is_empty() {
                drop(staging);
                if retried_stage {
                    return Err(BackendError::Internal(Box::new(std::io::Error::other(
                        "owned staging range checksum mismatch",
                    ))));
                }
                for index in invalid_ranges {
                    resumed[index] = false;
                }
                retried_stage = true;
                continue;
            }
            persisted_session = Some(session);
            break staging;
        };
        staging
    } else {
        dst_backend
            .begin_range_write(dst, total_len, on_conflict)
            .await?
    };
    let mut completed_bytes = plan
        .ranges
        .iter()
        .zip(&resumed)
        .filter(|(_, done)| **done)
        .map(|(range, _)| range.length.unwrap_or(0))
        .sum::<u64>();
    let _ = progress_tx.send(ProgressInfo::single_file(
        completed_bytes,
        Some(total_len),
        false,
    ));
    let recorder_ref = &recorder;
    let persisted_session_for_completion = persisted_session.clone();
    let result = async move {
        let recorder = recorder_ref;
        let mut next_to_schedule = 0usize;
        let mut in_flight = FuturesUnordered::<ChunkFuture<'_>>::new();
        loop {
            wait_for_resume_or_cancel(pause_rx.clone(), cancel_token.clone()).await?;

            while in_flight.len() < plan.max_in_flight && next_to_schedule < plan.ranges.len() {
                let range = plan.ranges[next_to_schedule].clone();
                let index = next_to_schedule;
                next_to_schedule += 1;
                if resumed[index] {
                    continue;
                }
                in_flight.push(read_range_chunk(
                    src_backend,
                    src.clone(),
                    range,
                    recorder.clone(),
                    retry.clone(),
                ));
            }

            let Some(chunk) = in_flight.next().await else {
                break;
            };
            let chunk = chunk?;
            wait_for_resume_or_cancel(pause_rx.clone(), cancel_token.clone()).await?;
            let write_bytes: Arc<[u8]> = chunk.bytes.into();
            let write_result = retry_backend_operation(
                &retry.policy,
                retry.pause_rx.clone(),
                retry.cancel_token.clone(),
                || {
                    let reader = Cursor::new(Arc::clone(&write_bytes));
                    staging.write_range(Box::pin(reader), chunk.range.clone())
                },
            )
            .await;
            match write_result {
                Ok(_) => {
                    if let Some(recorder) = &recorder {
                        recorder.record(
                            &chunk.range,
                            PersistedChunkState::Completed,
                            Some(range_checksum(&write_bytes)),
                        )?;
                    }
                    completed_bytes =
                        completed_bytes.saturating_add(chunk.range.length.unwrap_or(0));
                    let _ = progress_tx.send(ProgressInfo::single_file(
                        completed_bytes,
                        Some(total_len),
                        false,
                    ));
                }
                Err(error) => {
                    if let Some(recorder) = &recorder {
                        recorder.record(&chunk.range, PersistedChunkState::Failed, None)?;
                        recorder
                            .job_store
                            .flush()
                            .map_err(jobstore_error_to_backend_error)?;
                    }
                    return Err(error);
                }
            }
        }

        if completed_bytes != total_len {
            if let Some(recorder) = recorder.as_ref() {
                recorder
                    .job_store
                    .flush()
                    .map_err(jobstore_error_to_backend_error)?;
            }
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "chunked range copy completed {completed_bytes} bytes for expected {total_len}"
                ),
            ))));
        }

        wait_for_resume_or_cancel(pause_rx, cancel_token).await?;
        let expected_ranges = plan
            .ranges
            .iter()
            .map(|range| (range.offset, range.length.unwrap_or(0)))
            .collect::<Vec<_>>();
        match (recorder.as_ref(), persisted_session_for_completion.as_ref()) {
            (Some(recorder), Some(session)) => recorder
                .job_store
                .persist_range_chunk_checksums(session, &expected_ranges)
                .map_err(jobstore_error_to_backend_error)?,
            (Some(recorder), None) => recorder
                .job_store
                .flush()
                .map_err(jobstore_error_to_backend_error)?,
            (None, None) => {}
            (None, Some(_)) => {
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "range session has no checksum recorder",
                ))));
            }
        }
        let id = staging.install_id();
        staging.complete().await?;
        Ok(id)
    }
    .await;
    // Cancellation (including a dropped future), transport errors and resource
    // exhaustion retain the session. Definitive abandonment removes it and its rows.
    if result.is_ok()
        || matches!(
            &result,
            Err(BackendError::Conflict { .. }
                | BackendError::Unsupported { .. }
                | BackendError::NotFound { .. }
                | BackendError::PermissionDenied { .. })
        )
    {
        if let (Some(recorder), Some(session)) = (&recorder, &persisted_session) {
            recorder
                .job_store
                .flush()
                .map_err(jobstore_error_to_backend_error)?;
            recorder
                .job_store
                .discard_range_session(session)
                .map_err(jobstore_error_to_backend_error)?;
        }
    }
    result
}
