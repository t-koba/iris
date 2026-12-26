use super::{
    interruptible_probe, jobstore_error_to_backend_error, plan_chunked_transfer, read_range_chunk,
    request_budget, require_exact_chunked_destination, retry_backend_operation,
    retry_interruptible_probe, retry_mutation, transfer_canceled, wait_for_resume_or_cancel,
    ChunkRetryControls, MultipartCopyRequest,
};
use crate::verify::{verify_strong, VerifyResult};
use futures_util::stream::{FuturesUnordered, StreamExt};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::multipart::{MultipartPart, MultipartUploadSession};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::JobId;
use iris_jobstore::repository::PersistedMultipartUpload;
use iris_jobstore::writer_task::JobStore;
use std::collections::HashMap;
use std::sync::Arc;

struct MultipartJournal<'a> {
    job_store: &'a JobStore,
    job_id: &'a JobId,
    entry_index: u64,
    total_len: u64,
    part_size: u64,
    source_identity: Option<String>,
}

pub(crate) async fn copy_chunked_to_multipart(
    request: MultipartCopyRequest<'_>,
) -> Result<(), BackendError> {
    let MultipartCopyRequest {
        src_backend,
        src,
        dst_backend,
        dst,
        on_conflict,
        total_len,
        part_size,
        source_identity,
        requested_in_flight,
        job_store,
        job_id,
        entry_index,
        progress_tx,
        retry,
    } = request;
    require_exact_chunked_destination(&on_conflict)?;
    let plan = plan_chunked_transfer(total_len, part_size, requested_in_flight);
    let _request_budget = tokio::select! {
        permit = request_budget(plan.max_in_flight) => permit?,
        () = retry.cancel_token.cancelled() => return transfer_canceled(),
    };
    if plan.ranges.len() > 10_000 {
        return Err(BackendError::Unsupported {
            operation: "multipart upload exceeds 10,000 parts",
        });
    }
    let journal = MultipartJournal {
        job_store: &job_store,
        job_id: &job_id,
        entry_index,
        total_len,
        part_size,
        source_identity: source_identity.clone(),
    };

    let persisted =
        load_bound_multipart_upload(dst_backend, dst, &job_store, &job_id, entry_index, &retry)
            .await?;
    let persisted_is_valid = persisted.as_ref().is_some_and(|upload| {
        source_identity.is_some()
            && upload.source_identity == source_identity
            && upload.total_len == total_len
            && upload.part_size == part_size
    });

    let mut session = if persisted_is_valid {
        multipart_session_from_persisted(persisted.as_ref().expect("validated upload exists"))
    } else {
        if let Some(stale) = &persisted {
            retire_stale_multipart_session(dst_backend, &job_store, stale, &retry).await?;
        }
        create_and_persist_multipart_session(dst_backend, dst, &on_conflict, &journal, &retry)
            .await?
    };

    let remote_parts = match retry_interruptible_probe(
        &retry.policy,
        retry.pause_rx.clone(),
        retry.cancel_token.clone(),
        || dst_backend.list_multipart_parts(&session),
    )
    .await
    {
        Ok(parts) => parts,
        Err(list_error @ BackendError::NotFound { .. }) if persisted_is_valid => {
            // Size alone cannot prove the destination holds our bytes: a
            // same-size competitor must never be mistaken for success.
            // Only byte-identical content recovers. A proven mismatch falls
            // through to a fresh upload with the requested conflict policy;
            // an unverifiable destination fails closed
            // with the original error so a move never deletes the source.
            match verified_destination_match(src_backend, &src, dst_backend, dst, total_len, &retry)
                .await
            {
                Ok(true) => {
                    wait_for_resume_or_cancel(retry.pause_rx.clone(), retry.cancel_token.clone())
                        .await?;
                    job_store
                        .remove_multipart_upload(&job_id, entry_index, &session.upload_id)
                        .map_err(jobstore_error_to_backend_error)?;
                    return Ok(());
                }
                Ok(false) => {}
                Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
                Err(_) => return Err(list_error),
            }

            wait_for_resume_or_cancel(retry.pause_rx.clone(), retry.cancel_token.clone()).await?;
            job_store
                .remove_multipart_upload(&job_id, entry_index, &session.upload_id)
                .map_err(jobstore_error_to_backend_error)?;
            session = create_and_persist_multipart_session(
                dst_backend,
                dst,
                &on_conflict,
                &journal,
                &retry,
            )
            .await?;
            Vec::new()
        }
        Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
        Err(error) => return Err(error),
    };

    let mut completed = HashMap::<i32, MultipartPart>::new();
    for part in remote_parts {
        let Some(index) = part
            .part_number
            .checked_sub(1)
            .and_then(|value| usize::try_from(value).ok())
        else {
            continue;
        };
        let Some(range) = plan.ranges.get(index) else {
            continue;
        };
        if part.size != range.length.unwrap_or(0) {
            continue;
        }
        completed.insert(part.part_number, part);
    }

    let mut completed_bytes = completed.values().map(|part| part.size).sum::<u64>();
    let _ = progress_tx.send(ProgressInfo::single_file(
        completed_bytes,
        Some(total_len),
        false,
    ));

    let mut next_to_schedule = 0usize;
    let mut in_flight = FuturesUnordered::new();
    let parts_cancel = retry.cancel_token.child_token();
    loop {
        while in_flight.len() < plan.max_in_flight && next_to_schedule < plan.ranges.len() {
            let index = next_to_schedule;
            next_to_schedule += 1;
            let part_number = i32::try_from(index + 1).expect("multipart part limit checked");
            if completed.contains_key(&part_number) {
                continue;
            }
            let range = plan.ranges[index].clone();
            let source = src.clone();
            let session = session.clone();
            let mut retry = retry.clone();
            retry.cancel_token = parts_cancel.clone();
            in_flight.push(async move {
                let chunk =
                    read_range_chunk(src_backend, source, range.clone(), None, retry.clone())
                        .await?;
                let bytes: Arc<[u8]> = chunk.bytes.into();
                let part =
                    retry_mutation(&retry.policy, retry.pause_rx, retry.cancel_token, || {
                        dst_backend.upload_multipart_part(&session, part_number, Arc::clone(&bytes))
                    })
                    .await?;
                if part.size != range.length.unwrap_or(0) {
                    return Err(BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "multipart upload reported an unexpected part size",
                    ))));
                }
                Ok::<_, BackendError>(part)
            });
        }

        let Some(result) = in_flight.next().await else {
            break;
        };
        let part = match result {
            Ok(part) => part,
            Err(error) => {
                // Stop pending reads and retries, but collect outstanding part
                // responses before cleanup can abort the remote upload.
                parts_cancel.cancel();
                while in_flight.next().await.is_some() {}
                return Err(error);
            }
        };
        completed_bytes = completed_bytes.saturating_add(part.size);
        completed.insert(part.part_number, part);
        let _ = progress_tx.send(ProgressInfo::single_file(
            completed_bytes,
            Some(total_len),
            false,
        ));
    }

    let mut parts = completed.into_values().collect::<Vec<_>>();
    parts.sort_by_key(|part| part.part_number);
    if parts.len() != plan.ranges.len() || completed_bytes != total_len {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "multipart upload did not complete every planned part",
        ))));
    }
    let completion = retry_mutation(
        &retry.policy,
        retry.pause_rx.clone(),
        retry.cancel_token.clone(),
        || dst_backend.complete_multipart_upload(&session, parts.clone(), on_conflict.clone()),
    )
    .await;
    if let Err(error) = completion {
        // A conditional rejection identifies a competing object, not a lost
        // success response. Equal size cannot establish that it is our data.
        if matches!(error, BackendError::Conflict { .. }) {
            // Commit the rejection before touching the remote session. A crash
            // after abort must leave a cleanup-only record, not a resumable one.
            persist_multipart_session(&journal, &session, true)?;
            cleanup_conflicted_multipart(
                dst_backend,
                &job_store,
                &job_id,
                entry_index,
                &session,
                &retry,
            )
            .await?;
            return Err(error);
        }
        // A non-conflict completion error (for example a lost response) may
        // recover only when the destination holds byte-identical content and
        // this upload is gone or is durably aborted. A live upload plus a
        // matching pre-existing destination is not evidence our completion
        // succeeded, and must not be forgotten from the journal.
        let destination_matches = match verified_destination_match(
            src_backend,
            &src,
            dst_backend,
            dst,
            total_len,
            &retry,
        )
        .await
        {
            Ok(matches) => matches,
            Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
            Err(_) => false,
        };
        if retry.cancel_token.is_cancelled() {
            return transfer_canceled();
        }
        if !destination_matches {
            return Err(error);
        }
        match retry_interruptible_probe(
            &retry.policy,
            retry.pause_rx.clone(),
            retry.cancel_token.clone(),
            || dst_backend.list_multipart_parts(&session),
        )
        .await
        {
            Err(BackendError::NotFound { .. }) => {}
            Ok(_) => match abort_multipart_session(dst_backend, &session, &retry).await {
                Ok(()) => {}
                Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
                Err(_) => return Err(error),
            },
            Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
            Err(_) => return Err(error),
        }
    }
    wait_for_resume_or_cancel(retry.pause_rx.clone(), retry.cancel_token.clone()).await?;
    job_store
        .remove_multipart_upload(&job_id, entry_index, &session.upload_id)
        .map_err(jobstore_error_to_backend_error)?;
    Ok(())
}

pub(crate) async fn reconcile_multipart_before_stream(
    backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    job_store: &JobStore,
    job_id: &JobId,
    entry_index: u64,
    retry: &ChunkRetryControls,
) -> Result<(), BackendError> {
    if let Some(stale) =
        load_bound_multipart_upload(backend, dst, job_store, job_id, entry_index, retry).await?
    {
        retire_stale_multipart_session(backend, job_store, &stale, retry).await?;
    }
    Ok(())
}

async fn load_bound_multipart_upload(
    backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    job_store: &JobStore,
    job_id: &JobId,
    entry_index: u64,
    retry: &ChunkRetryControls,
) -> Result<Option<PersistedMultipartUpload>, BackendError> {
    let Some(upload) = job_store
        .load_multipart_upload(job_id, entry_index)
        .map_err(jobstore_error_to_backend_error)?
    else {
        return Ok(None);
    };
    // The journal stores the adapter's canonical destination key, not the display path.
    if upload.destination_backend != dst.key.backend_id.0
        || upload.destination_path
            != retry_interruptible_probe(
                &retry.policy,
                retry.pause_rx.clone(),
                retry.cancel_token.clone(),
                || backend.get_stable_id(dst),
            )
            .await?
            .0
    {
        return Err(BackendError::Conflict {
            object: Box::new(dst.clone()),
        });
    }
    if upload.cleanup_pending {
        // A known competing object is still a conflict after cleanup. Do not
        // treat an absent upload as proof of completion or replace the object.
        cleanup_conflicted_multipart(
            backend,
            job_store,
            job_id,
            entry_index,
            &multipart_session_from_persisted(&upload),
            retry,
        )
        .await?;
        return Err(BackendError::Conflict {
            object: Box::new(dst.clone()),
        });
    }
    Ok(Some(upload))
}

async fn abort_multipart_session(
    backend: &dyn BackendAdapter,
    session: &MultipartUploadSession,
    retry: &ChunkRetryControls,
) -> Result<(), BackendError> {
    match retry_backend_operation(
        &retry.policy,
        retry.pause_rx.clone(),
        retry.cancel_token.clone(),
        || backend.abort_multipart_upload(session),
    )
    .await
    {
        Err(BackendError::NotFound { .. }) => Ok(()),
        result => result,
    }
}

// Keep the durable handle until the retryable, cancellable abort is confirmed.
async fn retire_stale_multipart_session(
    backend: &dyn BackendAdapter,
    job_store: &JobStore,
    upload: &PersistedMultipartUpload,
    retry: &ChunkRetryControls,
) -> Result<(), BackendError> {
    abort_multipart_session(backend, &multipart_session_from_persisted(upload), retry).await?;
    job_store
        .remove_multipart_upload(&upload.job_id, upload.entry_index, &upload.upload_id)
        .map_err(jobstore_error_to_backend_error)
}

async fn create_and_persist_multipart_session(
    backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    on_conflict: &ConflictResolution,
    journal: &MultipartJournal<'_>,
    retry: &ChunkRetryControls,
) -> Result<MultipartUploadSession, BackendError> {
    let session = retry_mutation(
        &retry.policy,
        retry.pause_rx.clone(),
        retry.cancel_token.clone(),
        || backend.create_multipart_upload(dst, on_conflict.clone()),
    )
    .await?;
    if let Err(error) = persist_multipart_session(journal, &session, false) {
        let _ = tokio::time::timeout(
            retry.policy.multipart_grace,
            backend.abort_multipart_upload(&session),
        )
        .await;
        return Err(error);
    }
    Ok(session)
}

async fn cleanup_conflicted_multipart(
    backend: &dyn BackendAdapter,
    job_store: &JobStore,
    job_id: &JobId,
    entry_index: u64,
    session: &MultipartUploadSession,
    retry: &ChunkRetryControls,
) -> Result<(), BackendError> {
    // A canceled request must stop promptly; other failed cleanup keeps the
    // durable row so a later resume can retry it.
    if let Err(error) = abort_multipart_session(backend, session, retry).await {
        if retry.cancel_token.is_cancelled() {
            return Err(error);
        }
        return Ok(());
    }
    job_store
        .remove_multipart_upload(job_id, entry_index, &session.upload_id)
        .map_err(jobstore_error_to_backend_error)
}

async fn verified_destination_match(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    total_len: u64,
    retry: &ChunkRetryControls,
) -> Result<bool, BackendError> {
    interruptible_probe(retry.pause_rx.clone(), retry.cancel_token.clone(), || {
        verified_destination_match_inner(src_backend, src, dst_backend, dst, total_len)
    })
    .await
}

async fn verified_destination_match_inner(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    total_len: u64,
) -> Result<bool, BackendError> {
    // A size mismatch already proves the destination is not our data.
    let size_matches = dst_backend
        .stat(dst)
        .await
        .ok()
        .and_then(|metadata| (!metadata.is_dir).then_some(metadata.size).flatten())
        == Some(total_len);
    if !size_matches {
        return Ok(false);
    }
    // Only byte-identical content may recover. A mismatch is a proven
    // competitor; any verification failure leaves the destination
    // unverifiable and must fail closed.
    match verify_strong(src_backend, src, dst_backend, dst).await {
        Ok(VerifyResult::Match) => Ok(true),
        Ok(VerifyResult::Mismatch { .. } | VerifyResult::Inconclusive { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

fn persist_multipart_session(
    journal: &MultipartJournal<'_>,
    session: &MultipartUploadSession,
    cleanup_pending: bool,
) -> Result<(), BackendError> {
    journal
        .job_store
        .save_multipart_upload(&PersistedMultipartUpload {
            job_id: journal.job_id.clone(),
            entry_index: journal.entry_index,
            destination_backend: session.destination.key.backend_id.0.clone(),
            destination_path: session.destination.display_path.clone(),
            source_identity: journal.source_identity.clone(),
            upload_id: session.upload_id.clone(),
            total_len: journal.total_len,
            part_size: journal.part_size,
            cleanup_pending,
        })
        .map_err(jobstore_error_to_backend_error)
}

/// Only forget a terminal session after the service confirms its retirement.
pub async fn abort_finished_upload(
    store: &JobStore,
    backend: &dyn BackendAdapter,
    upload: &PersistedMultipartUpload,
) -> Result<(), BackendError> {
    tokio::time::timeout(
        crate::error_handler::RetryPolicy::default().multipart_grace,
        backend.abort_multipart_upload(&multipart_session_from_persisted(upload)),
    )
    .await
    .map_err(|error| BackendError::Internal(Box::new(error)))??;
    store
        .remove_multipart_upload(&upload.job_id, upload.entry_index, &upload.upload_id)
        .map_err(jobstore_error_to_backend_error)
}

fn multipart_session_from_persisted(upload: &PersistedMultipartUpload) -> MultipartUploadSession {
    MultipartUploadSession {
        upload_id: upload.upload_id.clone(),
        destination: ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId(upload.destination_backend.clone()),
                stable_id: StableId(upload.upload_id.clone()),
            },
            parent_stable_id: None,
            display_path: upload.destination_path.clone(),
        },
    }
}
