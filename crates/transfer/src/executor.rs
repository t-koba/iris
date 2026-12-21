use crate::chunked::{
    copy_chunked_to_multipart, copy_chunked_with_range_writes, reconcile_multipart_before_stream,
    should_use_chunked_range_write, transfer_canceled, ChunkRetryControls, ChunkStateRecorder,
    ChunkedRangeWriteRequest, MultipartCopyRequest, CHUNKED_RANGE_DEFAULT_IN_FLIGHT,
    CHUNKED_RANGE_MIN_BYTES,
};
use crate::error_handler::RetryPolicy;
use crate::method_selector::recommended_workers_for_backend;
use crate::verify::verify_copy;
use iris_core_domain::backend_adapter::{BackendAdapter, CopyControl};
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::metadata::{is_strong_http_etag, MetadataResult};
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::{ConflictResolution, CopyOptions};
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::transfer::JobId;
use iris_jobstore::writer_task::JobStore;
use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::watch;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info_span, warn, Instrument};

type CancelFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type PauseFuture = Pin<Box<dyn Future<Output = Result<(), watch::error::RecvError>> + Send>>;

#[derive(Debug)]
pub struct TransferResult {
    /// Strong ETag observed before reading the source; never refreshed after copying.
    pub source_etag: Option<String>,
    /// A revision was removed, not the source name; a path-based Undo cannot reverse this.
    pub removed_pinned_source: bool,
    pub bytes_transferred: u64,
    /// Exact destination returned by the write, when the adapter confirms its identity.
    pub destination: Option<ObjectRef>,
    /// ETag returned by the destination write; cleanup consumers validate its strength.
    pub destination_etag: Option<String>,
}

// copy_buf retries Interrupted synchronously, but cancellation is permanent.
#[derive(Debug)]
struct RelayCanceled;

impl std::fmt::Display for RelayCanceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("transfer canceled")
    }
}

impl std::error::Error for RelayCanceled {}

struct ProgressReader {
    #[cfg(test)]
    reported_cancel: bool,
    inner: Pin<Box<dyn AsyncRead + Send>>,
    progress_tx: watch::Sender<ProgressInfo>,
    bytes_read: u64,
    /// Exact bytes read so far, shared with the caller after the reader is boxed.
    bytes: Arc<AtomicU64>,
    /// Bytes at the last notification; notify only after a large enough change.
    bytes_last_notified: u64,
    last_notify_at: Instant,
    bytes_total: Option<u64>,
    pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
    cancel_wait: CancelFuture,
    wait_for_resume: Option<PauseFuture>,
}

const PROGRESS_READER_READ_BYTES: usize = 64 * 1024;
const PROGRESS_NOTIFY_INTERVAL_SLOW: u64 = 64 * 1024;
const PROGRESS_NOTIFY_INTERVAL_DEFAULT: u64 = 256 * 1024;
const PROGRESS_NOTIFY_INTERVAL_FAST: u64 = 1024 * 1024;
const PROGRESS_NOTIFY_MIN_ELAPSED: Duration = Duration::from_millis(50);
const PROGRESS_NOTIFY_SLOW_BPS: u64 = 1024 * 1024;
const PROGRESS_NOTIFY_FAST_BPS: u64 = 50 * 1024 * 1024;

impl ProgressReader {
    fn canceled(&mut self) -> Poll<std::io::Result<()>> {
        // Fail the test instead of spinning inside one copy_buf poll on regression.
        #[cfg(test)]
        assert!(
            !std::mem::replace(&mut self.reported_cancel, true),
            "retried canceled read"
        );
        Poll::Ready(Err(std::io::Error::other(RelayCanceled)))
    }

    fn new(
        inner: Pin<Box<dyn AsyncRead + Send>>,
        bytes_total: Option<u64>,
        progress_tx: watch::Sender<ProgressInfo>,
        pause_rx: watch::Receiver<bool>,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            inner,
            progress_tx,
            bytes_read: 0,
            bytes: Arc::new(AtomicU64::new(0)),
            bytes_last_notified: 0,
            last_notify_at: Instant::now(),
            bytes_total,
            pause_rx,
            #[cfg(test)]
            reported_cancel: false,
            cancel_wait: Box::pin(cancel_token.clone().cancelled_owned()),
            cancel_token,
            wait_for_resume: None,
        }
    }

    fn byte_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bytes)
    }

    fn notify_interval_bytes(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.last_notify_at);
        if elapsed.is_zero() {
            return PROGRESS_NOTIFY_INTERVAL_DEFAULT;
        }

        let delta = self.bytes_read.saturating_sub(self.bytes_last_notified);
        let bytes_per_second = delta.saturating_mul(1000) / elapsed.as_millis().max(1) as u64;
        if bytes_per_second >= PROGRESS_NOTIFY_FAST_BPS {
            PROGRESS_NOTIFY_INTERVAL_FAST
        } else if bytes_per_second <= PROGRESS_NOTIFY_SLOW_BPS {
            PROGRESS_NOTIFY_INTERVAL_SLOW
        } else {
            PROGRESS_NOTIFY_INTERVAL_DEFAULT
        }
    }
}

impl AsyncRead for ProgressReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();

        if this.cancel_token.is_cancelled() || this.cancel_wait.as_mut().poll(cx).is_ready() {
            return this.canceled();
        }

        while *this.pause_rx.borrow() {
            if this.wait_for_resume.is_none() {
                let mut pause_rx = this.pause_rx.clone();
                this.wait_for_resume = Some(Box::pin(async move {
                    loop {
                        pause_rx.changed().await?;
                        if !*pause_rx.borrow() {
                            return Ok(());
                        }
                    }
                }));
            }

            match this
                .wait_for_resume
                .as_mut()
                .expect("pause future must exist")
                .as_mut()
                .poll(cx)
            {
                Poll::Ready(Ok(())) => {
                    this.wait_for_resume = None;
                }
                Poll::Ready(Err(_)) => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "pause control channel closed",
                    )));
                }
                Poll::Pending => return Poll::Pending,
            }

            if this.cancel_token.is_cancelled() {
                return this.canceled();
            }
        }

        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let bytes_just_read = if let Some(total) = this.bytes_total {
            let remaining = total.saturating_sub(this.bytes_read);
            if remaining == 0 {
                let mut probe = [0_u8; 1];
                let mut probe_buf = ReadBuf::new(&mut probe);
                return match this.inner.as_mut().poll_read(cx, &mut probe_buf) {
                    Poll::Ready(Ok(())) if probe_buf.filled().is_empty() => Poll::Ready(Ok(())),
                    Poll::Ready(Ok(())) => Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "source stream exceeded its advertised length",
                    ))),
                    other => other,
                };
            }
            let mut scratch = [MaybeUninit::uninit(); PROGRESS_READER_READ_BYTES];
            let limit = remaining
                .min(buf.remaining() as u64)
                .min(scratch.len() as u64) as usize;
            let mut source_buf = ReadBuf::uninit(&mut scratch[..limit]);
            match this.inner.as_mut().poll_read(cx, &mut source_buf) {
                Poll::Ready(Ok(())) => {
                    let bytes = source_buf.filled();
                    if bytes.is_empty() {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "source stream ended before its advertised length",
                        )));
                    }
                    buf.put_slice(bytes);
                    bytes.len() as u64
                }
                other => return other,
            }
        } else {
            let filled_before = buf.filled().len();
            match this.inner.as_mut().poll_read(cx, buf) {
                Poll::Ready(Ok(())) => (buf.filled().len() - filled_before) as u64,
                other => return other,
            }
        };
        let Some(next_bytes_read) = this.bytes_read.checked_add(bytes_just_read) else {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "source byte count overflow",
            )));
        };
        this.bytes_read = next_bytes_read;
        this.bytes.store(next_bytes_read, Ordering::Relaxed);
        if bytes_just_read > 0 {
            let now = Instant::now();
            let delta = this.bytes_read - this.bytes_last_notified;
            let is_eof = this
                .bytes_total
                .is_some_and(|total| this.bytes_read >= total);
            let interval = this.notify_interval_bytes(now);
            let elapsed = now.saturating_duration_since(this.last_notify_at);
            if delta >= interval || elapsed >= PROGRESS_NOTIFY_MIN_ELAPSED || is_eof {
                this.bytes_last_notified = this.bytes_read;
                this.last_notify_at = now;
                let _ = this.progress_tx.send(ProgressInfo::single_file(
                    this.bytes_read,
                    this.bytes_total,
                    false,
                ));
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[derive(Clone, Debug)]
pub struct TransferControl {
    pause_tx: watch::Sender<bool>,
    cancel_token: CancellationToken,
}

impl TransferControl {
    pub fn new() -> Self {
        let (pause_tx, _pause_rx) = watch::channel(false);
        Self {
            pause_tx,
            cancel_token: CancellationToken::new(),
        }
    }

    /// `send_replace`, not `send`: with no transfer subscribed at the moment, `send` would drop
    /// the request and the next file of the job would start unpaused.
    pub fn pause(&self) {
        self.pause_tx.send_replace(true);
    }

    pub fn resume(&self) {
        self.pause_tx.send_replace(false);
    }

    pub fn cancel(&self) {
        self.cancel_token.cancel();
    }

    pub fn pause_receiver(&self) -> watch::Receiver<bool> {
        self.pause_tx.subscribe()
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }
}

impl CopyControl for TransferControl {
    fn check_cancelled(&self) -> Result<(), BackendError> {
        if self.cancel_token.is_cancelled() {
            transfer_canceled()
        } else {
            Ok(())
        }
    }
}

impl Default for TransferControl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
pub use crate::move_recovery::retention::{
    MoveRetention, Refused as RetentionError, RetainedMoveProposal,
};

#[cfg(windows)]
impl RetainedMoveProposal {
    /// Check cancellation before creating the private sibling, then run the
    /// retained relay exactly as the synthetic harness: provision from the
    /// pinned source with `Fail` semantics and no resume or fallback.
    /// Single consumption: `self` is moved and cannot be reused.
    pub async fn confirm(
        self,
        control: &TransferControl,
        progress: &watch::Sender<ProgressInfo>,
    ) -> Result<TransferResult, BackendError> {
        use iris_core_domain::types::options::ConflictResolution;
        control.check_cancelled()?;
        let backend = self.pinned.key.backend_id.clone();
        let retention = {
            let store = self.store.clone();
            let pinned = self.pinned.clone();
            let backend = backend.clone();
            let leaf = self.recovery_leaf.clone();
            tokio::task::spawn_blocking(move || {
                crate::move_recovery::retention::MoveRetention::provision(
                    store, &pinned, &backend, &leaf,
                )
            })
            .await
            .map_err(|error| BackendError::Internal(Box::new(std::io::Error::other(error))))?
            .map_err(|_| BackendError::Unsupported {
                operation: "retention preflight",
            })?
        };
        let (dst_backend, dst) = self.reservation.relay_target();
        let retention_cleanup = retention.clone();
        let result = move_via_copy_with_verify_and_control(
            &*self.source,
            &self.pinned,
            dst_backend,
            dst,
            progress,
            MoveCopyOptions {
                retention: Some(retention),
                on_conflict: ConflictResolution::Fail,
                control: Some(control),
                ..Default::default()
            },
        )
        .await;
        if result.is_err() {
            // A definite failure after taking the reservation is discarded by
            // the relay itself (see execute_copy_delete_move). A relay that
            // stops earlier, canceled or failed while capturing the source
            // pin, never reaches that cleanup, so discard the exact empty
            // sibling here while the source pin is still live. Anything
            // recorded, drained, non-empty or replaced is preserved.
            let object = self.pinned.clone();
            let _ =
                tokio::task::spawn_blocking(move || retention_cleanup.discard_if_empty(&object))
                    .await;
        }
        result
    }
}

#[derive(Clone, Default)]
pub struct MoveCopyOptions<'a> {
    /// Only for an immutable source and a server-side copy within the source backend.
    pub server_side: bool,
    /// Relay a live, pre-pinned LocalFS source. Retention replaces disposition;
    /// failure never falls back to deletion. The caller must release the pin
    /// after the attempt, including on early refusal (release is idempotent).
    #[cfg(windows)]
    pub retention: Option<MoveRetention>,
    /// Conflict policy for the destination write; defaults to no replacement.
    pub on_conflict: ConflictResolution,
    pub control: Option<&'a TransferControl>,
    pub resumable: Option<&'a ResumableTransferContext>,
    pub user_requested_strong_verify: bool,
    pub high_risk_path: bool,
    pub retry_policy: Option<&'a RetryPolicy>,
}

impl MoveCopyOptions<'_> {
    fn uses_pin(&self, advertised: bool) -> bool {
        #[cfg(windows)]
        if self.retention.is_some() {
            return true;
        }
        advertised
    }
}

/// Journal for recoverable multipart and owned local range sessions. Cancellation
/// retains staging; restart validates its binding and checksums before reusing ranges.
/// Successful installation, definitive abandonment and job deletion remove staging.
#[derive(Clone)]
pub struct ResumableTransferContext {
    pub job_store: Arc<JobStore>,
    pub job_id: JobId,
    pub entry_index: u64,
}

#[derive(Clone, Default)]
pub struct CopyRelayOptions<'a> {
    /// Conflict policy for the destination write; defaults to no replacement.
    pub on_conflict: ConflictResolution,
    pub control: Option<&'a TransferControl>,
    pub resumable: Option<&'a ResumableTransferContext>,
    pub retry_policy: Option<&'a RetryPolicy>,
}

fn source_resume_identity(metadata: &MetadataResult) -> Option<String> {
    if let Some(etag) = metadata.etag.as_deref() {
        return Some(format!("etag:{etag}"));
    }
    let modified = metadata
        .mtime?
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "mtime:{}:{}:size:{}",
        modified.as_secs(),
        modified.subsec_nanos(),
        metadata.size?
    ))
}

#[tracing::instrument(skip(src_backend, dst_backend, progress_tx, options), fields(src = %src.display_path, dst = %dst.display_path))]
/// Reads `src` and writes `dst`, reporting byte progress on the watch channel.
pub async fn client_relay_copy(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    options: CopyRelayOptions<'_>,
) -> Result<TransferResult, BackendError> {
    relay_copy(
        src_backend,
        src,
        dst_backend,
        dst,
        progress_tx,
        options,
        RelayMode::Copy,
    )
    .await
}

enum RelayMode {
    Copy,
    Move,
    PinnedMove,
}

async fn relay_copy(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    options: CopyRelayOptions<'_>,
    mode: RelayMode,
) -> Result<TransferResult, BackendError> {
    let pinned = matches!(mode, RelayMode::PinnedMove);
    let src_capabilities = src_backend.capabilities();
    let conditional_move =
        matches!(mode, RelayMode::Move) && src_capabilities.can_conditional_trash;
    // Range sources require stat metadata; a non-range source may use size only when a
    // strong ETag can bind the subsequent full read to the same representation.
    let src_metadata = match src_backend.stat(src).await {
        Ok(metadata) => Some(metadata),
        Err(error) if pinned || conditional_move || src_capabilities.can_range_read => {
            return Err(error)
        }
        Err(_) => None,
    };
    if conditional_move {
        require_move_etag(
            src_metadata
                .as_ref()
                .filter(|m| !m.is_dir)
                .and_then(|m| m.etag.as_deref()),
        )?;
    }
    let mut result = relay_copy_data(
        src_backend,
        src,
        dst_backend,
        dst,
        progress_tx,
        options,
        (src_metadata.as_ref(), pinned),
    )
    .await?;
    if let Some(mtime) = src_metadata.as_ref().and_then(|metadata| metadata.mtime) {
        preserve_destination_mtime(
            dst_backend,
            result.destination.as_ref().unwrap_or(dst),
            mtime,
        )
        .await;
    }
    if !pinned {
        result.source_etag = src_metadata
            .and_then(|metadata| metadata.etag)
            .filter(|tag| is_strong_http_etag(tag));
    }
    Ok(result)
}

/// Writes an already-open full stream with a known length, without range reads or a resume journal.
/// Reports progress and preserves `source_mtime` when provided and supported by the destination.
pub async fn client_relay_copy_from_handle(
    source: ReadHandle,
    source_mtime: Option<SystemTime>,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    on_conflict: ConflictResolution,
    control: Option<&TransferControl>,
) -> Result<TransferResult, BackendError> {
    let ReadHandle {
        stream,
        content_length: Some(total_bytes),
        content_range: None,
    } = source
    else {
        return Err(BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "relay copy requires a full stream with a known content length",
        ))));
    };
    let control = control.cloned().unwrap_or_default();
    if control.cancel_token.is_cancelled() {
        return transfer_canceled();
    }
    let result = write_relay_stream(
        stream,
        Some(total_bytes),
        dst_backend,
        dst,
        progress_tx,
        on_conflict,
        &control,
    )
    .await?;
    if let Some(mtime) = source_mtime {
        preserve_destination_mtime(
            dst_backend,
            result.destination.as_ref().unwrap_or(dst),
            mtime,
        )
        .await;
    }
    Ok(result)
}

/// Give the destination the source's modification time instead of the relay write time. Destinations that cannot store one (S3, pCloud) are left as they are, and a
/// failure only loses the timestamp, never the copied bytes, so it is logged rather than returned.
async fn preserve_destination_mtime(
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    mtime: SystemTime,
) {
    match dst_backend.set_mtime(dst, mtime).await {
        Ok(()) | Err(BackendError::Unsupported { .. }) => {}
        Err(error) => warn!(
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "failed to preserve the source modification time: {error}"
        ),
    }
}

async fn relay_copy_data(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    options: CopyRelayOptions<'_>,
    (source_metadata, pinned): (Option<&MetadataResult>, bool),
) -> Result<TransferResult, BackendError> {
    let control = options.control.cloned().unwrap_or_default();
    let retry_policy = options.retry_policy.cloned().unwrap_or_default();
    let retry_controls = || ChunkRetryControls {
        policy: retry_policy.clone(),
        pause_rx: control.pause_receiver(),
        cancel_token: control.cancel_token(),
    };
    let src_capabilities = src_backend.capabilities();
    let dst_capabilities = dst_backend.capabilities();
    // An in-memory pin has no persistent journal identity. Do not reuse ranges
    // from another attempt on the strength of metadata such as an S3 ETag.
    let unpinned_metadata = source_metadata.filter(|_| !pinned);
    let range_total_bytes = src_capabilities
        .can_range_read
        .then(|| {
            source_metadata
                .and_then(|metadata| (!metadata.is_dir).then_some(metadata.size).flatten())
        })
        .flatten();
    // Only a reopenable journal can own a persistent stage or remote upload.
    let resumable = options
        .resumable
        .filter(|context| context.job_store.is_file_backed());
    if let (Some(context), Some(part_size), Some(total_len)) = (
        resumable,
        dst_backend.multipart_part_size(),
        range_total_bytes,
    ) {
        if src_capabilities.can_range_read && total_len >= CHUNKED_RANGE_MIN_BYTES {
            let max_in_flight = recommended_workers_for_backend(
                &dst.key.backend_id.0,
                CHUNKED_RANGE_DEFAULT_IN_FLIGHT,
            );
            copy_chunked_to_multipart(MultipartCopyRequest {
                src_backend,
                src: src.clone(),
                dst_backend,
                dst,
                on_conflict: options.on_conflict,
                total_len,
                part_size,
                source_identity: unpinned_metadata.and_then(source_resume_identity),
                requested_in_flight: max_in_flight,
                job_store: Arc::clone(&context.job_store),
                job_id: context.job_id.clone(),
                entry_index: context.entry_index,
                progress_tx,
                retry: retry_controls(),
            })
            .await?;
            return Ok(finish_file(progress_tx, total_len));
        }
    }
    if should_use_chunked_range_write(
        range_total_bytes,
        src_capabilities.can_range_read,
        dst_capabilities.can_range_write,
    ) {
        let total_bytes = range_total_bytes.expect("chunked range write copy requires known size");
        let max_in_flight =
            recommended_workers_for_backend(&src.key.backend_id.0, CHUNKED_RANGE_DEFAULT_IN_FLIGHT);
        let recorder = resumable.map(|context| {
            ChunkStateRecorder::new(
                Arc::clone(&context.job_store),
                context.job_id.clone(),
                context.entry_index,
                unpinned_metadata.and_then(|metadata| metadata.etag.clone()),
            )
        });
        copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
            src_backend,
            src: src.clone(),
            dst_backend,
            dst,
            on_conflict: options.on_conflict,
            total_len: total_bytes,
            source_identity: unpinned_metadata.and_then(source_resume_identity),
            requested_in_flight: max_in_flight,
            recorder,
            progress_tx,
            pause_rx: control.pause_receiver(),
            cancel_token: control.cancel_token(),
            retry_policy,
        })
        .await?;
        return Ok(finish_file(progress_tx, total_bytes));
    }
    if let Some(context) = resumable {
        reconcile_multipart_before_stream(
            dst_backend,
            dst,
            &context.job_store,
            &context.job_id,
            context.entry_index,
            &retry_controls(),
        )
        .await?;
    }
    let conditional_size = unpinned_metadata.and_then(|metadata| {
        let size = (!metadata.is_dir).then_some(metadata.size).flatten()?;
        let etag = metadata.etag.as_deref()?;
        is_strong_http_etag(etag).then_some((size, etag))
    });
    let (src_handle, validated_size) = if let Some((size, etag)) = conditional_size {
        match src_backend.read_with_etag(src, etag).await {
            Ok(handle) => (handle, Some(size)),
            Err(BackendError::Unsupported { .. }) => (src_backend.read(src, None).await?, None),
            Err(error) => return Err(error),
        }
    } else {
        (src_backend.read(src, None).await?, None)
    };
    let expected = if pinned {
        source_metadata.and_then(|metadata| metadata.size)
    } else {
        validated_size.or_else(|| src_handle.content_length.and(range_total_bytes))
    };
    let total_bytes = match (expected, src_handle.content_length) {
        (Some(expected), Some(actual)) if expected != actual => {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "source size changed between metadata and read",
            ))));
        }
        (Some(expected), _) => Some(expected),
        (None, actual) => actual,
    };
    if control.cancel_token.is_cancelled() {
        return transfer_canceled();
    }
    write_relay_stream(
        src_handle.stream,
        total_bytes,
        dst_backend,
        dst,
        progress_tx,
        options.on_conflict,
        &control,
    )
    .await
}

async fn write_relay_stream(
    source_reader: Pin<Box<dyn AsyncRead + Send>>,
    total_bytes: Option<u64>,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    on_conflict: ConflictResolution,
    control: &TransferControl,
) -> Result<TransferResult, BackendError> {
    let reader = ProgressReader::new(
        source_reader,
        total_bytes,
        progress_tx.clone(),
        control.pause_receiver(),
        control.cancel_token(),
    );
    let bytes_read = reader.byte_counter();

    let write_result = match dst_backend
        .write_from_reader(dst, Box::pin(reader), total_bytes, on_conflict)
        .await
    {
        Err(BackendError::Internal(error))
            if error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .is_some_and(|cause| cause.is::<RelayCanceled>()) =>
        {
            return transfer_canceled()
        }
        result => result?,
    };
    let destination_etag = write_result.etag;
    let destination = write_result.stable_id.map(|id| {
        let mut destination = dst.clone();
        destination.key.stable_id = id;
        destination
    });

    let bytes_read = bytes_read.load(Ordering::Relaxed);

    // Batched notifications may have skipped the final value, so send it on completion.
    if let Some(total) = total_bytes {
        let _ = progress_tx.send(ProgressInfo::single_file(total, Some(total), true));
    } else {
        let _ = progress_tx.send(ProgressInfo::single_file(bytes_read, None, true));
    }

    debug!("client relay copy completed: {} bytes", bytes_read);

    Ok(TransferResult {
        source_etag: None,
        removed_pinned_source: false,
        bytes_transferred: total_bytes.unwrap_or(bytes_read),
        destination,
        destination_etag,
    })
}

/// Reports a single-file transfer of `bytes` as complete.
pub fn finish_file(progress_tx: &watch::Sender<ProgressInfo>, bytes: u64) -> TransferResult {
    let _ = progress_tx.send(ProgressInfo::single_file(bytes, Some(bytes), true));
    TransferResult {
        source_etag: None,
        removed_pinned_source: false,
        bytes_transferred: bytes,
        destination: None,
        destination_etag: None,
    }
}

fn require_move_etag(source_etag: Option<&str>) -> Result<&str, BackendError> {
    source_etag
        .filter(|tag| is_strong_http_etag(tag))
        .ok_or(BackendError::Unsupported {
            operation: "move source without a strong ETag captured before copying",
        })
}

/// Only called after verification succeeded. Sources without conditional removal are rejected;
/// a verified destination does not prove that the source path still names the copied revision.
#[tracing::instrument(
    skip(src_backend, source_etag),
    fields(path_hash = %iris_core_domain::observability::path_hash(&src.display_path))
)]
pub async fn delete_source_after_verify(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    source_etag: Option<&str>,
) -> Result<(), BackendError> {
    debug!("removing source after successful verify");
    let capabilities = src_backend.capabilities();
    if capabilities.can_conditional_trash {
        let etag = require_move_etag(source_etag)?;
        src_backend.trash_if_match(src, etag).await?;
    } else {
        return Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal",
        });
    }
    Ok(())
}

/// Copy, verify, and remove only the captured revision. Unsupported sources are
/// refused before writing the destination.
pub async fn move_via_copy_with_verify_and_control(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    options: MoveCopyOptions<'_>,
) -> Result<TransferResult, BackendError> {
    let caps = src_backend.capabilities();
    let pinned = options.uses_pin(caps.can_pin_move_source);
    if !(pinned || caps.can_etag && caps.can_conditional_trash) {
        return Err(BackendError::Unsupported {
            operation: "move source without conditional revision removal",
        });
    }
    if src.key == dst.key
        || (src.key.backend_id == dst.key.backend_id && src.display_path == dst.display_path)
    {
        return Err(BackendError::Unsupported {
            operation: "copy-delete move requires a distinct destination",
        });
    }
    if pinned
        && !matches!(
            options.on_conflict,
            ConflictResolution::Fail | ConflictResolution::Overwrite
        )
    {
        return Err(BackendError::Unsupported {
            operation: "move with an immutable source requires an exact destination",
        });
    }
    execute_copy_delete_move(src_backend, src, dst_backend, dst, progress_tx, options).await
}

#[tracing::instrument(
    skip(src_backend, dst_backend, progress_tx, options),
    fields(
        src_path_hash = %iris_core_domain::observability::path_hash(&src.display_path),
        dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path)
    )
)]
async fn execute_copy_delete_move(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    progress_tx: &watch::Sender<ProgressInfo>,
    options: MoveCopyOptions<'_>,
) -> Result<TransferResult, BackendError> {
    let caps = src_backend.capabilities();
    let use_pin = options.uses_pin(caps.can_pin_move_source);
    let MoveCopyOptions {
        #[cfg(windows)]
        retention,
        server_side,
        on_conflict,
        control,
        resumable,
        user_requested_strong_verify,
        high_risk_path,
        retry_policy,
    } = options;
    #[cfg(windows)]
    if retention.is_some() {
        if server_side {
            return Err(BackendError::Unsupported {
                operation: "retention requires a pinned local relay",
            });
        }
        iris_backends::localfs::move_pin::require_move_source_pin(src, &src.key.backend_id)?;
    }
    if server_side
        && !(caps.can_pin_move_source
            && caps.can_server_side_copy
            && src.key.backend_id == dst.key.backend_id)
    {
        return Err(BackendError::Unsupported {
            operation: "server-side move with an immutable source",
        });
    }
    let pinned = if use_pin {
        let capture = src_backend.pin_move_source(src);
        Some(if let Some(control) = control {
            let cancel_token = control.cancel_token();
            tokio::select! {
                biased;
                () = cancel_token.cancelled() => return transfer_canceled(),
                result = capture => result?,
            }
        } else {
            capture.await?
        })
    } else {
        None
    };
    #[cfg(windows)]
    let retention_cleanup = retention.clone().map(|config| (config, src.clone()));
    #[cfg(windows)]
    let retention_prepared = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The reservation lives outside the async block below: dropping it
    // releases the source pin (Source::drop), and the failure cleanup after
    // the block still needs that live pin to verify the sibling's parent.
    #[cfg(windows)]
    let mut reservation_holder: Option<crate::move_recovery::retention::Reservation> = None;
    let result: Result<TransferResult, BackendError> = async {
        let source = pinned.as_ref().unwrap_or(src);
        #[cfg(windows)]
        {
            reservation_holder = if let Some(config) = retention {
                let object = source.clone();
                let backend = src.key.backend_id.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        crate::move_recovery::retention::Reservation::prepare(
                            config, &object, &backend,
                        )
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .filter(|reservation| reservation.matches(src))
                    .ok_or(BackendError::Unsupported {
                        operation: "retention preflight",
                    })?,
                )
            } else {
                None
            };
            if reservation_holder.is_some() {
                retention_prepared.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(control) = control {
            control.check_cancelled()?;
        }
        let mut copy_result = if server_side {
            let size = src_backend.stat(source).await?.size.unwrap_or(0);
            if let Some(control) = control {
                crate::chunked::wait_for_resume_or_cancel(
                    control.pause_receiver(),
                    control.cancel_token(),
                )
                .await?;
            }
            // Pinned server-side copies may return the exact committed destination
            // revision; otherwise fall back to the ordinary copy path. Await the
            // copy so an issued request can settle before verification or cleanup.
            let pinned_destination = src_backend
                .copy_pinned_move(
                    source,
                    dst,
                    CopyOptions {
                        on_conflict: on_conflict.clone(),
                    },
                    control.map(|control| control as &dyn CopyControl),
                )
                .await?;
            let destination = if pinned_destination.is_some() {
                pinned_destination
            } else {
                // The adapter may stop at safe boundaries and return our cancellation error.
                src_backend
                    .copy_with_control(
                        source,
                        dst,
                        CopyOptions { on_conflict },
                        control.map(|control| control as &dyn CopyControl),
                    )
                    .await?;
                None
            };
            TransferResult {
                source_etag: None,
                removed_pinned_source: false,
                bytes_transferred: size,
                destination,
                destination_etag: None,
            }
        } else {
            relay_copy(
                src_backend,
                source,
                dst_backend,
                dst,
                progress_tx,
                CopyRelayOptions {
                    on_conflict,
                    control,
                    resumable,
                    retry_policy,
                },
                if pinned.is_some() {
                    RelayMode::PinnedMove
                } else {
                    RelayMode::Move
                },
            )
            .instrument(info_span!("transfer.copy_relay"))
            .await?
        };

        let verify_span = info_span!("transfer.verify");
        let verification = async {
            verify_copy(
                src_backend,
                source,
                dst_backend,
                copy_result.destination.as_ref().unwrap_or(dst),
                user_requested_strong_verify || pinned.is_some(),
                high_risk_path,
            )
            .await
        }
        .instrument(verify_span);
        let verdict = if let Some(control) = control {
            let cancel_token = control.cancel_token();
            tokio::select! {
                biased;
                () = cancel_token.cancelled() => return transfer_canceled(),
                verdict = verification => verdict?,
            }
        } else {
            verification.await?
        };
        if let Err(reason) = verdict {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                reason,
            ))));
        }

        // Cancellation can arrive in the same poll that completes verification. Keep both
        // copies unless deletion has already begun; never interrupt an issued delete.
        if let Some(control) = control {
            control.check_cancelled()?;
        }
        if let Some(source_pin) = pinned.as_ref() {
            // Same-backend destination currentness after exact verification: the
            // destination key must still resolve to the captured VersionId.
            // Fail-closed keeps the pinned source on supersession or ambiguity.
            src_backend
                .verify_pinned_move_destination_current(
                    source,
                    copy_result.destination.as_ref().unwrap_or(dst),
                )
                .await?;
            // Cancellation during the probe must still prevent deletion.
            if let Some(control) = control {
                control.check_cancelled()?;
            }
            copy_result.removed_pinned_source = true;
            #[cfg(windows)]
            if let Some(reservation) = reservation_holder.take() {
                // The blocking job owns both the reservation and verified pin even
                // if the transfer future is dropped while the journal is settling.
                let verified = source_pin.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || reservation.take(&verified)?.retain())
                        .await;
                return match outcome {
                    Ok(Ok(_)) => Ok(copy_result),
                    Ok(Err(crate::move_recovery::retention::Refused::Pin)) => {
                        Err(BackendError::Unsupported {
                            operation: "retention pin handoff",
                        })
                    }
                    _ => Err(BackendError::Internal(Box::new(std::io::Error::other(
                        "retention handoff uncertain; check move recovery",
                    )))),
                };
            }
            src_backend.delete_pinned_move_source(source_pin).await?;
        } else {
            delete_source_after_verify(src_backend, source, copy_result.source_etag.as_deref())
                .await?;
        }
        if server_side {
            let _ = progress_tx.send(ProgressInfo::single_file(
                copy_result.bytes_transferred,
                Some(copy_result.bytes_transferred),
                true,
            ));
        }
        Ok(copy_result)
    }
    .await;

    #[cfg(windows)]
    if result.is_err() && retention_prepared.load(std::sync::atomic::Ordering::Relaxed) {
        // Close the reservation's sibling handle first: cleanup opens the
        // sibling for disposition, which that handle's sharing refuses.
        // The pin itself stays live until the explicit release below.
        if let Some(reservation) = reservation_holder.as_mut() {
            reservation.release_sibling();
        }
        if let Some((config, object)) = &retention_cleanup {
            let config = config.clone();
            let object = object.clone();
            let _ = tokio::task::spawn_blocking(move || config.discard_if_empty(&object)).await;
        }
    }
    let release = if let Some(source_pin) = pinned.as_ref() {
        src_backend.release_move_source_pin(source_pin).await
    } else {
        Ok(())
    };
    match (result, release) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(release_error)) => Err(release_error),
        (Err(error), Err(release_error)) => {
            tracing::warn!(
                error = %error,
                release_error = %release_error,
                "move source pin release failed after a transfer error"
            );
            Err(error)
        }
    }
}

#[cfg(test)]
#[path = "executor/tests.rs"]
mod tests;
