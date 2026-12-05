use crate::error_handler::RetryPolicy;
use crate::method_selector::global_concurrency_governor;
use crate::verify::{verify_strong, VerifyResult};
use futures_util::stream::{FuturesUnordered, StreamExt};
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use iris_core_domain::types::multipart::{MultipartPart, MultipartUploadSession};
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::{ByteRange, ProgressInfo};
use iris_core_domain::types::transfer::JobId;
use iris_jobstore::repository::{
    JobStoreError, PersistedChunkState, PersistedChunkStateRow, PersistedMultipartUpload,
    PersistedRangeSession,
};
use iris_jobstore::writer_task::JobStore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

pub(crate) const CHUNKED_RANGE_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const CHUNKED_RANGE_MIN_BYTES: u64 = CHUNKED_RANGE_CHUNK_BYTES * 2;
pub(crate) const CHUNKED_RANGE_DEFAULT_IN_FLIGHT: usize = 8;
const CHUNKED_RANGE_MAX_IN_FLIGHT: usize = 16;
const TRANSFER_MEMORY_BUDGET_EXCEEDED_OPERATION: &str =
    "transfer range buffer exceeds memory budget";

type ChunkFuture<'a> = Pin<Box<dyn Future<Output = Result<RangeChunk, BackendError>> + Send + 'a>>;

#[derive(Clone)]
pub(crate) struct ChunkRetryControls {
    pub(crate) policy: RetryPolicy,
    pub(crate) pause_rx: watch::Receiver<bool>,
    pub(crate) cancel_token: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct ChunkStateRecorder {
    job_store: Arc<JobStore>,
    job_id: JobId,
    entry_index: u64,
    etag: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkedTransferPlan {
    max_in_flight: usize,
    ranges: Vec<ByteRange>,
}

#[derive(Debug)]
struct RangeChunk {
    range: ByteRange,
    bytes: Vec<u8>,
    _permit: MemoryBudgetPermit,
}

impl ChunkStateRecorder {
    pub(crate) fn new(
        job_store: Arc<JobStore>,
        job_id: JobId,
        entry_index: u64,
        etag: Option<String>,
    ) -> Self {
        Self {
            job_store,
            job_id,
            entry_index,
            etag,
        }
    }

    fn record(
        &self,
        range: &ByteRange,
        state: PersistedChunkState,
        checksum: Option<String>,
    ) -> Result<(), BackendError> {
        let chunk = PersistedChunkStateRow {
            job_id: self.job_id.clone(),
            entry_index: self.entry_index,
            offset: range.offset,
            len: range.length.unwrap_or(0),
            state,
            etag: self.etag.clone(),
            checksum,
        };
        self.job_store
            .upsert_chunk_state(&chunk)
            .map_err(jobstore_error_to_backend_error)
    }
}

pub(crate) fn should_use_chunked_range_write(
    total_len: Option<u64>,
    can_range_read: bool,
    can_range_write: bool,
) -> bool {
    can_range_read && can_range_write && total_len.is_some_and(|len| len >= CHUNKED_RANGE_MIN_BYTES)
}

pub(crate) struct ChunkedRangeWriteRequest<'a> {
    pub(crate) src_backend: &'a dyn BackendAdapter,
    pub(crate) src: ObjectRef,
    pub(crate) dst_backend: &'a dyn BackendAdapter,
    pub(crate) dst: &'a ObjectRef,
    pub(crate) on_conflict: ConflictResolution,
    pub(crate) total_len: u64,
    pub(crate) source_identity: Option<String>,
    pub(crate) requested_in_flight: usize,
    pub(crate) recorder: Option<ChunkStateRecorder>,
    pub(crate) progress_tx: &'a watch::Sender<ProgressInfo>,
    pub(crate) pause_rx: watch::Receiver<bool>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) retry_policy: RetryPolicy,
}

pub(crate) struct MultipartCopyRequest<'a> {
    pub(crate) src_backend: &'a dyn BackendAdapter,
    pub(crate) src: ObjectRef,
    pub(crate) dst_backend: &'a dyn BackendAdapter,
    pub(crate) dst: &'a ObjectRef,
    pub(crate) on_conflict: ConflictResolution,
    pub(crate) total_len: u64,
    pub(crate) part_size: u64,
    pub(crate) source_identity: Option<String>,
    pub(crate) requested_in_flight: usize,
    pub(crate) job_store: Arc<JobStore>,
    pub(crate) job_id: JobId,
    pub(crate) entry_index: u64,
    pub(crate) progress_tx: &'a watch::Sender<ProgressInfo>,
    pub(crate) retry: ChunkRetryControls,
}

// These sessions finish at a caller-selected destination. Neither completion API
// can report an alternate final object for verification or source deletion.
fn require_exact_chunked_destination(on_conflict: &ConflictResolution) -> Result<(), BackendError> {
    if matches!(on_conflict, ConflictResolution::Rename) {
        return Err(BackendError::Unsupported {
            operation: "automatic rename in chunked relay; select the destination first",
        });
    }
    Ok(())
}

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
    let _request_budget = request_budget(plan.max_in_flight).await?;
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
                        .remove_multipart_upload(&job_id, entry_index)
                        .map_err(jobstore_error_to_backend_error)?;
                    return Ok(());
                }
                Ok(false) => {}
                Err(_) if retry.cancel_token.is_cancelled() => return transfer_canceled(),
                Err(_) => return Err(list_error),
            }

            wait_for_resume_or_cancel(retry.pause_rx.clone(), retry.cancel_token.clone()).await?;
            job_store
                .remove_multipart_upload(&job_id, entry_index)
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
    loop {
        wait_for_resume_or_cancel(retry.pause_rx.clone(), retry.cancel_token.clone()).await?;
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
            let retry = retry.clone();
            in_flight.push(async move {
                let chunk =
                    read_range_chunk(src_backend, source, range.clone(), None, retry.clone())
                        .await?;
                let bytes: Arc<[u8]> = chunk.bytes.into();
                let part = retry_backend_operation(
                    &retry.policy,
                    retry.pause_rx,
                    retry.cancel_token,
                    || dst_backend.upload_multipart_part(&session, part_number, Arc::clone(&bytes)),
                )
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
        let part = result?;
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
    let completion = retry_backend_operation(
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
        .remove_multipart_upload(&job_id, entry_index)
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
        .remove_multipart_upload(&upload.job_id, upload.entry_index)
        .map_err(jobstore_error_to_backend_error)
}

async fn create_and_persist_multipart_session(
    backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    on_conflict: &ConflictResolution,
    journal: &MultipartJournal<'_>,
    retry: &ChunkRetryControls,
) -> Result<MultipartUploadSession, BackendError> {
    let session = retry_backend_operation(
        &retry.policy,
        retry.pause_rx.clone(),
        retry.cancel_token.clone(),
        || backend.create_multipart_upload(dst, on_conflict.clone()),
    )
    .await?;
    if let Err(error) = persist_multipart_session(journal, &session, false) {
        let _ = backend.abort_multipart_upload(&session).await;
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
        .remove_multipart_upload(job_id, entry_index)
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

pub(crate) async fn copy_chunked_with_range_writes(
    request: ChunkedRangeWriteRequest<'_>,
) -> Result<(), BackendError> {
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
            // The nonce in each range row binds it to this stage, not to similarly
            // shaped ranges left by an earlier attempt or bytes at the public path.
            recorder.etag = Some(format!("stage:{}", session.session_id));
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
            if staging.is_installed()
                && (!invalid_ranges.is_empty() || resumed.iter().any(|done| !done))
            {
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "installed range session requires every completed chunk checksum",
                ))));
            }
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
        staging.complete().await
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

pub(crate) fn plan_chunked_transfer(
    total_len: u64,
    chunk_len: u64,
    requested_in_flight: usize,
) -> ChunkedTransferPlan {
    let chunk_len = chunk_len.max(1);
    let max_in_flight = requested_in_flight.clamp(1, CHUNKED_RANGE_MAX_IN_FLIGHT);
    let mut ranges = Vec::new();
    let mut offset = 0;
    while offset < total_len {
        let len = (total_len - offset).min(chunk_len);
        ranges.push(ByteRange {
            offset,
            length: Some(len),
        });
        offset += len;
    }
    ChunkedTransferPlan {
        max_in_flight,
        ranges,
    }
}

fn read_range_chunk<'a>(
    backend: &'a dyn BackendAdapter,
    object: ObjectRef,
    range: ByteRange,
    recorder: Option<ChunkStateRecorder>,
    retry: ChunkRetryControls,
) -> ChunkFuture<'a> {
    Box::pin(async move {
        if let Some(recorder) = &recorder {
            recorder.record(&range, PersistedChunkState::Running, None)?;
        }
        let expected_len = range
            .length
            .and_then(|length| usize::try_from(length).ok())
            .ok_or(BackendError::Unsupported {
                operation: TRANSFER_MEMORY_BUDGET_EXCEEDED_OPERATION,
            })?;
        let result = retry_backend_operation(
            &retry.policy,
            retry.pause_rx,
            retry.cancel_token,
            || async {
                let permit = MemoryBudget::global().acquire(expected_len).await.ok_or(
                    BackendError::Unsupported {
                        operation: TRANSFER_MEMORY_BUDGET_EXCEEDED_OPERATION,
                    },
                )?;
                let mut handle = backend.read(&object, Some(range.clone())).await?;
                let mut bytes = Vec::with_capacity(expected_len);
                handle
                    .stream
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|error| stream_read_error_to_backend_error(&object, error))?;
                if bytes.len() != expected_len {
                    return Err(stream_read_error_to_backend_error(
                        &object,
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!(
                                "range returned {} bytes for expected {expected_len}",
                                bytes.len()
                            ),
                        ),
                    ));
                }
                Ok((bytes, permit))
            },
        )
        .await;

        match result {
            Ok((bytes, permit)) => Ok(RangeChunk {
                range,
                bytes,
                _permit: permit,
            }),
            Err(error) => {
                if let Some(recorder) = &recorder {
                    recorder.record(&range, PersistedChunkState::Failed, None)?;
                }
                Err(error)
            }
        }
    })
}

async fn retry_backend_operation<T, Operation, OperationFuture>(
    policy: &RetryPolicy,
    pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
    mut operation: Operation,
) -> Result<T, BackendError>
where
    Operation: FnMut() -> OperationFuture,
    OperationFuture: Future<Output = Result<T, BackendError>>,
{
    let mut attempt = 0;
    loop {
        wait_for_resume_or_cancel(pause_rx.clone(), cancel_token.clone()).await?;
        let result = tokio::select! {
            result = operation() => result,
            () = cancel_token.cancelled() => return transfer_canceled(),
        };
        match result {
            Ok(value) => return Ok(value),
            Err(error) if policy.should_retry(attempt, &error) => {
                let delay = policy.delay_for_attempt(attempt);
                attempt += 1;
                tokio::select! {
                    () = sleep(delay) => {}
                    () = cancel_token.cancelled() => return transfer_canceled(),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

async fn interruptible_probe<T, Operation, OperationFuture>(
    mut pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
    mut operation: Operation,
) -> Result<T, BackendError>
where
    Operation: FnMut() -> OperationFuture,
    OperationFuture: Future<Output = Result<T, BackendError>>,
{
    loop {
        wait_for_resume_or_cancel(pause_rx.clone(), cancel_token.clone()).await?;
        {
            let operation_future = operation();
            tokio::pin!(operation_future);
            loop {
                tokio::select! {
                    result = &mut operation_future => return result,
                    () = cancel_token.cancelled() => return transfer_canceled(),
                    changed = pause_rx.changed() => {
                        changed.map_err(|_| {
                            BackendError::Internal(Box::new(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                "pause control channel closed",
                            )))
                        })?;
                        if *pause_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn retry_interruptible_probe<T, Operation, OperationFuture>(
    policy: &RetryPolicy,
    pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
    mut operation: Operation,
) -> Result<T, BackendError>
where
    Operation: FnMut() -> OperationFuture,
    OperationFuture: Future<Output = Result<T, BackendError>>,
{
    let mut attempt = 0;
    loop {
        match interruptible_probe(pause_rx.clone(), cancel_token.clone(), &mut operation).await {
            Ok(value) => return Ok(value),
            Err(error) if policy.should_retry(attempt, &error) => {
                let delay = policy.delay_for_attempt(attempt);
                attempt += 1;
                tokio::select! {
                    () = sleep(delay) => {}
                    () = cancel_token.cancelled() => return transfer_canceled(),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn stream_read_error_to_backend_error(object: &ObjectRef, error: std::io::Error) -> BackendError {
    let backend_kind = object
        .key
        .backend_id
        .0
        .split_once(':')
        .map_or(object.key.backend_id.0.as_str(), |(kind, _)| kind);
    if matches!(backend_kind, "s3" | "sftp" | "smb" | "pcloud") {
        BackendError::Network(NetworkErrorDetail {
            message: format!("range stream read failed: {error}"),
            is_timeout: error.kind() == std::io::ErrorKind::TimedOut,
        })
    } else {
        BackendError::Internal(Box::new(error))
    }
}

fn jobstore_error_to_backend_error(error: JobStoreError) -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::other(error.to_string())))
}

pub(crate) fn range_checksum(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) async fn wait_for_resume_or_cancel(
    mut pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
) -> Result<(), BackendError> {
    loop {
        if cancel_token.is_cancelled() {
            return transfer_canceled();
        }
        if !*pause_rx.borrow() {
            return Ok(());
        }
        tokio::select! {
            changed = pause_rx.changed() => changed.map_err(|_| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pause control channel closed",
                )))
            })?,
            () = cancel_token.cancelled() => return transfer_canceled(),
        }
    }
}

pub(crate) fn transfer_canceled<T>() -> Result<T, BackendError> {
    Err(BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "transfer canceled",
    ))))
}

/// Holds `count` slots of the process-wide budget of in-flight transfer requests.
async fn request_budget(count: usize) -> Result<tokio::sync::OwnedSemaphorePermit, BackendError> {
    global_concurrency_governor()
        .acquire_in_flight(count)
        .await
        .ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "global transfer request budget closed",
            )))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[test]
    fn plan_chunked_transfer_splits_tail_range() {
        let plan = plan_chunked_transfer(10, 4, 3);

        assert_eq!(plan.max_in_flight, 3);
        assert_eq!(plan.ranges.len(), 3);
        assert_eq!(plan.ranges[0].offset, 0);
        assert_eq!(plan.ranges[0].length, Some(4));
        assert_eq!(plan.ranges[1].offset, 4);
        assert_eq!(plan.ranges[1].length, Some(4));
        assert_eq!(plan.ranges[2].offset, 8);
        assert_eq!(plan.ranges[2].length, Some(2));

        let capped = plan_chunked_transfer(10, 4, CHUNKED_RANGE_MAX_IN_FLIGHT + 1);
        assert_eq!(capped.max_in_flight, CHUNKED_RANGE_MAX_IN_FLIGHT);
    }

    #[tokio::test]
    async fn interruptible_probe_drops_and_restarts_after_pause() {
        struct DropSignal(Arc<tokio::sync::Notify>);

        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let (pause_tx, pause_rx) = watch::channel(false);
        let cancel_token = CancellationToken::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(AtomicU32::new(0));
        let operation = {
            let (started, dropped, release, attempts) = (
                Arc::clone(&started),
                Arc::clone(&dropped),
                Arc::clone(&release),
                Arc::clone(&attempts),
            );
            move || {
                let (started, dropped, release) = (
                    Arc::clone(&started),
                    Arc::clone(&dropped),
                    Arc::clone(&release),
                );
                let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                async move {
                    let _drop_signal = DropSignal(dropped);
                    started.notify_one();
                    release.notified().await;
                    Ok(attempt)
                }
            }
        };
        let probe = interruptible_probe(pause_rx, cancel_token, operation);
        tokio::pin!(probe);
        tokio::select! {
            () = started.notified() => {}
            result = &mut probe => panic!("probe ended before being paused: {result:?}"),
        }

        pause_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                () = dropped.notified() => {},
                result = &mut probe => panic!("probe ended instead of pausing: {result:?}"),
            }
        })
        .await
        .expect("pause did not drop the in-flight probe");
        tokio::select! {
            biased;
            result = &mut probe => panic!("paused probe completed before resume: {result:?}"),
            () = tokio::task::yield_now() => {}
        }

        release.notify_one();
        pause_tx.send_replace(false);
        let result = tokio::time::timeout(Duration::from_secs(2), &mut probe)
            .await
            .expect("probe did not resume")
            .expect("probe should complete after resume");
        assert_eq!(result, 1, "pause restarts the read-only probe");
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn retry_wait_exits_when_transfer_is_canceled_while_paused() {
        let (_pause_tx, pause_rx) = watch::channel(true);
        let cancel_token = CancellationToken::new();
        let cancel = cancel_token.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            cancel.cancel();
        });
        let calls = AtomicU32::new(0);

        let result: Result<(), BackendError> =
            retry_backend_operation(&RetryPolicy::default(), pause_rx, cancel_token, || {
                calls.fetch_add(1, Ordering::Relaxed);
                async { Ok(()) }
            })
            .await;

        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn retry_backoff_exits_immediately_after_cancellation() {
        let (_pause_tx, pause_rx) = watch::channel(false);
        let cancel_token = CancellationToken::new();
        let cancel = cancel_token.clone();
        let calls = AtomicU32::new(0);
        let policy = RetryPolicy {
            max_retries: 5,
            initial_delay: std::time::Duration::from_secs(60),
            max_delay: std::time::Duration::from_secs(60),
            backoff_factor: 2.0,
        };

        let result: Result<(), BackendError> =
            retry_backend_operation(&policy, pause_rx, cancel_token, || {
                calls.fetch_add(1, Ordering::Relaxed);
                cancel.cancel();
                async {
                    Err(BackendError::Network(NetworkErrorDetail {
                        message: "injected disconnect".to_string(),
                        is_timeout: false,
                    }))
                }
            })
            .await;

        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn retry_cancels_an_in_flight_backend_operation() {
        let (_pause_tx, pause_rx) = watch::channel(false);
        let cancel_token = CancellationToken::new();
        let cancel = cancel_token.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            cancel.cancel();
        });

        let result: Result<(), BackendError> =
            retry_backend_operation(&RetryPolicy::default(), pause_rx, cancel_token, || {
                std::future::pending()
            })
            .await;

        assert!(result.is_err());
    }
}
