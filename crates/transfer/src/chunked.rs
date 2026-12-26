use crate::error_handler::RetryPolicy;
use crate::method_selector::global_concurrency_governor;
use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::{ByteRange, ProgressInfo};
use iris_core_domain::types::transfer::JobId;
use iris_jobstore::repository::{JobStoreError, PersistedChunkState, PersistedChunkStateRow};
use iris_jobstore::writer_task::JobStore;
use sha2::{Digest, Sha256};
use std::future::Future;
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

#[path = "chunked/multipart.rs"]
mod multipart;
pub use multipart::abort_finished_upload;
#[path = "chunked/range_write.rs"]
mod range_write;

pub(crate) use multipart::{copy_chunked_to_multipart, reconcile_multipart_before_stream};
pub(crate) use range_write::copy_chunked_with_range_writes;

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
    operation: Operation,
) -> Result<T, BackendError>
where
    Operation: FnMut() -> OperationFuture,
    OperationFuture: Future<Output = Result<T, BackendError>>,
{
    tokio::select! {
        result = retry_mutation(policy, pause_rx, cancel_token.clone(), operation) => result,
        () = cancel_token.cancelled() => transfer_canceled(),
    }
}

// A dispatched multipart mutation can succeed even if we drop its future.
// Give a late response (especially a new upload ID) a bounded chance to arrive.
// Expiry is cancellation, never a retry or proof the server did nothing.
async fn retry_mutation<T, Operation, OperationFuture>(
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
            biased;
            result = operation() => result,
            () = async {
                cancel_token.cancelled().await;
                sleep(policy.multipart_grace).await;
            } => return transfer_canceled(),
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
            initial_delay: Duration::from_secs(60),
            ..RetryPolicy::default()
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
    async fn canceled_mutation_collects_late_success_but_releases_stalled_requests() {
        let (_tx, pause) = watch::channel(false);
        let policy = RetryPolicy {
            multipart_grace: Duration::from_millis(20),
            ..RetryPolicy::default()
        };
        for stalled in [false, true] {
            let cancel = CancellationToken::new();
            let request = retry_mutation(&policy, pause.clone(), cancel.clone(), || async {
                cancel.cancel();
                if stalled {
                    std::future::pending::<()>().await;
                }
                tokio::task::yield_now().await;
                Ok("upload id")
            });
            let result = tokio::time::timeout(Duration::from_secs(2), request)
                .await
                .unwrap();
            assert_eq!(result.ok(), (!stalled).then_some("upload id"));
        }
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
