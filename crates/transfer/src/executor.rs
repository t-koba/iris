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
        // On definite failure the relay itself discards the exact empty
        // sibling this attempt created, before releasing the source pin
        // (see execute_copy_delete_move).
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

    let bytes_read = progress_tx.borrow().bytes_completed;

    // Batched notifications may have skipped the final value, so send it on completion.
    if let Some(total) = total_bytes {
        let _ = progress_tx.send(ProgressInfo::single_file(total, Some(total), true));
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
mod tests {
    use super::*;
    use async_trait::async_trait;
    use iris_backends::localfs::adapter::LocalFsAdapter;
    use iris_core_domain::backend_adapter::{PinnedMoveChecksumEvidence, PinnedObjectChecksum};
    use iris_core_domain::types::capability::CapabilitySet;
    use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
    #[cfg(windows)]
    use iris_core_domain::types::list::{ListCursor, ListPage};
    use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
    use iris_core_domain::types::multipart::{MultipartPart, MultipartUploadSession};
    use iris_core_domain::types::object::{BackendId, ObjectContext, ObjectKey, StableId};
    use iris_core_domain::types::operation::{
        OperationKind, OperationTicket, TicketId, WriteOutcome,
    };
    use iris_core_domain::types::options::{DeleteMode, MoveOptions};
    use iris_core_domain::types::progress::ByteRange;
    use iris_core_domain::types::session::BackendSession;
    use std::io::Cursor;

    use iris_core_domain::types::transfer::{JobState, TaskId, TaskKind, TaskState};
    use iris_jobstore::repository::{
        PersistedChunkState, PersistedJob, PersistedMultipartUpload, PersistedTask,
    };
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::fs;
    use tokio::io::AsyncReadExt;

    struct StalledReader {
        first_poll: Option<Arc<tokio::sync::Notify>>,
    }

    impl AsyncRead for StalledReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(first_poll) = self.first_poll.take() {
                first_poll.notify_one();
            }
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn progress_reader_cancel_wakes_stalled_read() {
        let control = TransferControl::new();
        let first_poll = Arc::new(tokio::sync::Notify::new());
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let mut reader = ProgressReader::new(
            Box::pin(StalledReader {
                first_poll: Some(first_poll.clone()),
            }),
            None,
            tx,
            control.pause_receiver(),
            control.cancel_token(),
        );
        let task = tokio::spawn(async move { reader.read(&mut [0; 1]).await });
        tokio::time::timeout(Duration::from_secs(2), first_poll.notified())
            .await
            .expect("source should be polled");
        control.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancellation should wake stalled read")
            .expect("read task should not panic")
            .expect_err("canceled read should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.get_ref().unwrap().is::<RelayCanceled>());
    }

    #[tokio::test]
    async fn progress_reader_cancel_wakes_paused_read() {
        let control = TransferControl::new();
        control.pause_tx.send_replace(true);
        let first_poll = Arc::new(tokio::sync::Notify::new());
        let polled = first_poll.clone();
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let mut reader = ProgressReader::new(
            Box::pin(StalledReader { first_poll: None }),
            None,
            tx,
            control.pause_receiver(),
            control.cancel_token(),
        );
        let task = tokio::spawn(async move {
            let mut buf = [0; 1];
            let read = reader.read(&mut buf);
            tokio::pin!(read);
            futures_util::future::poll_fn(|cx| {
                let result = read.as_mut().poll(cx);
                // The paused reader never polls its source. Signal only after the
                // read itself has registered its waits, using the task's real waker.
                polled.notify_one();
                result
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), first_poll.notified())
            .await
            .expect("paused read should be polled");
        control.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancellation should wake paused read")
            .expect("read task should not panic")
            .expect_err("canceled read should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.get_ref().unwrap().is::<RelayCanceled>());
        assert!(
            *control.pause_tx.borrow(),
            "cancellation must not resume the reader"
        );
    }

    fn make_ref(backend_id: &str, display_path: &str) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId(backend_id.to_string()),
                stable_id: StableId("test".to_string()),
            },
            parent_stable_id: None,
            display_path: display_path.to_string(),
        }
    }

    #[tokio::test]
    async fn client_relay_copy_writes_destination_content() {
        let src_root = tempdir().expect("create src tempdir");
        let dst_root = tempdir().expect("create dst tempdir");

        let src_file = src_root.path().join("from.txt");
        fs::write(&src_file, b"relay-copy-regression")
            .await
            .expect("write source file");

        let src_backend = LocalFsAdapter::new(
            src_root.path().to_path_buf(),
            BackendId("local-src".to_string()),
        );
        let dst_backend = LocalFsAdapter::new(
            dst_root.path().to_path_buf(),
            BackendId("local-dst".to_string()),
        );

        let src_ref = make_ref("local-src", "from.txt");
        let dst_ref = make_ref("local-dst", "to.txt");

        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let result = client_relay_copy(
            &src_backend,
            &src_ref,
            &dst_backend,
            &dst_ref,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("relay copy should succeed");

        assert_eq!(result.bytes_transferred, 21);

        let copied = fs::read(dst_root.path().join("to.txt"))
            .await
            .expect("read copied file");
        assert_eq!(copied, b"relay-copy-regression");
    }

    #[tokio::test]
    async fn conditional_headerless_relay_uses_validated_size_and_rejects_mismatches() {
        async fn transfer(
            body: &[u8],
            advertised: u64,
            etag_override: Option<&str>,
        ) -> (
            MockBackend,
            MockBackend,
            Result<TransferResult, BackendError>,
        ) {
            let mut source = MockBackend::new("webdav-source", false);
            source.range_read_supported = false;
            source.read_without_content_length = true;
            source.metadata_size_override = Some(advertised);
            source.metadata_etag_override = etag_override.map(str::to_owned);
            source.put("photo.bin", body);
            let mut destination = MockBackend::new("google-drive-destination", false);
            destination.require_content_length = true;
            let source_ref = make_ref("webdav-source", "photo.bin");
            let destination_ref = make_ref("google-drive-destination", "photo.bin");
            let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = client_relay_copy(
                &source,
                &source_ref,
                &destination,
                &destination_ref,
                &progress,
                CopyRelayOptions::default(),
            )
            .await;
            (source, destination, result)
        }

        let (source, destination, result) = transfer(b"exact!", 6, None).await;
        assert_eq!(result.unwrap().bytes_transferred, 6);
        assert_eq!(
            destination.get("photo.bin").as_deref(),
            Some(b"exact!".as_slice())
        );
        assert_eq!(
            source.conditional_reads.lock().unwrap().as_slice(),
            ["\"etag-6\""]
        );
        assert_eq!(
            destination.write_lengths.lock().unwrap().as_slice(),
            [Some(6)]
        );

        let (source, destination, result) = transfer(b"empty!", 6, Some("\"\"")).await;
        assert_eq!(result.unwrap().bytes_transferred, 6);
        assert_eq!(
            destination.get("photo.bin").as_deref(),
            Some(b"empty!".as_slice())
        );
        assert_eq!(
            source.conditional_reads.lock().unwrap().as_slice(),
            ["\"\""]
        );
        assert_eq!(
            destination.write_lengths.lock().unwrap().as_slice(),
            [Some(6)]
        );

        for body in [b"short".as_slice(), b"too-long".as_slice()] {
            let (source, destination, result) = transfer(body, 6, None).await;
            assert!(
                result.is_err(),
                "body length mismatch must reject the upload"
            );
            assert_eq!(source.conditional_reads.lock().unwrap().len(), 1);
            assert!(destination.get("photo.bin").is_none());
            assert_eq!(destination.stream_write_count(), 0);
        }
    }

    #[tokio::test]
    async fn headerless_relay_does_not_guess_size_without_a_strong_etag() {
        let mut source = MockBackend::new("webdav-source", false);
        source.range_read_supported = false;
        source.read_without_content_length = true;
        source.metadata_has_size = false;
        source.metadata_has_etag = false;
        source.put("photo.bin", b"unknown");
        let mut destination = MockBackend::new("google-drive-destination", false);
        destination.require_content_length = true;
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = client_relay_copy(
            &source,
            &make_ref("webdav-source", "photo.bin"),
            &destination,
            &make_ref("google-drive-destination", "photo.bin"),
            &progress,
            CopyRelayOptions::default(),
        )
        .await;
        assert!(result.is_err());
        assert!(source.conditional_reads.lock().unwrap().is_empty());
        assert_eq!(destination.write_lengths.lock().unwrap().as_slice(), [None]);
        assert!(destination.get("photo.bin").is_none());
    }

    #[tokio::test]
    async fn headerless_relay_does_not_reuse_size_from_a_weak_etag() {
        let mut source = MockBackend::new("webdav-source", false);
        source.range_read_supported = false;
        source.read_without_content_length = true;
        source.metadata_etag_override = Some("W/\"weak\"".into());
        source.put("photo.bin", b"unknown");
        let mut destination = MockBackend::new("google-drive-destination", false);
        destination.require_content_length = true;
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = client_relay_copy(
            &source,
            &make_ref("webdav-source", "photo.bin"),
            &destination,
            &make_ref("google-drive-destination", "photo.bin"),
            &progress,
            CopyRelayOptions::default(),
        )
        .await;
        assert!(result.is_err());
        assert!(source.conditional_reads.lock().unwrap().is_empty());
        assert_eq!(destination.write_lengths.lock().unwrap().as_slice(), [None]);
        assert_eq!(destination.stream_write_count(), 0);
    }

    #[tokio::test]
    async fn client_relay_copy_from_handle_writes_exact_bytes_and_preserves_mtime() {
        let root = tempdir().unwrap();
        let path = root.path().join("snapshot.bin");
        fs::write(&path, b"previous destination content")
            .await
            .unwrap();
        let dst_backend = LocalFsAdapter::new(root.path().to_path_buf(), BackendId("dst".into()));
        let dst = make_ref("dst", "snapshot.bin");
        let payload = b"snapshot\0bytes".repeat(8192);
        let length = payload.len() as u64;
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = client_relay_copy_from_handle(
            ReadHandle {
                stream: Box::pin(Cursor::new(payload.clone())),
                content_length: Some(length),
                content_range: None,
            },
            Some(mtime),
            &dst_backend,
            &dst,
            &tx,
            ConflictResolution::Overwrite,
            None,
        )
        .await
        .unwrap();

        assert_eq!(fs::read(&path).await.unwrap(), payload);
        assert_eq!(file_mtime(&path), mtime);
        assert_eq!(result.bytes_transferred, length);
        let progress = rx.borrow();
        assert_eq!(progress.bytes_total, Some(length));
        assert_eq!(progress.bytes_completed, length);
        assert_eq!(progress.files_completed, 1);
    }

    #[tokio::test]
    async fn client_relay_copy_from_handle_rejects_range_and_unknown_length() {
        let dst_backend = MockBackend::new("dst", false);
        let dst = make_ref("dst", "snapshot.bin");
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        for (content_length, content_range) in [
            (
                Some(3),
                Some(ByteRange {
                    offset: 0,
                    length: Some(3),
                }),
            ),
            (None, None),
        ] {
            let error = client_relay_copy_from_handle(
                ReadHandle {
                    stream: Box::pin(Cursor::new(b"abc")),
                    content_length,
                    content_range,
                },
                None,
                &dst_backend,
                &dst,
                &tx,
                ConflictResolution::Fail,
                None,
            )
            .await
            .unwrap_err();

            assert!(matches!(error, BackendError::Internal(error)
                if error.downcast_ref::<std::io::Error>().unwrap().kind() == std::io::ErrorKind::InvalidInput));
        }
        assert_eq!(dst_backend.stream_write_count(), 0);
        assert_eq!(rx.borrow().files_completed, 0);
    }

    #[tokio::test]
    async fn local_range_relay_cleans_partial_staging_without_touching_final() {
        for outcome in ["read failure", "write failure", "cancel", "concurrent"] {
            let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
            let root = tempdir().unwrap();
            let final_path = root.path().join("final");
            let original = vec![0xa5; total_len as usize + 37];
            if outcome != "concurrent" {
                std::fs::write(&final_path, &original).unwrap();
            }
            let control = TransferControl::new();
            let mut source = MockBackend::new("remote-source", false);
            source.put("source", &vec![7; total_len as usize]);
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let cancel = control.cancel_token();
            let progress = tx.clone();
            let path = final_path.clone();
            let competing = original.clone();
            source.on_second_range = Some(Box::new(move || {
                // One worker makes the hook deterministic: the first range is staged
                // before the second source read, without sleeps or scheduling races.
                assert_eq!(
                    progress.borrow().bytes_completed,
                    crate::chunked::CHUNKED_RANGE_CHUNK_BYTES
                );
                if outcome != "concurrent" {
                    assert_eq!(std::fs::read(&path).unwrap(), competing);
                }
                match outcome {
                    "read failure" => {
                        return Err(BackendError::Unsupported {
                            operation: "injected read failure",
                        })
                    }
                    "write failure" => {
                        let stage_dir = std::fs::read_dir(path.parent().unwrap())
                            .unwrap()
                            .map(|entry| entry.unwrap().path())
                            .find(|entry| entry.is_dir())
                            .expect("owned range staging directory");
                        // The next range must fail opening the existing stage, not
                        // create a new one or fall back to writing the public file.
                        let stage = std::fs::read_dir(stage_dir)
                            .unwrap()
                            .next()
                            .unwrap()
                            .unwrap();
                        std::fs::remove_file(stage.path()).unwrap();
                    }
                    "cancel" => cancel.cancel(),
                    _ => {
                        use std::io::Write;
                        let mut creator = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)
                            .unwrap();
                        creator.write_all(&competing).unwrap();
                    }
                }
                Ok(())
            }));
            let destination =
                LocalFsAdapter::new(root.path().into(), BackendId("local-dst".into()));
            let dst = make_ref("local-dst", "final");
            let result = copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
                src_backend: &source,
                src: make_ref("remote-source", "source"),
                dst_backend: &destination,
                dst: &dst,
                on_conflict: if outcome == "concurrent" {
                    ConflictResolution::Fail
                } else {
                    ConflictResolution::Overwrite
                },
                total_len,
                source_identity: None,
                requested_in_flight: 1,
                recorder: None,
                progress_tx: &tx,
                pause_rx: control.pause_receiver(),
                cancel_token: control.cancel_token(),
                retry_policy: RetryPolicy::default(),
            })
            .await;
            match outcome {
                "read failure" => assert!(matches!(
                    result,
                    Err(BackendError::Unsupported {
                        operation: "injected read failure"
                    })
                )),
                "write failure" => assert!(
                    matches!(
                        result,
                        Err(BackendError::Internal(ref error))
                            if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    ),
                    "{result:?}"
                ),
                "concurrent" => assert!(matches!(result, Err(BackendError::Conflict { .. }))),
                _ => assert!(result.is_err()),
            }
            assert_eq!(std::fs::read(final_path).unwrap(), original, "{outcome}");
            assert_eq!(
                std::fs::read_dir(root.path()).unwrap().count(),
                1,
                "{outcome}"
            );
            assert_eq!(tx.borrow().files_completed, 0);
        }
    }

    #[tokio::test]
    async fn chunked_remote_to_local_overwrite_replaces_existing_file() {
        let root = tempdir().unwrap();
        let store_dir = tempdir().unwrap();
        let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
        let final_path = root.path().join("final");
        fs::write(&final_path, vec![0xa5; total_len as usize + 37])
            .await
            .unwrap();
        let source = MockBackend::new("remote-source", false);
        let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
        source.put("source", &payload);
        let destination = LocalFsAdapter::new(root.path().into(), BackendId("local-dst".into()));
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let resumable = ResumableTransferContext {
            job_store: Arc::new(JobStore::open(&store_dir.path().join("jobs.sqlite3")).unwrap()),
            job_id: JobId(1),
            entry_index: 0,
        };
        let result = client_relay_copy(
            &source,
            &make_ref("remote-source", "source"),
            &destination,
            &make_ref("local-dst", "final"),
            &tx,
            CopyRelayOptions {
                on_conflict: ConflictResolution::Overwrite,
                resumable: Some(&resumable),
                ..CopyRelayOptions::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(result.bytes_transferred, total_len);
        assert_eq!(rx.borrow().files_completed, 1);
        let reads = source.read_ranges();
        assert!(reads.len() > 1 && reads.iter().all(Option::is_some));
        assert_eq!(fs::read(final_path).await.unwrap(), payload);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    fn volatile_context() -> ResumableTransferContext {
        ResumableTransferContext {
            job_store: Arc::new(JobStore::open_in_memory().unwrap()),
            job_id: JobId(1),
            entry_index: 0,
        }
    }

    #[tokio::test]
    async fn volatile_relay_streams_without_journaled_multipart() {
        let source = MockBackend::new("source", false);
        let payload = vec![42; CHUNKED_RANGE_MIN_BYTES as usize];
        source.put("file", &payload);
        let mut destination = MockBackend::new("s3-multipart:dst", false);
        destination.range_write_supported = false;
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        client_relay_copy(
            &source,
            &make_ref("source", "file"),
            &destination,
            &make_ref("s3-multipart:dst", "copy"),
            &tx,
            CopyRelayOptions {
                resumable: Some(&volatile_context()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(destination.created_multipart_uploads(), 0);
        assert_eq!(destination.stream_write_count(), 1);
        assert_eq!(destination.get("copy").unwrap(), payload);
    }

    #[tokio::test]
    async fn local_relay_conflicts_and_installs_across_range_threshold() {
        for total_len in [
            CHUNKED_RANGE_MIN_BYTES - 1,
            CHUNKED_RANGE_MIN_BYTES,
            CHUNKED_RANGE_MIN_BYTES + 1,
        ] {
            let src_root = tempdir().unwrap();
            let dst_root = tempdir().unwrap();
            let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
            std::fs::write(src_root.path().join("source"), &payload).unwrap();
            let source = LocalFsAdapter::new(src_root.path().into(), BackendId("local-src".into()));
            let destination =
                LocalFsAdapter::new(dst_root.path().into(), BackendId("local-dst".into()));
            let src = make_ref("local-src", "source");
            let dst = make_ref("local-dst", "final");
            let final_path = dst_root.path().join("final");
            // A larger, different existing file detects truncation as well as range overwrites.
            let original = vec![0xa5; total_len as usize + 37];
            std::fs::write(&final_path, &original).unwrap();
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let context = volatile_context();
            let options = CopyRelayOptions {
                resumable: (total_len == CHUNKED_RANGE_MIN_BYTES).then_some(&context),
                ..CopyRelayOptions::default()
            };
            let result =
                client_relay_copy(&source, &src, &destination, &dst, &tx, options.clone()).await;
            assert!(
                matches!(result, Err(BackendError::Conflict { .. })),
                "{result:?}"
            );
            assert_eq!(std::fs::read(&final_path).unwrap(), original);
            assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
            std::fs::remove_file(&final_path).unwrap();
            let result = client_relay_copy(&source, &src, &destination, &dst, &tx, options)
                .await
                .unwrap();
            assert_eq!(result.bytes_transferred, total_len);
            assert_eq!(std::fs::read(&final_path).unwrap(), payload);
            assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
        }
    }

    fn set_file_mtime(path: &std::path::Path, mtime: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for times")
            .set_modified(mtime)
            .expect("set mtime");
    }

    fn file_mtime(path: &std::path::Path) -> std::time::SystemTime {
        std::fs::metadata(path)
            .expect("metadata")
            .modified()
            .expect("mtime")
    }

    #[tokio::test]
    async fn client_relay_copy_gives_new_destination_the_source_mtime() {
        let src_root = tempdir().expect("create src tempdir");
        let dst_root = tempdir().expect("create dst tempdir");
        let src_file = src_root.path().join("photo.jpg");
        fs::write(&src_file, b"jpeg bytes")
            .await
            .expect("write source");
        let source_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        set_file_mtime(&src_file, source_mtime);

        let src_backend =
            LocalFsAdapter::new(src_root.path().to_path_buf(), BackendId("local-src".into()));
        let dst_backend =
            LocalFsAdapter::new(dst_root.path().to_path_buf(), BackendId("local-dst".into()));
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        client_relay_copy(
            &src_backend,
            &make_ref("local-src", "photo.jpg"),
            &dst_backend,
            &make_ref("local-dst", "photo.jpg"),
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("relay copy");

        assert_eq!(file_mtime(&dst_root.path().join("photo.jpg")), source_mtime);
        assert_eq!(
            file_mtime(&src_file),
            source_mtime,
            "source is never touched"
        );
    }

    #[tokio::test]
    async fn cross_filesystem_copy_verification_does_not_license_unconditional_source_delete() {
        // The source may be updated immediately after verification; localfs has no atomic
        // conditional-removal primitive, so retain the current source instead of deleting it.
        let src_root = tempdir().expect("create src tempdir");
        let dst_root = tempdir().expect("create dst tempdir");
        let src_file = src_root.path().join("clip.mov");
        fs::write(&src_file, vec![7u8; 4096])
            .await
            .expect("write source");
        let source_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_400_000_000);
        set_file_mtime(&src_file, source_mtime);

        let src_backend =
            LocalFsAdapter::new(src_root.path().to_path_buf(), BackendId("local-src".into()));
        let dst_backend =
            LocalFsAdapter::new(dst_root.path().to_path_buf(), BackendId("local-dst".into()));
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let src = make_ref("local-src", "clip.mov");
        let dst = make_ref("local-dst", "clip.mov");
        let copied = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("cross-filesystem copy remains available");
        assert!(
            verify_copy(&src_backend, &src, &dst_backend, &dst, true, true)
                .await
                .unwrap()
                .is_ok()
        );

        let concurrent_update = vec![8u8; 4096];
        fs::write(&src_file, &concurrent_update)
            .await
            .expect("simulate source update after destination verification");
        let result =
            delete_source_after_verify(&src_backend, &src, copied.source_etag.as_deref()).await;
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));

        let dst_file = dst_root.path().join("clip.mov");
        assert_eq!(
            fs::read(&dst_file).await.expect("read dst"),
            vec![7u8; 4096]
        );
        assert_eq!(file_mtime(&dst_file), source_mtime);
        assert_eq!(
            fs::read(&src_file).await.expect("read updated source"),
            concurrent_update
        );
    }

    #[tokio::test]
    async fn pause_requested_before_any_transfer_subscribes_still_applies() {
        let control = TransferControl::new();
        control.pause();

        assert!(*control.pause_receiver().borrow());
        control.resume();
        assert!(!*control.pause_receiver().borrow());
    }

    type MockMultipartUploads = Arc<Mutex<HashMap<String, (String, HashMap<i32, Vec<u8>>)>>>;

    struct VerificationReadGate {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        cancel_on_finish: Option<TransferControl>,
    }

    const STREAM_PROBE_CHUNK_BYTES: usize = 64 * 1024;

    struct StreamWriteGate {
        source_bytes_read: Arc<AtomicU64>,
        source_bytes_at_first_write: AtomicU64,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl StreamWriteGate {
        fn new(source_bytes_read: Arc<AtomicU64>) -> Self {
            Self {
                source_bytes_read,
                source_bytes_at_first_write: AtomicU64::new(0),
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            }
        }
    }

    struct GeneratedReader {
        position: u64,
        end: u64,
        bytes_read: Arc<AtomicU64>,
    }

    impl AsyncRead for GeneratedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let count = (this.end.saturating_sub(this.position) as usize)
                .min(buf.remaining())
                .min(STREAM_PROBE_CHUNK_BYTES);
            if count == 0 {
                return Poll::Ready(Ok(()));
            }
            let start = this.position;
            for (index, byte) in buf.initialize_unfilled_to(count).iter_mut().enumerate() {
                *byte = ((start + index as u64) % 251) as u8;
            }
            buf.advance(count);
            this.position += count as u64;
            this.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    struct PinnedBytesGuard {
        bytes: Vec<u8>,
        drops: Arc<AtomicU32>,
    }

    impl Drop for PinnedBytesGuard {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn pinned_bytes(object: &ObjectRef) -> Option<&Vec<u8>> {
        let context = object.context.as_ref()?;
        if let Some(bytes) = context.downcast_ref::<Vec<u8>>() {
            return Some(bytes);
        }
        context
            .downcast_ref::<PinnedBytesGuard>()
            .map(|guard| &guard.bytes)
    }

    struct MockBackend {
        backend_id: String,
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        deleted: Arc<Mutex<Vec<String>>>,
        read_ranges: Arc<Mutex<Vec<Option<ByteRange>>>>,
        conditional_reads: Arc<Mutex<Vec<String>>>,
        write_lengths: Arc<Mutex<Vec<Option<u64>>>>,
        on_second_range: Option<Box<dyn Fn() -> Result<(), BackendError> + Send + Sync>>,
        on_third_range: Option<Box<dyn Fn() -> Result<(), BackendError> + Send + Sync>>,
        stream_writes: Arc<Mutex<u32>>,
        range_writes: Arc<AtomicU32>,
        read_failures_remaining: Arc<AtomicU32>,
        short_reads_remaining: Arc<AtomicU32>,
        range_write_failures_remaining: Arc<AtomicU32>,
        range_write_supported: bool,
        range_read_supported: bool,
        read_without_content_length: bool,
        metadata_size_override: Option<u64>,
        metadata_has_size: bool,
        metadata_has_etag: bool,
        metadata_etag_override: Option<String>,
        can_etag: bool,
        conditional_trash_etag: Option<Mutex<Option<String>>>,
        versioned: bool,
        cancel_during_server_copy: Option<TransferControl>,
        cancel_during_destination_currentness: Option<TransferControl>,
        removed_revision: Mutex<Option<Vec<u8>>>,
        pin_release_calls: AtomicU32,
        pin_drop_counter: Option<Arc<AtomicU32>>,
        require_content_length: bool,
        generated_source: Option<(String, u64)>,
        source_bytes_read: Arc<AtomicU64>,
        stream_write_gate: Option<Arc<StreamWriteGate>>,
        expect_overwrite: bool,
        multipart_uploads: MockMultipartUploads,
        multipart_next_id: Arc<AtomicU32>,
        multipart_successes_remaining: Arc<AtomicU32>,
        multipart_competing_data: Option<Vec<u8>>,
        multipart_abort_calls: Arc<AtomicU32>,
        multipart_abort_failures_remaining: Arc<AtomicU32>,
        multipart_list_failures_remaining: Arc<AtomicU32>,
        multipart_list_calls: AtomicU32,
        multipart_list_gate_at: Option<(u32, Arc<VerificationReadGate>)>,
        multipart_complete_failures_remaining: Arc<AtomicU32>,
        multipart_interrupt_after_abort: Arc<AtomicU32>,
        multipart_interrupt_after_completion: bool,
        multipart_interrupted: tokio::sync::Notify,
        corrupt_writes: bool,
        verification_read_gate: Option<Arc<VerificationReadGate>>,
        pinned_proof: Mutex<Option<PinnedMoveChecksumEvidence>>,
        pinned_proof_error: AtomicU32,
        copy_pinned_calls: AtomicU32,
        copy_calls: AtomicU32,
        hook_unhandled: AtomicU32,
        checksum_calls: AtomicU32,
        destination_current_calls: AtomicU32,
        stale_destination: AtomicU32,
    }

    impl MockBackend {
        fn new(backend_id: &str, corrupt_writes: bool) -> Self {
            Self {
                backend_id: backend_id.to_string(),
                files: Arc::new(Mutex::new(HashMap::new())),
                deleted: Arc::new(Mutex::new(Vec::new())),
                read_ranges: Arc::new(Mutex::new(Vec::new())),
                conditional_reads: Arc::new(Mutex::new(Vec::new())),
                write_lengths: Arc::new(Mutex::new(Vec::new())),
                on_second_range: None,
                on_third_range: None,
                stream_writes: Arc::new(Mutex::new(0)),
                range_writes: Arc::new(AtomicU32::new(0)),
                read_failures_remaining: Arc::new(AtomicU32::new(0)),
                short_reads_remaining: Arc::new(AtomicU32::new(0)),
                range_write_failures_remaining: Arc::new(AtomicU32::new(0)),
                range_write_supported: true,
                range_read_supported: true,
                read_without_content_length: false,
                metadata_size_override: None,
                metadata_has_size: true,
                metadata_has_etag: true,
                metadata_etag_override: None,
                can_etag: true,
                conditional_trash_etag: None,
                versioned: false,
                cancel_during_server_copy: None,
                cancel_during_destination_currentness: None,
                removed_revision: Mutex::new(None),
                pin_release_calls: AtomicU32::new(0),
                pin_drop_counter: None,
                require_content_length: false,
                generated_source: None,
                source_bytes_read: Arc::new(AtomicU64::new(0)),
                stream_write_gate: None,
                expect_overwrite: false,
                multipart_uploads: Arc::new(Mutex::new(HashMap::new())),
                multipart_next_id: Arc::new(AtomicU32::new(1)),
                multipart_successes_remaining: Arc::new(AtomicU32::new(u32::MAX)),
                multipart_competing_data: None,
                multipart_abort_calls: Arc::new(AtomicU32::new(0)),
                multipart_abort_failures_remaining: Arc::new(AtomicU32::new(0)),
                multipart_list_failures_remaining: Arc::new(AtomicU32::new(0)),
                multipart_list_calls: AtomicU32::new(0),
                multipart_list_gate_at: None,
                multipart_complete_failures_remaining: Arc::new(AtomicU32::new(0)),
                multipart_interrupt_after_abort: Arc::new(AtomicU32::new(0)),
                multipart_interrupt_after_completion: false,
                multipart_interrupted: tokio::sync::Notify::new(),
                corrupt_writes,
                verification_read_gate: None,
                pinned_proof: Mutex::new(None),
                pinned_proof_error: AtomicU32::new(0),
                copy_pinned_calls: AtomicU32::new(0),
                copy_calls: AtomicU32::new(0),
                hook_unhandled: AtomicU32::new(0),
                checksum_calls: AtomicU32::new(0),
                destination_current_calls: AtomicU32::new(0),
                stale_destination: AtomicU32::new(0),
            }
        }

        fn put(&self, path: &str, bytes: &[u8]) {
            self.files
                .lock()
                .expect("files lock")
                .insert(path.to_string(), bytes.to_vec());
        }

        fn generate_source(&mut self, path: &str, len: u64) {
            self.generated_source = Some((path.to_string(), len));
        }

        fn get(&self, path: &str) -> Option<Vec<u8>> {
            self.files.lock().expect("files lock").get(path).cloned()
        }

        fn deleted_paths(&self) -> Vec<String> {
            self.deleted.lock().expect("deleted lock").clone()
        }

        fn read_ranges(&self) -> Vec<Option<ByteRange>> {
            self.read_ranges.lock().expect("read_ranges lock").clone()
        }

        fn stream_write_count(&self) -> u32 {
            *self.stream_writes.lock().expect("stream_writes lock")
        }

        fn fail_next_reads(&self, count: u32) {
            self.read_failures_remaining.store(count, Ordering::Relaxed);
        }

        fn fail_next_range_writes(&self, count: u32) {
            self.range_write_failures_remaining
                .store(count, Ordering::Relaxed);
        }

        fn short_next_reads(&self, count: u32) {
            self.short_reads_remaining.store(count, Ordering::Relaxed);
        }

        fn range_write_count(&self) -> u32 {
            self.range_writes.load(Ordering::Relaxed)
        }

        fn fail_multipart_after_successes(&self, count: u32) {
            self.multipart_successes_remaining
                .store(count, Ordering::Relaxed);
        }

        fn fail_next_aborts(&self, count: u32) {
            self.multipart_abort_failures_remaining
                .store(count, Ordering::Relaxed);
        }

        fn fail_next_lists(&self, count: u32) {
            self.multipart_list_failures_remaining
                .store(count, Ordering::Relaxed);
        }

        fn fail_next_completes(&self, count: u32) {
            self.multipart_complete_failures_remaining
                .store(count, Ordering::Relaxed);
        }

        fn abort_call_count(&self) -> u32 {
            self.multipart_abort_calls.load(Ordering::Relaxed)
        }

        fn created_multipart_uploads(&self) -> u32 {
            self.multipart_next_id.load(Ordering::Relaxed) - 1
        }
    }

    struct MockRangeWrite<'a> {
        backend: &'a MockBackend,
        staging: ObjectRef,
        dst: ObjectRef,
        final_size: u64,
    }

    impl Drop for MockRangeWrite<'_> {
        fn drop(&mut self) {
            self.backend
                .files
                .lock()
                .unwrap()
                .remove(&self.staging.display_path);
        }
    }

    #[async_trait]
    impl iris_core_domain::backend_adapter::RangeWriteSession for MockRangeWrite<'_> {
        async fn write_range(
            &self,
            mut reader: Pin<Box<dyn AsyncRead + Send>>,
            range: ByteRange,
        ) -> Result<(), BackendError> {
            self.backend.range_writes.fetch_add(1, Ordering::Relaxed);
            if consume_failure(&self.backend.range_write_failures_remaining) {
                return Err(injected_network_error("range write"));
            }
            let mut bytes = Vec::new();
            reader
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            if self.backend.corrupt_writes {
                bytes.truncate(1);
            }
            let expected = range.length.unwrap_or(self.final_size - range.offset);
            if bytes.len() as u64 != expected {
                return Err(BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short mock range write",
                ))));
            }
            let mut files = self.backend.files.lock().unwrap();
            let file = files
                .entry(self.staging.display_path.clone())
                .or_insert_with(|| vec![0; self.final_size as usize]);
            let start = range.offset as usize;
            file[start..start + bytes.len()].copy_from_slice(&bytes);
            Ok(())
        }

        async fn complete(self: Box<Self>) -> Result<(), BackendError> {
            let mut files = self.backend.files.lock().unwrap();
            if files.contains_key(&self.dst.display_path) {
                return Err(BackendError::Conflict {
                    object: Box::new(self.dst.clone()),
                });
            }
            let data = files.remove(&self.staging.display_path).expect("staging");
            files.insert(self.dst.display_path.clone(), data);
            Ok(())
        }
    }

    #[async_trait]
    impl BackendAdapter for MockBackend {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            Ok(BackendSession {
                backend_id: BackendId(self.backend_id.clone()),
                display_name: self.backend_id.clone(),
            })
        }

        async fn list_names(
            &self,
            _dir: &ObjectRef,
            _cursor: Option<iris_core_domain::types::list::ListCursor>,
        ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
            Err(BackendError::Unsupported { operation: "list" })
        }

        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            self.get_metadata(object, MetadataLevel::L1).await
        }

        async fn read(
            &self,
            object: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            if let Some(gate) = &self.verification_read_gate {
                gate.started.notify_one();
                gate.release.notified().await;
                if let Some(control) = &gate.cancel_on_finish {
                    control.cancel();
                }
            }
            self.read_ranges
                .lock()
                .expect("read_ranges lock")
                .push(range.clone());
            if range
                .as_ref()
                .is_some_and(|range| range.offset == crate::chunked::CHUNKED_RANGE_CHUNK_BYTES)
            {
                if let Some(hook) = &self.on_second_range {
                    hook()?;
                }
            }
            if range
                .as_ref()
                .is_some_and(|range| range.offset == crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2)
            {
                if let Some(hook) = &self.on_third_range {
                    hook()?;
                }
            }
            if consume_failure(&self.read_failures_remaining) {
                return Err(injected_network_error("range read"));
            }
            if let Some((_, total_len)) = self
                .generated_source
                .as_ref()
                .filter(|(path, _)| path == &object.display_path)
            {
                let start = range
                    .as_ref()
                    .map_or(0, |range| range.offset)
                    .min(*total_len);
                let end = range
                    .as_ref()
                    .and_then(|range| range.length)
                    .map_or(*total_len, |length| {
                        start.saturating_add(length).min(*total_len)
                    })
                    .max(start);
                return Ok(ReadHandle {
                    stream: Box::pin(GeneratedReader {
                        position: start,
                        end,
                        bytes_read: Arc::clone(&self.source_bytes_read),
                    }),
                    content_length: Some(end - start),
                    content_range: range,
                });
            }
            let data = pinned_bytes(object)
                .cloned()
                .or_else(|| self.get(&object.display_path))
                .unwrap_or_default();
            let mut payload = match &range {
                Some(range) => {
                    let start = usize::try_from(range.offset)
                        .unwrap_or(data.len())
                        .min(data.len());
                    let end = match range.length {
                        Some(length) => start
                            .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
                            .min(data.len()),
                        None => data.len(),
                    };
                    data[start..end].to_vec()
                }
                None => data,
            };
            let mut len = payload.len() as u64;
            if consume_failure(&self.short_reads_remaining) {
                payload.truncate(payload.len() / 2);
                // Whole-stream failures retain the advertised original length. Keep the existing
                // range-read fixture semantics for chunk retry tests.
                if range.is_some() {
                    len = payload.len() as u64;
                }
            }
            Ok(ReadHandle {
                stream: Box::pin(Cursor::new(payload)),
                content_length: (!self.read_without_content_length || range.is_some())
                    .then_some(len),
                content_range: range,
            })
        }

        async fn read_with_etag(
            &self,
            object: &ObjectRef,
            etag: &str,
        ) -> Result<ReadHandle, BackendError> {
            let metadata = self.get_metadata(object, MetadataLevel::L1).await?;
            if metadata.etag.as_deref() != Some(etag) {
                return Err(BackendError::Conflict {
                    object: Box::new(object.clone()),
                });
            }
            self.conditional_reads
                .lock()
                .expect("conditional_reads lock")
                .push(etag.to_owned());
            let mut handle = self.read(object, None).await?;
            handle.content_length = None;
            Ok(handle)
        }

        async fn write_object(
            &self,
            dst: &ObjectRef,
            data: Vec<u8>,
            _on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            let bytes = if self.corrupt_writes {
                data.into_iter().take(1).collect()
            } else {
                data
            };
            self.files
                .lock()
                .expect("files lock")
                .insert(dst.display_path.clone(), bytes);
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn write_from_reader(
            &self,
            dst: &ObjectRef,
            mut reader: Pin<Box<dyn AsyncRead + Send>>,
            content_length: Option<u64>,
            on_conflict: ConflictResolution,
        ) -> Result<WriteOutcome, BackendError> {
            self.write_lengths
                .lock()
                .expect("write_lengths lock")
                .push(content_length);
            if self.require_content_length && content_length.is_none() {
                return Err(BackendError::Unsupported {
                    operation: "write requires content length",
                });
            }
            if self.expect_overwrite {
                assert!(matches!(on_conflict, ConflictResolution::Overwrite));
            }
            let mut data = Vec::new();
            if let Some(gate) = &self.stream_write_gate {
                let mut buffer = [0; STREAM_PROBE_CHUNK_BYTES];
                let mut first_read = true;
                loop {
                    let bytes_read = reader
                        .read(&mut buffer)
                        .await
                        .map_err(|e| BackendError::Internal(Box::new(e)))?;
                    if bytes_read == 0 {
                        break;
                    }
                    data.extend_from_slice(&buffer[..bytes_read]);
                    if first_read {
                        gate.source_bytes_at_first_write.store(
                            gate.source_bytes_read.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        gate.started.notify_one();
                        gate.release.notified().await;
                        first_read = false;
                    }
                }
            } else {
                reader
                    .read_to_end(&mut data)
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
            }
            let bytes = if self.corrupt_writes {
                data.into_iter().take(1).collect()
            } else {
                data
            };
            self.files
                .lock()
                .expect("files lock")
                .insert(dst.display_path.clone(), bytes);
            *self.stream_writes.lock().expect("stream_writes lock") += 1;
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            }
            .into())
        }

        async fn begin_range_write(
            &self,
            dst: &ObjectRef,
            final_size: u64,
            on_conflict: ConflictResolution,
        ) -> Result<Box<dyn iris_core_domain::backend_adapter::RangeWriteSession + '_>, BackendError>
        {
            assert!(matches!(on_conflict, ConflictResolution::Fail));
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let staging = make_ref(
                &self.backend_id,
                &format!("stage-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            );
            Ok(Box::new(MockRangeWrite {
                backend: self,
                staging,
                dst: dst.clone(),
                final_size,
            }))
        }

        fn multipart_part_size(&self) -> Option<u64> {
            self.backend_id
                .starts_with("s3-multipart")
                .then_some(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES)
        }

        async fn create_multipart_upload(
            &self,
            dst: &ObjectRef,
            on_conflict: ConflictResolution,
        ) -> Result<MultipartUploadSession, BackendError> {
            if self.expect_overwrite {
                assert!(matches!(on_conflict, ConflictResolution::Overwrite));
            }
            let id = format!(
                "upload-{}",
                self.multipart_next_id.fetch_add(1, Ordering::Relaxed)
            );
            self.multipart_uploads
                .lock()
                .expect("multipart uploads lock")
                .insert(id.clone(), (dst.display_path.clone(), HashMap::new()));
            Ok(MultipartUploadSession {
                upload_id: id.clone(),
                destination: ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: BackendId(self.backend_id.clone()),
                        stable_id: StableId(id),
                    },
                    parent_stable_id: dst.parent_stable_id.clone(),
                    display_path: dst.display_path.clone(),
                },
            })
        }

        async fn list_multipart_parts(
            &self,
            session: &MultipartUploadSession,
        ) -> Result<Vec<MultipartPart>, BackendError> {
            let call = self.multipart_list_calls.fetch_add(1, Ordering::Relaxed);
            if let Some((gate_call, gate)) = &self.multipart_list_gate_at {
                if call == *gate_call {
                    gate.started.notify_one();
                    gate.release.notified().await;
                }
            }
            if consume_failure(&self.multipart_list_failures_remaining) {
                return Err(injected_network_error("multipart list"));
            }
            let uploads = self
                .multipart_uploads
                .lock()
                .expect("multipart uploads lock");
            let (_, parts) =
                uploads
                    .get(&session.upload_id)
                    .ok_or_else(|| BackendError::NotFound {
                        object: Box::new(session.destination.clone()),
                    })?;
            let mut result = parts
                .iter()
                .map(|(part_number, data)| MultipartPart {
                    part_number: *part_number,
                    etag: format!("part-etag-{part_number}"),
                    size: data.len() as u64,
                })
                .collect::<Vec<_>>();
            result.sort_by_key(|part| part.part_number);
            Ok(result)
        }

        async fn upload_multipart_part(
            &self,
            session: &MultipartUploadSession,
            part_number: i32,
            data: Arc<[u8]>,
        ) -> Result<MultipartPart, BackendError> {
            let allowed = self.multipart_successes_remaining.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |remaining| {
                    if remaining == u32::MAX {
                        None
                    } else {
                        remaining.checked_sub(1)
                    }
                },
            );
            if self.multipart_successes_remaining.load(Ordering::Relaxed) == 0 && allowed.is_err() {
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "injected multipart interruption",
                ))));
            }
            let size = data.len() as u64;
            let mut uploads = self
                .multipart_uploads
                .lock()
                .expect("multipart uploads lock");
            let (_, parts) = uploads.get_mut(&session.upload_id).ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "multipart upload not found",
                )))
            })?;
            parts.insert(part_number, data.to_vec());
            Ok(MultipartPart {
                part_number,
                etag: format!("part-etag-{part_number}"),
                size,
            })
        }

        async fn complete_multipart_upload(
            &self,
            session: &MultipartUploadSession,
            parts: Vec<MultipartPart>,
            on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            if consume_failure(&self.multipart_complete_failures_remaining) {
                return Err(injected_network_error("multipart complete"));
            }
            let (_, uploaded) = self
                .multipart_uploads
                .lock()
                .expect("multipart uploads lock")
                .get(&session.upload_id)
                .cloned()
                .ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "multipart upload not found",
                    )))
                })?;
            let mut data = Vec::new();
            for part in parts {
                data.extend_from_slice(uploaded.get(&part.part_number).ok_or_else(|| {
                    BackendError::Internal(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "multipart part missing",
                    )))
                })?);
            }
            if let Some(competing) = &self.multipart_competing_data {
                // Another creator wins just before conditional completion.
                self.put(&session.destination.display_path, competing);
            }
            if !matches!(on_conflict, ConflictResolution::Overwrite)
                && self.get(&session.destination.display_path).is_some()
            {
                return Err(BackendError::Conflict {
                    object: Box::new(session.destination.clone()),
                });
            }
            self.files
                .lock()
                .expect("files lock")
                .insert(session.destination.display_path.clone(), data);
            self.multipart_uploads
                .lock()
                .unwrap()
                .remove(&session.upload_id);
            if self.multipart_interrupt_after_completion {
                self.multipart_interrupted.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn abort_multipart_upload(
            &self,
            session: &MultipartUploadSession,
        ) -> Result<(), BackendError> {
            self.multipart_abort_calls.fetch_add(1, Ordering::Relaxed);
            if consume_failure(&self.multipart_abort_failures_remaining) {
                return Err(injected_network_error("multipart abort"));
            }
            let existed = self
                .multipart_uploads
                .lock()
                .expect("multipart uploads lock")
                .remove(&session.upload_id)
                .is_some();
            if !existed {
                // Faithful to the real S3 NoSuchUpload on a repeated abort
                // after a crash between remote success and local removal.
                // Only this definitive absent error is idempotent success.
                return Err(BackendError::NotFound {
                    object: Box::new(session.destination.clone()),
                });
            }
            if consume_failure(&self.multipart_interrupt_after_abort) {
                self.multipart_interrupted.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }

        async fn mkdir(&self, _parent: &ObjectRef, _name: &str) -> Result<ObjectRef, BackendError> {
            Err(BackendError::Unsupported { operation: "mkdir" })
        }

        async fn pin_move_source(&self, src: &ObjectRef) -> Result<ObjectRef, BackendError> {
            assert!(self.versioned);
            let bytes = self.get(&src.display_path).unwrap();
            let context = match &self.pin_drop_counter {
                Some(counter) => ObjectContext::new(PinnedBytesGuard {
                    bytes,
                    drops: Arc::clone(counter),
                }),
                None => ObjectContext::new(bytes),
            };
            Ok(ObjectRef {
                context: Some(context),
                ..src.clone()
            })
        }

        async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
            *self.removed_revision.lock().unwrap() = Some(pinned_bytes(source).unwrap().clone());
            Ok(())
        }

        async fn release_move_source_pin(&self, _source: &ObjectRef) -> Result<(), BackendError> {
            self.pin_release_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn copy_pinned_move(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<Option<ObjectRef>, BackendError> {
            self.copy_pinned_calls.fetch_add(1, Ordering::Relaxed);
            if self.hook_unhandled.load(Ordering::Relaxed) != 0 {
                return Ok(None);
            }
            if !self.versioned {
                return Ok(None);
            }
            // Mirror the ordinary server copy, then pin the destination for the
            // checksum hook. A missing destination pin would fall back to streaming.
            self.copy_with_control(src, dst, options, control).await?;
            let proof = *self.pinned_proof.lock().unwrap();
            if proof.is_none() && self.pinned_proof_error.load(Ordering::Relaxed) == 0 {
                // No proof configured: return an unpinned destination so the
                // move still completes via streaming verification.
                return Ok(Some(dst.clone()));
            }
            Ok(Some(ObjectRef {
                context: Some(ObjectContext::new(self.get(&dst.display_path).unwrap())),
                ..dst.clone()
            }))
        }

        async fn pinned_move_checksum_evidence(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
        ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
            self.checksum_calls.fetch_add(1, Ordering::Relaxed);
            if !self.versioned {
                return Ok(None);
            }
            // Both revisions must be pinned; otherwise fall back to streaming.
            if pinned_bytes(src).is_none() || pinned_bytes(dst).is_none() {
                return Ok(None);
            }
            if self.pinned_proof_error.load(Ordering::Relaxed) != 0 {
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "pinned checksum mismatch",
                ))));
            }
            Ok(*self.pinned_proof.lock().unwrap())
        }

        async fn verify_pinned_move_destination_current(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
        ) -> Result<(), BackendError> {
            self.destination_current_calls
                .fetch_add(1, Ordering::Relaxed);
            if let Some(control) = &self.cancel_during_destination_currentness {
                control.cancel();
            }
            if self.stale_destination.load(Ordering::Relaxed) != 0 {
                return Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "pinned destination superseded",
                ))));
            }
            Ok(())
        }

        async fn copy(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.copy_calls.fetch_add(1, Ordering::Relaxed);
            if !self.versioned {
                return Err(BackendError::Unsupported { operation: "copy" });
            }
            assert!(matches!(options.on_conflict, ConflictResolution::Fail));
            let original = pinned_bytes(src).expect("server copy must use the pinned source");
            let mut newer = original.clone();
            newer[0] ^= 1;
            // Replace the live revision, but keep its length and the mock's length-based ETag.
            self.put(&src.display_path, &newer);
            self.put(
                &dst.display_path,
                if self.corrupt_writes {
                    &newer
                } else {
                    original
                },
            );
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn copy_with_control(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
            control: Option<&dyn CopyControl>,
        ) -> Result<OperationTicket, BackendError> {
            if let Some(cancel) = &self.cancel_during_server_copy {
                assert!(pinned_bytes(src).is_some());
                let control = control.expect("server-side Move must pass its control");
                control.check_cancelled()?;
                cancel.cancel();
                control.check_cancelled()?;
                panic!("adapter did not observe the transfer cancellation");
            }
            self.copy(src, dst, options).await
        }

        async fn move_object(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
            _options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            Err(BackendError::Unsupported {
                operation: "move_object",
            })
        }

        async fn trash_if_match(
            &self,
            object: &ObjectRef,
            expected: &str,
        ) -> Result<OperationTicket, BackendError> {
            let etag = self
                .conditional_trash_etag
                .as_ref()
                .unwrap()
                .lock()
                .unwrap();
            if etag.as_deref() != Some(expected) {
                return Err(BackendError::Conflict {
                    object: Box::new(object.clone()),
                });
            }
            self.files.lock().unwrap().remove(&object.display_path);
            Ok(OperationTicket {
                id: TicketId(2),
                kind: OperationKind::Delete,
            })
        }

        async fn delete(
            &self,
            object: &ObjectRef,
            _mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            self.deleted
                .lock()
                .expect("deleted lock")
                .push(object.display_path.clone());
            self.files
                .lock()
                .expect("files lock")
                .remove(&object.display_path);
            Ok(OperationTicket {
                id: TicketId(2),
                kind: OperationKind::Delete,
            })
        }

        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            let len = self
                .generated_source
                .as_ref()
                .filter(|(path, _)| path == &object.display_path)
                .map(|(_, len)| *len)
                .unwrap_or_else(|| {
                    self.files
                        .lock()
                        .expect("files lock")
                        .get(&object.display_path)
                        .map(|v| v.len() as u64)
                        .unwrap_or(0)
                });
            Ok(MetadataResult {
                level,
                is_dir: false,
                is_type_known: true,
                size: self
                    .metadata_has_size
                    .then_some(self.metadata_size_override.unwrap_or(len)),
                mtime: None,
                ctime: None,
                content_type: None,
                etag: if let Some(etag) = &self.conditional_trash_etag {
                    etag.lock().unwrap().clone()
                } else {
                    self.metadata_has_etag.then(|| {
                        self.metadata_etag_override.clone().unwrap_or_else(|| {
                            format!("\"etag-{}\"", self.metadata_size_override.unwrap_or(len))
                        })
                    })
                },
            })
        }

        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            if self.multipart_part_size().is_some() {
                Ok(StableId(object.display_path.clone()))
            } else {
                Ok(object.key.stable_id.clone())
            }
        }

        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet {
                can_range_read: self.range_read_supported,
                can_range_write: self.range_write_supported,
                can_rename: !self.versioned,
                can_pin_move_source: self.versioned,
                can_server_side_copy: self.versioned,
                can_provide_progress: true,
                can_verify_by_checksum: true,
                can_etag: self.can_etag,
                can_conditional_trash: self.conditional_trash_etag.is_some(),
                ..CapabilitySet::default()
            }
        }
    }

    fn consume_failure(remaining: &AtomicU32) -> bool {
        remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_sub(1)
            })
            .is_ok()
    }

    fn injected_network_error(operation: &'static str) -> BackendError {
        BackendError::Network(NetworkErrorDetail {
            message: format!("injected {operation} failure"),
            is_timeout: false,
        })
    }

    async fn relay_move_with_blocked_verification(
        cancel_while_pending: bool,
        cancel_on_finish: bool,
    ) {
        let control = TransferControl::new();
        let gate = Arc::new(VerificationReadGate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            cancel_on_finish: cancel_on_finish.then(|| control.clone()),
        });
        let mut source = MockBackend::new("src", false);
        source.can_etag = false;
        let src_backend = Arc::new(source);
        let mut dst_backend = MockBackend::new("dst", false);
        // Only strong verification reads the destination, after the copy finishes.
        dst_backend.verification_read_gate = Some(Arc::clone(&gate));
        let dst_backend = Arc::new(dst_backend);
        let payload = b"keep the completed destination";
        src_backend.put("a.bin", payload);
        let mut task = tokio::spawn({
            let src_backend = Arc::clone(&src_backend);
            let dst_backend = Arc::clone(&dst_backend);
            let control = control.clone();
            async move {
                let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
                execute_copy_delete_move(
                    src_backend.as_ref(),
                    &make_ref("src", "a.bin"),
                    dst_backend.as_ref(),
                    &make_ref("dst", "b.bin"),
                    &tx,
                    MoveCopyOptions {
                        control: Some(&control),
                        user_requested_strong_verify: true,
                        ..MoveCopyOptions::default()
                    },
                )
                .await
            }
        });
        let deadline = Duration::from_secs(2);
        tokio::time::timeout(deadline, gate.started.notified())
            .await
            .expect("strong verification must start");
        assert_eq!(
            dst_backend.get("b.bin").as_deref(),
            Some(payload.as_slice())
        );
        assert_eq!(dst_backend.stream_write_count(), 1);
        assert!(src_backend.deleted_paths().is_empty());

        let result = if cancel_while_pending {
            control.cancel();
            // The independent task must wake and return before we release verification.
            let completed = tokio::time::timeout(deadline, &mut task).await;
            gate.release.notify_one();
            if completed.is_err() {
                task.abort();
            }
            completed.expect("cancellation must wake blocked verification")
        } else {
            gate.release.notify_one();
            tokio::time::timeout(deadline, &mut task)
                .await
                .expect("released verification must finish")
        }
        .expect("transfer task must not panic");

        if cancel_while_pending || cancel_on_finish {
            assert!(
                src_backend.deleted_paths().is_empty(),
                "canceled source was deleted"
            );
            let error = result.expect_err("canceled move must not succeed");
            assert_eq!(error.to_string(), "internal error: transfer canceled");
            let BackendError::Internal(inner) = error else {
                panic!("expected the existing copy-cancellation representation");
            };
            assert_eq!(
                inner.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::Interrupted
            );
            assert_eq!(
                src_backend.get("a.bin").as_deref(),
                Some(payload.as_slice())
            );
        } else {
            assert!(matches!(
                result,
                Err(BackendError::Unsupported {
                    operation: "move source without conditional revision removal"
                })
            ));
            assert!(src_backend.deleted_paths().is_empty());
            assert_eq!(
                src_backend.get("a.bin").as_deref(),
                Some(payload.as_slice())
            );
        }
        assert_eq!(
            dst_backend.get("b.bin").as_deref(),
            Some(payload.as_slice())
        );
        assert_eq!(dst_backend.stream_write_count(), 1);
        assert!(dst_backend.deleted_paths().is_empty());
    }

    #[tokio::test]
    async fn relay_move_cancellation_wakes_blocked_verification_and_retains_both_copies() {
        relay_move_with_blocked_verification(true, false).await;
    }

    #[tokio::test]
    async fn relay_move_cancellation_at_verification_completion_skips_delete() {
        relay_move_with_blocked_verification(false, true).await;
    }

    #[tokio::test]
    async fn relay_move_uncancelled_retains_source_without_conditional_removal() {
        relay_move_with_blocked_verification(false, false).await;
    }

    #[tokio::test]
    async fn server_move_verifies_the_pinned_revision_even_when_live_etag_matches() {
        let original = b"old revision";
        for (corrupt, short, omit_length) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let valid = !corrupt && !short;
            let mut backend = MockBackend::new("versioned", corrupt);
            backend.versioned = true;
            if short {
                // Both verification reads return the same prefix of the pinned bytes.
                backend.short_next_reads(2);
                backend.read_without_content_length = omit_length;
            }
            let src = make_ref("versioned", "a.bin");
            let mut dst = make_ref("versioned", "b.bin");
            dst.key.stable_id = StableId("b.bin".into());
            backend.put(&src.display_path, original);
            let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = move_via_copy_with_verify_and_control(
                &backend,
                &src,
                &backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    server_side: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            assert_eq!(result.is_ok(), valid, "{result:?}");
            assert_eq!(rx.borrow().files_completed, u64::from(valid));
            if short {
                assert!(result.unwrap_err().to_string().contains("size mismatch"));
            } else if corrupt {
                assert!(result.unwrap_err().to_string().contains("hash mismatch"));
            }
            assert_ne!(backend.get(&src.display_path).unwrap(), original);
            assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
            assert_eq!(
                *backend.removed_revision.lock().unwrap(),
                valid.then(|| original.to_vec())
            );
            assert!(backend.deleted_paths().is_empty());
        }
    }

    #[tokio::test]
    async fn server_move_adapter_observes_transfer_control_and_keeps_pinned_source() {
        let control = TransferControl::new();
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.cancel_during_server_copy = Some(control.clone());
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        backend.put(&src.display_path, b"original revision");
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                control: Some(&control),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        let Err(BackendError::Internal(error)) = result else {
            panic!("expected transfer cancellation, got {result:?}");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(error.to_string(), "transfer canceled");
        assert_eq!(
            backend.get(&src.display_path).unwrap(),
            b"original revision"
        );
        assert!(backend.get(&dst.display_path).is_none());
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert!(backend.deleted_paths().is_empty());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(rx.borrow().files_completed, 0);
    }

    #[tokio::test]
    async fn pinned_move_releases_source_after_copy_failure() {
        let mut source = MockBackend::new("versioned", false);
        source.versioned = true;
        source.read_failures_remaining.store(1, Ordering::Relaxed);
        let source = Arc::new(source);
        let destination = MockBackend::new("destination", false);
        let src = make_ref("versioned", "a.bin");
        let dst = make_ref("destination", "b.bin");
        source.put(&src.display_path, b"source revision");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = move_via_copy_with_verify_and_control(
            source.as_ref(),
            &src,
            &destination,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(source.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            source.get(&src.display_path).as_deref(),
            Some(b"source revision".as_slice())
        );
        assert!(destination.get(&dst.display_path).is_none());
        assert!(source.removed_revision.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn aborted_relay_move_drops_pinned_source_without_explicit_release() {
        let mut source = MockBackend::new("versioned", false);
        source.versioned = true;
        let payload: Vec<u8> = (0..256 * 1024).map(|index| (index % 251) as u8).collect();
        source.put("a.bin", &payload);
        let pin_drops = Arc::new(AtomicU32::new(0));
        source.pin_drop_counter = Some(Arc::clone(&pin_drops));
        let source = Arc::new(source);
        let mut destination = MockBackend::new("destination", false);
        let gate = Arc::new(StreamWriteGate::new(Arc::clone(&source.source_bytes_read)));
        destination.stream_write_gate = Some(Arc::clone(&gate));
        let destination = Arc::new(destination);
        let src = make_ref("versioned", "a.bin");
        let dst = make_ref("destination", "b.bin");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let task = tokio::spawn({
            let source = Arc::clone(&source);
            let destination = Arc::clone(&destination);
            let src = src.clone();
            let dst = dst.clone();
            async move {
                move_via_copy_with_verify_and_control(
                    source.as_ref(),
                    &src,
                    destination.as_ref(),
                    &dst,
                    &tx,
                    MoveCopyOptions {
                        server_side: false,
                        ..MoveCopyOptions::default()
                    },
                )
                .await
            }
        });

        tokio::time::timeout(Duration::from_secs(5), gate.started.notified())
            .await
            .expect("destination should block after the source is pinned and partially read");
        task.abort();
        let join = task.await;
        assert!(join.is_err(), "aborted transfer should not complete");
        assert!(
            join.unwrap_err().is_cancelled(),
            "abort should cancel the transfer task"
        );

        assert_eq!(
            pin_drops.load(Ordering::Relaxed),
            1,
            "dropping the transfer future must release the pinned RAII context"
        );
        assert_eq!(
            source.pin_release_calls.load(Ordering::Relaxed),
            0,
            "explicit async pin release cannot run after the future is dropped"
        );
        assert_eq!(
            source.get(&src.display_path).as_deref(),
            Some(payload.as_slice()),
            "aborted move must leave the source revision untouched"
        );
        assert!(source.deleted_paths().is_empty());
        assert!(source.removed_revision.lock().unwrap().is_none());
        assert!(destination.get(&dst.display_path).is_none());
        assert_eq!(destination.stream_write_count(), 0);
    }

    #[tokio::test]
    async fn pinned_move_releases_source_after_verification_cancellation() {
        let control = TransferControl::new();
        let gate = Arc::new(VerificationReadGate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            cancel_on_finish: None,
        });
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.verification_read_gate = Some(Arc::clone(&gate));
        let src_backend = Arc::new(backend);
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        src_backend.put(&src.display_path, b"original revision");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let task_backend = Arc::clone(&src_backend);
        let task_control = control.clone();
        let task_src = src.clone();
        let task_dst = dst.clone();
        let src_path = src.display_path.clone();
        let dst_path = dst.display_path.clone();
        let task = tokio::spawn(async move {
            move_via_copy_with_verify_and_control(
                task_backend.as_ref(),
                &task_src,
                task_backend.as_ref(),
                &task_dst,
                &tx,
                MoveCopyOptions {
                    server_side: true,
                    control: Some(&task_control),
                    ..MoveCopyOptions::default()
                },
            )
            .await
        });

        gate.started.notified().await;
        control.cancel();
        gate.release.notify_one();
        assert!(task.await.unwrap().is_err());
        assert_eq!(src_backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert!(src_backend.removed_revision.lock().unwrap().is_none());
        let source_after_copy = src_backend.get(&src_path).unwrap();
        let destination_after_copy = src_backend.get(&dst_path).unwrap();
        assert_ne!(source_after_copy, b"original revision");
        assert_eq!(destination_after_copy, b"original revision");
    }

    #[tokio::test]
    async fn localfs_move_is_refused_before_copy_and_source_removal() {
        let source_root = tempdir().expect("create source tempdir");
        let destination_root = tempdir().expect("create destination tempdir");
        let source_path = source_root.path().join("source.bin");
        let destination_path = destination_root.path().join("destination.bin");
        fs::write(&source_path, b"source bytes")
            .await
            .expect("write synthetic source");
        let source = LocalFsAdapter::new(
            source_root.path().to_path_buf(),
            BackendId("local-source".into()),
        );
        let destination = LocalFsAdapter::new(
            destination_root.path().to_path_buf(),
            BackendId("local-destination".into()),
        );
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        let error = move_via_copy_with_verify_and_control(
            &source,
            &make_ref("local-source", "source.bin"),
            &destination,
            &make_ref("local-destination", "destination.bin"),
            &tx,
            MoveCopyOptions::default(),
        )
        .await
        .expect_err("LocalFS must not advertise identity-bound source removal");

        assert!(matches!(error, BackendError::Unsupported { .. }));
        assert_eq!(fs::read(&source_path).await.unwrap(), b"source bytes");
        assert!(!destination_path.exists());
        let mut entries = fs::read_dir(destination_root.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none());
    }

    // Windows-only synthetic end-to-end of the production LocalFS pin
    // lifecycle through `move_via_copy_with_verify_and_control`. The wrapper
    // opts into `can_pin_move_source` and injects test faults; pin/stat/read/delete/release
    // all run the production `LocalFsAdapter` against tempdirs.
    #[cfg(windows)]
    struct LocalFsPinMoveAdapter {
        inner: LocalFsAdapter,
        cancel_before_handoff: Option<TransferControl>,
        release_calls: AtomicU32,
        delete_calls: AtomicU32,
        mid_copy_fault: Option<MidCopyFault>,
        corrupt_after_write: Option<std::path::PathBuf>,
    }

    #[cfg(windows)]
    impl LocalFsPinMoveAdapter {
        fn new(inner: LocalFsAdapter) -> Self {
            Self {
                inner,
                cancel_before_handoff: None,
                release_calls: AtomicU32::new(0),
                delete_calls: AtomicU32::new(0),
                mid_copy_fault: None,
                corrupt_after_write: None,
            }
        }
    }

    #[derive(Clone)]
    enum MidCopyFault {
        ReadFailure,
        Cancel(TransferControl),
        #[cfg(windows)]
        Stall(Arc<tokio::sync::Notify>),
    }

    struct MidCopyFaultReader {
        inner: Pin<Box<dyn AsyncRead + Send>>,
        fault: MidCopyFault,
        forwarded_first_byte: bool,
    }

    impl AsyncRead for MidCopyFaultReader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if this.forwarded_first_byte {
                #[cfg(windows)]
                if let MidCopyFault::Stall(pending) = &this.fault {
                    pending.notify_one();
                    return Poll::Pending;
                }
                return Poll::Ready(Err(std::io::Error::other(
                    "injected mid-copy source read failure",
                )));
            }

            let mut byte = [0_u8; 1];
            let mut one_byte = ReadBuf::new(&mut byte);
            match this.inner.as_mut().poll_read(cx, &mut one_byte) {
                Poll::Ready(Ok(())) => {
                    let read = one_byte.filled();
                    if !read.is_empty() {
                        buf.put_slice(read);
                        this.forwarded_first_byte = true;
                        // Return the real byte; ProgressReader must stop the next read.
                        if let MidCopyFault::Cancel(control) = &this.fault {
                            control.cancel();
                        }
                    }
                    Poll::Ready(Ok(()))
                }
                other => other,
            }
        }
    }

    #[tokio::test]
    async fn buffered_local_relay_distinguishes_cancellation_from_read_failure() {
        let control = TransferControl::default();
        for fault in [
            MidCopyFault::ReadFailure,
            MidCopyFault::Cancel(control.clone()),
        ] {
            let root = tempdir().unwrap();
            let backend = LocalFsAdapter::new(root.path().to_path_buf(), BackendId("dst".into()));
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));
            let error = write_relay_stream(
                Box::pin(MidCopyFaultReader {
                    inner: Box::pin(Cursor::new(b"ab")),
                    fault: fault.clone(),
                    forwarded_first_byte: false,
                }),
                Some(2),
                &backend,
                &make_ref("dst", "copy.bin"),
                &tx,
                ConflictResolution::Overwrite,
                &control,
            )
            .await
            .unwrap_err();
            let BackendError::Internal(inner) = error else {
                panic!("unexpected error: {error}")
            };
            let io = inner.downcast_ref::<std::io::Error>().unwrap();
            let (kind, message) = match fault {
                #[cfg(windows)]
                MidCopyFault::Stall(_) => unreachable!(),
                MidCopyFault::ReadFailure => (
                    std::io::ErrorKind::Other,
                    "injected mid-copy source read failure",
                ),
                MidCopyFault::Cancel(_) => (std::io::ErrorKind::Interrupted, "transfer canceled"),
            };
            assert_eq!(io.kind(), kind);
            assert_eq!(io.to_string(), message);
        }
    }

    #[cfg(windows)]
    #[async_trait]
    impl BackendAdapter for LocalFsPinMoveAdapter {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            self.inner.connect().await
        }
        async fn list_names(
            &self,
            dir: &ObjectRef,
            cursor: Option<ListCursor>,
        ) -> Result<ListPage, BackendError> {
            self.inner.list_names(dir, cursor).await
        }
        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            self.inner.stat(object).await
        }
        async fn read(
            &self,
            object: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            let handle = self.inner.read(object, range).await?;
            let Some(fault) = self.mid_copy_fault.clone() else {
                return Ok(handle);
            };
            Ok(ReadHandle {
                stream: Box::pin(MidCopyFaultReader {
                    inner: handle.stream,
                    fault,
                    forwarded_first_byte: false,
                }),
                content_length: handle.content_length,
                content_range: handle.content_range,
            })
        }
        async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
            self.inner.pin_move_source(source).await
        }
        async fn verify_pinned_move_destination_current(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
        ) -> Result<(), BackendError> {
            self.inner
                .verify_pinned_move_destination_current(src, dst)
                .await?;
            if let Some(control) = &self.cancel_before_handoff {
                control.cancel();
            }
            Ok(())
        }
        async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.delete_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.delete_pinned_move_source(source).await
        }
        async fn release_move_source_pin(&self, source: &ObjectRef) -> Result<(), BackendError> {
            self.release_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.release_move_source_pin(source).await
        }
        async fn write_object(
            &self,
            dst: &ObjectRef,
            data: Vec<u8>,
            on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.write_object(dst, data, on_conflict).await
        }
        async fn write_from_reader(
            &self,
            dst: &ObjectRef,
            reader: Pin<Box<dyn AsyncRead + Send>>,
            content_length: Option<u64>,
            on_conflict: ConflictResolution,
        ) -> Result<WriteOutcome, BackendError> {
            let outcome = self
                .inner
                .write_from_reader(dst, reader, content_length, on_conflict)
                .await?;
            if let Some(path) = &self.corrupt_after_write {
                // The real write has committed, but the relay cannot start verification yet.
                let mut bytes = fs::read(path).await.unwrap();
                bytes[0] ^= 1;
                fs::write(path, bytes).await.unwrap();
            }
            Ok(outcome)
        }
        async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
            self.inner.mkdir(parent, name).await
        }
        async fn copy(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.copy(src, dst, options).await
        }
        async fn move_object(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.move_object(src, dst, options).await
        }
        async fn delete(
            &self,
            object: &ObjectRef,
            mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            self.inner.delete(object, mode).await
        }
        async fn set_mtime(
            &self,
            object: &ObjectRef,
            mtime: std::time::SystemTime,
        ) -> Result<(), BackendError> {
            self.inner.set_mtime(object, mtime).await
        }
        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            self.inner.get_metadata(object, level).await
        }
        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            self.inner.get_stable_id(object).await
        }
        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet {
                can_pin_move_source: true,
                ..self.inner.capabilities()
            }
        }
    }

    #[cfg(windows)]
    async fn localfs_pinned_entry(
        adapter: &LocalFsAdapter,
        backend_id: &BackendId,
        name: &str,
    ) -> ObjectRef {
        // Listings carry the exact directory-entry key the pin binds to.
        let root = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("root".to_string()),
            },
            parent_stable_id: None,
            display_path: String::new(),
        };
        let page = adapter
            .list_names(&root, None)
            .await
            .expect("list pinned source entry");
        page.entries
            .iter()
            .find_map(|entry| {
                let named = entry.name();
                (named.name == name).then(|| named.object_ref.clone())
            })
            .unwrap_or_else(|| panic!("missing listed entry {name}"))
    }

    // Copy + verify + delete the pinned revision through the production path.
    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_success_deletes_only_the_pinned_source() {
        let source_root = tempdir().expect("create source tempdir");
        let destination_root = tempdir().expect("create destination tempdir");
        let payload = b"pinned windows move bytes";
        let source = source_root.path().join("source.bin");
        fs::write(&source, payload)
            .await
            .expect("write synthetic source");
        let src_id = BackendId("local-pin-src".to_string());
        let dst_id = BackendId("local-pin-dst".to_string());
        let src_backend = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
            source_root.path().to_path_buf(),
            src_id.clone(),
        ));
        // Production LocalFS never advertises identity-bound source removal.
        assert!(!src_backend.inner.capabilities().can_pin_move_source);
        assert!(!src_backend.inner.capabilities().can_conditional_trash);
        assert!(src_backend.capabilities().can_pin_move_source);
        assert!(!src_backend.capabilities().can_conditional_trash);
        let dst_backend =
            LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id.clone());
        let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
        let dst = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: dst_id.clone(),
                stable_id: StableId("moved.bin".to_string()),
            },
            parent_stable_id: None,
            display_path: "moved.bin".to_string(),
        };
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let try_move = || {
            move_via_copy_with_verify_and_control(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions::default(),
            )
        };

        let alias = source_root.path().join("alias.bin");
        fs::hard_link(&source, &alias).await.unwrap();
        let error = try_move().await.expect_err("must refuse a second link");
        let BackendError::Internal(inner) = error else {
            panic!("unexpected pin error: {error:?}");
        };
        let io = inner.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(io.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(io.to_string(), "refusing a file with 2 links");
        for path in [&source, &alias] {
            assert_eq!(fs::read(path).await.unwrap(), payload);
        }
        let mut entries = fs::read_dir(destination_root.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none());
        assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
        assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 0);

        fs::remove_file(&alias).await.unwrap();
        let result = try_move().await.expect("pinned LocalFS move must succeed");
        assert!(result.removed_pinned_source);
        assert_eq!(result.bytes_transferred, payload.len() as u64);
        assert_eq!(
            fs::read(destination_root.path().join("moved.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(!source.exists());
        assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 1);
        assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 1);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_invalid_retention_prevents_overwrite() {
        check_localfs_retention(RetentionCase::InvalidDirectory).await;
        check_localfs_retention(RetentionCase::MovedDirectory).await;
    }

    // A conflicting destination fails the move, keeps the source intact, and
    // still releases the production pin.
    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_conflict_keeps_source_and_releases_pin() {
        check_localfs_retention(RetentionCase::Conflict).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_destination_hash_mismatch_keeps_source_and_releases_pin() {
        check_localfs_retention(RetentionCase::Mismatch).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_verified_retention_restores_after_restart() {
        check_localfs_retention(RetentionCase::Restore).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_cancel_after_verify_skips_retention() {
        check_localfs_retention(RetentionCase::Cancel).await;
    }

    #[cfg(windows)]
    async fn proposal_parts(
        competing: Option<&[u8]>,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::sync::Arc<LocalFsAdapter>,
        ObjectRef,
        iris_backends::localfs::move_pin::windows::MoveDestinationReservation,
        std::sync::Arc<JobStore>,
        &'static [u8],
    ) {
        let payload: &'static [u8] = b"proposal retained bytes";
        let source_root = tempdir().expect("create source tempdir");
        let destination_root = tempdir().expect("create destination tempdir");
        fs::write(source_root.path().join("source.bin"), payload)
            .await
            .expect("write synthetic source");
        let parent = destination_root.path().join("parent");
        fs::create_dir(&parent).await.unwrap();
        let held = LocalFsAdapter::new(
            destination_root.path().to_path_buf(),
            BackendId("local-pin-dst".to_string()),
        )
        .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
        .unwrap();
        if let Some(bytes) = competing {
            fs::write(parent.join("moved.bin"), bytes).await.unwrap();
        }
        let src_id = BackendId("local-pin-src".to_string());
        let source = std::sync::Arc::new(LocalFsAdapter::new(
            source_root.path().to_path_buf(),
            src_id.clone(),
        ));
        let unpinned = localfs_pinned_entry(&source, &src_id, "source.bin").await;
        let db = source_root.path().join("jobs.sqlite");
        let store = std::sync::Arc::new(JobStore::open(&db).unwrap());
        (
            source_root,
            destination_root,
            source,
            unpinned,
            held,
            store,
            payload,
        )
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn retained_proposal_cancel_before_sibling_creates_nothing() {
        let (source_root, _dest_root, source, unpinned, held, store, payload) =
            proposal_parts(None).await;
        let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
            .await
            .unwrap();
        let (physical, destination, sibling) = proposal.review();
        assert!(!physical.as_os_str().is_empty());
        assert!(!destination.as_os_str().is_empty());
        let sibling = sibling.to_owned();
        let destination_exists = destination.try_exists().unwrap();
        assert!(!sibling.try_exists().unwrap());
        assert!(!destination_exists);
        let control = TransferControl::new();
        control.cancel();
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let error = proposal.confirm(&control, &tx).await.unwrap_err();
        assert_eq!(error.to_string(), "internal error: transfer canceled");
        assert!(!sibling.try_exists().unwrap());
        assert_eq!(
            fs::read(source_root.path().join("source.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(store.move_recoveries(None, 1).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn retained_proposal_drop_releases_source_and_destination() {
        let (source_root, dest_root, source, unpinned, held, store, _) = proposal_parts(None).await;
        let proposal = RetainedMoveProposal::propose(source, &unpinned, store, held)
            .await
            .unwrap();
        let (_, _, sibling) = proposal.review();
        assert!(!sibling.try_exists().unwrap());
        drop(proposal);
        std::fs::rename(
            source_root.path().join("source.bin"),
            source_root.path().join("renamed.bin"),
        )
        .expect("dropping the proposal releases the source pin");
        let parent = dest_root.path().join("parent");
        std::fs::rename(&parent, dest_root.path().join("moved-parent"))
            .expect("dropping the proposal releases the destination parent");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn retained_proposal_competing_destination_keeps_source() {
        let (source_root, dest_root, source, unpinned, held, store, payload) =
            proposal_parts(Some(b"existing destination wins")).await;
        let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
            .await
            .unwrap();
        let (_, _, sibling) = proposal.review();
        let sibling = sibling.to_owned();
        let control = TransferControl::new();
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let error = proposal.confirm(&control, &tx).await.unwrap_err();
        assert!(matches!(error, BackendError::Conflict { .. }));
        assert_eq!(
            fs::read(source_root.path().join("source.bin"))
                .await
                .unwrap(),
            payload
        );
        assert_eq!(
            fs::read(dest_root.path().join("parent/moved.bin"))
                .await
                .unwrap(),
            b"existing destination wins"
        );
        assert!(store.move_recoveries(None, 1).unwrap().is_empty());
        // A definite late conflict owns cleanup: the app-created private
        // sibling is gone, not merely empty.
        assert!(!sibling.try_exists().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn retained_proposal_success_restores_after_restart() {
        let (source_root, dest_root, source, unpinned, held, store, payload) =
            proposal_parts(None).await;
        let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
            .await
            .unwrap();
        let (_, destination, sibling) = proposal.review();
        assert_eq!(
            destination.file_name().unwrap(),
            std::ffi::OsStr::new("moved.bin")
        );
        let sibling = sibling.to_owned();
        assert!(!sibling.try_exists().unwrap());
        let control = TransferControl::new();
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = proposal.confirm(&control, &tx).await.unwrap();
        assert!(result.removed_pinned_source);
        assert!(!source_root.path().join("source.bin").try_exists().unwrap());
        assert_eq!(
            fs::read(dest_root.path().join("parent/moved.bin"))
                .await
                .unwrap(),
            payload
        );
        drop(store);
        let store = JobStore::open(&source_root.path().join("jobs.sqlite")).unwrap();
        let rows = store.move_recoveries(None, 2).unwrap();
        let [intent] = rows.as_slice() else {
            panic!("expected one durable intent");
        };
        assert!(crate::move_recovery::restore_selected(&store, intent));
        assert!(crate::move_recovery::clear_selected(&store, intent));
        assert_eq!(
            fs::read(source_root.path().join("source.bin"))
                .await
                .unwrap(),
            payload
        );
        assert!(JobStore::open(&source_root.path().join("jobs.sqlite"))
            .unwrap()
            .move_recovery(&intent.recovery_id)
            .unwrap()
            .is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn retained_proposal_discard_lifecycle_removes_empty_sibling_after_restart() {
        let (source_root, dest_root, source, unpinned, held, store, payload) =
            proposal_parts(None).await;
        let proposal = RetainedMoveProposal::propose(source, &unpinned, store.clone(), held)
            .await
            .unwrap();
        let (_, _, sibling) = proposal.review();
        let sibling = sibling.to_owned();
        assert!(!sibling.try_exists().unwrap());
        let control = TransferControl::new();
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        // The real lifecycle: confirm performs the Move, installing the
        // destination and journaling one row for it.
        let result = proposal.confirm(&control, &tx).await.unwrap();
        assert!(result.removed_pinned_source);
        let rows = store.move_recoveries(None, 2).unwrap();
        let [intent] = rows.as_slice() else {
            panic!("expected one durable intent");
        };
        let intent = intent.clone();
        drop(store);
        // Simulated restart: the Jobs check route verifies the retained copy.
        let db = source_root.path().join("jobs.sqlite");
        let store = JobStore::open(&db).unwrap();
        let selected = store.move_recovery(&intent.recovery_id).unwrap().unwrap();
        assert_eq!(
            crate::move_recovery::check_selected(&store, &selected),
            Some(crate::move_recovery::VerifiedLocation::Retained)
        );
        // The same confirmed-discard call the Jobs bridge makes.
        assert!(crate::move_recovery::discard_selected(&store, &selected));
        drop(store);
        let store = JobStore::open(&db).unwrap();
        assert!(store.move_recovery(&intent.recovery_id).unwrap().is_none());
        let (_, retained) = intent.paths().unwrap();
        assert!(!retained.try_exists().unwrap());
        // Finished ownership: the resolved row takes its now-empty sibling.
        assert!(!sibling.try_exists().unwrap());
        assert_eq!(
            fs::read(dest_root.path().join("parent/moved.bin"))
                .await
                .unwrap(),
            payload
        );
    }

    #[cfg(windows)]
    #[derive(Clone, Copy, PartialEq)]
    enum RetentionCase {
        InvalidDirectory,
        MovedDirectory,
        Conflict,
        Mismatch,
        Cancel,
        Restore,
    }

    #[cfg(windows)]
    async fn check_localfs_retention(case: RetentionCase) {
        use iris_backends::localfs::move_pin::{require_move_source_pin, windows::RecoverySibling};
        use RetentionCase::*;

        let source_root = tempdir().expect("create source tempdir");
        let destination_root = tempdir().expect("create destination tempdir");
        let payload = b"pinned windows source stays";
        let source = source_root.path().join("source.bin");
        fs::write(&source, payload)
            .await
            .expect("write synthetic source");
        let parent = destination_root.path().join("parent");
        fs::create_dir(&parent).await.unwrap();
        let destination = parent.join("moved.bin");
        let dst_id = BackendId("local-pin-dst".to_string());
        let held = LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id)
            .reserve_move_destination(std::path::Path::new("parent/moved.bin"))
            .unwrap();
        assert!(!destination.try_exists().unwrap());
        // A competing creator can still win the leaf after the parent is held.
        let expected: &[u8] = if case == Mismatch {
            b"qinned windows source stays"
        } else if matches!(case, Conflict | InvalidDirectory | MovedDirectory) {
            let existing = b"existing destination wins";
            fs::write(&destination, existing)
                .await
                .expect("write conflicting destination");
            existing
        } else {
            payload
        };
        let src_id = BackendId("local-pin-src".to_string());
        let mut src_backend = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
            source_root.path().to_path_buf(),
            src_id.clone(),
        ));
        assert!(!src_backend.inner.capabilities().can_pin_move_source);
        assert!(!src_backend.inner.capabilities().can_conditional_trash);
        let (real, dst) = held.relay_target();
        let mut wrapped;
        let destination_backend: &dyn BackendAdapter = if case == Mismatch {
            // The fault adapter must own its inner backend, not borrow it.
            let path = held.physical_path();
            wrapped = LocalFsPinMoveAdapter::new(LocalFsAdapter::new(
                path.parent().unwrap().to_owned(),
                dst.key.backend_id.clone(),
            ));
            wrapped.corrupt_after_write = Some(path.to_owned());
            &wrapped
        } else {
            real
        };
        let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
        let db = source_root.path().join("jobs.sqlite");
        let store = Arc::new(JobStore::open(&db).unwrap());
        let saved = source_root.path().join("saved");
        let pinned = src_backend.inner.pin_move_source(&src).await.unwrap();
        let other = source_root.path().join("other");
        let setup = if case == MovedDirectory {
            fs::create_dir(&other).await.unwrap();
            fs::write(other.join("source.bin"), payload).await.unwrap();
            let adapter = LocalFsAdapter::new(other.clone(), src_id.clone());
            let entry = localfs_pinned_entry(&adapter, &src_id, "source.bin").await;
            adapter.pin_move_source(&entry).await.unwrap()
        } else {
            pinned.clone()
        };
        let provision = || MoveRetention::provision(store.clone(), &setup, &src_id, "saved");
        let retention = provision().unwrap();
        assert!(matches!(provision(), Err(RetentionError::Pin)));
        if case == InvalidDirectory {
            fs::rename(&saved, source_root.path().join("first"))
                .await
                .unwrap();
            provision().unwrap();
        }
        if case == MovedDirectory {
            use iris_backends::localfs::stable_id::get_stable_id;
            src_backend
                .inner
                .release_move_source_pin(&setup)
                .await
                .unwrap();
            let original = other.join("saved");
            let id = get_stable_id(&original).unwrap();
            fs::rename(original, &saved).await.unwrap();
            // Only parent binding should reject this otherwise valid sibling.
            require_move_source_pin(&pinned, &src_id)
                .unwrap()
                .with_parent(|parent| {
                    RecoverySibling::hold(parent, std::path::Path::new("saved"), &id)
                })
                .unwrap();
        }
        drop(store);
        let control = TransferControl::new();
        if case == Cancel {
            src_backend.cancel_before_handoff = Some(control.clone());
        }
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let source_backend: &dyn BackendAdapter = if case == Restore {
            &src_backend.inner
        } else {
            &src_backend
        };
        let options = MoveCopyOptions {
            retention: Some(retention),
            on_conflict: if matches!(case, InvalidDirectory | MovedDirectory) {
                ConflictResolution::Overwrite
            } else {
                ConflictResolution::Fail
            },
            control: Some(&control),
            ..Default::default()
        };
        if case == Restore {
            for (object, server_side, on_conflict) in [
                (&src, false, ConflictResolution::Fail),
                (&pinned, true, ConflictResolution::Fail),
                (&pinned, false, ConflictResolution::Rename),
            ] {
                let refused = move_via_copy_with_verify_and_control(
                    source_backend,
                    object,
                    destination_backend,
                    dst,
                    &tx,
                    MoveCopyOptions {
                        server_side,
                        on_conflict,
                        ..options.clone()
                    },
                )
                .await;
                assert!(matches!(refused, Err(BackendError::Unsupported { .. })));
                assert!(!destination.try_exists().unwrap());
            }
            assert!(std::fs::rename(&source, source_root.path().join("probe")).is_err());
        }
        let probe = destination_root.path().join("renamed");
        assert!(std::fs::rename(&parent, &probe).is_err());
        let result = move_via_copy_with_verify_and_control(
            source_backend,
            &pinned,
            destination_backend,
            dst,
            &tx,
            options,
        )
        .await;
        assert!(std::fs::rename(&parent, &probe).is_err());
        drop(held);
        std::fs::rename(&parent, &probe).expect("dropping reservation releases destination parent");
        std::fs::rename(probe, &parent).unwrap();
        assert!(require_move_source_pin(&pinned, &src_id)
            .unwrap()
            .try_clone_file()
            .is_err());
        source_backend
            .release_move_source_pin(&pinned)
            .await
            .unwrap();
        if case != Restore {
            assert_eq!(src_backend.release_calls.load(Ordering::Relaxed), 2);
        }
        assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
        if case != Restore {
            for leaf in ["source.bin"] {
                let path = source_root.path().join(leaf);
                let probe = source_root.path().join("release-probe");
                std::fs::rename(&path, &probe)
                    .expect("move must release source and sibling handles");
                std::fs::rename(probe, path).unwrap();
            }
        }
        let store = JobStore::open(&db).unwrap();
        match case {
            Restore => {
                assert!(result.unwrap().removed_pinned_source);
                assert!(!source.try_exists().unwrap());
                let rows = store.move_recoveries(None, 2).unwrap();
                let [intent] = rows.as_slice() else {
                    panic!("expected one durable intent")
                };
                let retained = source_root.path().join("saved").join(&intent.recovery_id);
                assert_eq!(fs::read(retained).await.unwrap(), payload);
                assert!(crate::move_recovery::restore_selected(&store, intent));
                assert!(crate::move_recovery::clear_selected(&store, intent));
            }
            Cancel => {
                assert!(control.cancel_token().is_cancelled());
                let BackendError::Internal(error) = result.unwrap_err() else {
                    panic!("expected cancellation")
                };
                assert_eq!(error.to_string(), "transfer canceled");
            }
            Mismatch => {
                let BackendError::Internal(error) = result.unwrap_err() else {
                    panic!("expected a strong verification failure");
                };
                assert!(
                    error
                        .to_string()
                        .starts_with("verify strong failed: hash mismatch:"),
                    "{error}"
                );
            }
            InvalidDirectory | MovedDirectory => assert!(matches!(
                result,
                Err(BackendError::Unsupported {
                    operation: "retention preflight"
                })
            )),
            Conflict => assert!(matches!(result, Err(BackendError::Conflict { .. }))),
        }
        assert!(store.move_recoveries(None, 1).unwrap().is_empty());
        if case == Restore {
            // Restore followed by Clear resolves the record, so the
            // now-empty sibling is removed with it.
            assert!(!source_root.path().join("saved").try_exists().unwrap());
        } else if matches!(case, InvalidDirectory | MovedDirectory) {
            // Reservation preparation refused before the attempt started, so
            // no cleanup ran; the provisioned sibling is preserved untouched.
            assert!(std::fs::read_dir(source_root.path().join("saved"))
                .unwrap()
                .next()
                .is_none());
        } else {
            // Definite failure before any durable record: the relay removed
            // the exact empty sibling it created, before releasing the pin.
            assert!(!source_root.path().join("saved").try_exists().unwrap());
        }
        assert_eq!(fs::read(&source).await.unwrap(), payload);
        assert_eq!(fs::read(&destination).await.unwrap(), expected);
        let mut entries = fs::read_dir(&parent).await.unwrap();
        assert_eq!(
            entries.next_entry().await.unwrap().unwrap().path(),
            destination
        );
        assert!(entries.next_entry().await.unwrap().is_none());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .expect("source pin must no longer block writes");
    }

    #[cfg(windows)]
    async fn aborted_localfs_pinned_move(fault: MidCopyFault) -> Option<BackendError> {
        let control = match &fault {
            MidCopyFault::ReadFailure | MidCopyFault::Stall(_) => None,
            MidCopyFault::Cancel(control) => Some(control),
        };
        let sandbox = tempdir().expect("create source tempdir");
        let source_root = sandbox.path().join("source");
        std::fs::create_dir(&source_root).unwrap();
        let source = source_root.join("source.bin");
        let destination_root = tempdir().expect("create destination tempdir");
        let payload = b"pinned windows mid-copy failure bytes";
        fs::write(&source, payload)
            .await
            .expect("write synthetic source");
        let src_id = BackendId("local-pin-src".to_string());
        let dst_id = BackendId("local-pin-dst".to_string());
        let src_backend = LocalFsPinMoveAdapter {
            mid_copy_fault: Some(fault.clone()),
            ..LocalFsPinMoveAdapter::new(LocalFsAdapter::new(source_root.clone(), src_id.clone()))
        };
        // Production LocalFS never advertises identity-bound source removal.
        assert!(!src_backend.inner.capabilities().can_pin_move_source);
        assert!(!src_backend.inner.capabilities().can_conditional_trash);
        assert!(src_backend.capabilities().can_pin_move_source);
        assert!(!src_backend.capabilities().can_conditional_trash);
        let dst_backend =
            LocalFsAdapter::new(destination_root.path().to_path_buf(), dst_id.clone());
        let src = localfs_pinned_entry(&src_backend.inner, &src_id, "source.bin").await;
        let dst = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: dst_id.clone(),
                stable_id: StableId("moved.bin".to_string()),
            },
            parent_stable_id: None,
            display_path: "moved.bin".to_string(),
        };
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let movement = move_via_copy_with_verify_and_control(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions {
                control,
                ..Default::default()
            },
        );
        let error = if let MidCopyFault::Stall(pending) = &fault {
            let mut movement = Box::pin(movement);
            tokio::select! {
                _ = &mut movement => panic!("move finished before stalling"),
                signal = tokio::time::timeout(Duration::from_secs(10), pending.notified()) => {
                    signal.expect("second pinned read never polled");
                }
            }
            let renamed = source_root.join("renamed.bin");
            let relocated = sandbox.path().join("relocated");
            for (from, to) in [(&source, &renamed), (&source_root, &relocated)] {
                let denied = std::fs::rename(from, to).unwrap_err();
                // ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION.
                assert!(matches!(denied.raw_os_error(), Some(5 | 32)), "{denied}");
            }
            // Drop the owner, not a pinned borrow. No cooperative release runs.
            drop(movement);
            std::fs::rename(&source, &renamed).expect("file still pinned");
            std::fs::rename(&renamed, &source).unwrap();
            std::fs::rename(&source_root, &relocated).expect("directory still pinned");
            std::fs::rename(&relocated, &source_root).unwrap();
            None
        } else {
            Some(
                movement
                    .await
                    .expect_err("mid-copy fault must fail the move"),
            )
        };
        assert_eq!(fs::read(&source).await.unwrap(), payload);
        assert!(!destination_root.path().join("moved.bin").exists());
        let residue: Vec<_> = std::fs::read_dir(destination_root.path())
            .expect("list destination")
            .map(|entry| entry.expect("read destination entry").file_name())
            .collect();
        assert!(
            residue.is_empty(),
            "mid-copy failure must clean destination staging, found {residue:?}"
        );
        assert_eq!(src_backend.delete_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            src_backend.release_calls.load(Ordering::Relaxed),
            u32::from(error.is_some())
        );
        error
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_drop_mid_copy_releases_pins() {
        let pending = Arc::new(tokio::sync::Notify::new());
        assert!(aborted_localfs_pinned_move(MidCopyFault::Stall(pending))
            .await
            .is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_mid_copy_source_read_failure_aborts() {
        let error = aborted_localfs_pinned_move(MidCopyFault::ReadFailure)
            .await
            .unwrap();
        let BackendError::Internal(injected) = &error else {
            panic!("expected the injected I/O failure, got {error:?}");
        };
        assert_eq!(
            injected
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::Other)
        );
        assert!(
            injected
                .to_string()
                .contains("injected mid-copy source read failure"),
            "unexpected I/O error: {injected}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn localfs_pinned_move_mid_copy_cancellation_aborts() {
        let control = TransferControl::new();
        let error = aborted_localfs_pinned_move(MidCopyFault::Cancel(control.clone()))
            .await
            .unwrap();
        assert!(control.cancel_token().is_cancelled());
        let BackendError::Internal(canceled) = &error else {
            panic!("expected transfer cancellation, got {error:?}");
        };
        assert_eq!(
            canceled.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(canceled.to_string(), "transfer canceled");
    }

    #[tokio::test]
    async fn copy_delete_move_without_revision_removal_is_refused_before_copy() {
        let source = MockBackend::new("s3-compatible", false);
        let destination = MockBackend::new("dst", false);
        let src = make_ref("s3-compatible", "a.bin");
        let dst = make_ref("dst", "b.bin");
        source.put("a.bin", b"source");
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;
        assert!(matches!(result, Err(BackendError::Unsupported { .. })));
        assert!(destination.get("b.bin").is_none());
    }

    #[tokio::test]
    async fn conditional_move_rejects_source_aliases_before_overwrite() {
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let src = make_ref("src", "a.bin");
        let mut same_key = src.clone();
        same_key.display_path = "alias.bin".into();
        let mut same_path = src.clone();
        same_path.key.stable_id = StableId("other".into());
        for dst in [&src, &same_key, &same_path] {
            let mut backend = MockBackend::new("src", false);
            backend.conditional_trash_etag = Some(Mutex::new(Some(r#""old""#.into())));
            backend.expect_overwrite = true;
            backend.put("a.bin", b"source");
            let result = move_via_copy_with_verify_and_control(
                &backend,
                &src,
                &backend,
                dst,
                &tx,
                MoveCopyOptions {
                    on_conflict: ConflictResolution::Overwrite,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(backend.get("a.bin"), Some(b"source".to_vec()));
            assert_eq!(*backend.stream_writes.lock().unwrap(), 0);
            assert_eq!(backend.range_writes.load(Ordering::Relaxed), 0);
            assert!(matches!(result, Err(BackendError::Unsupported { .. })));
        }
    }

    #[tokio::test]
    async fn relay_move_without_a_strong_tag_never_creates_or_overwrites() {
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        for tag in [None, Some(r#"W/"weak""#), Some("malformed")] {
            let mut source = MockBackend::new("src", false);
            source.conditional_trash_etag = Some(Mutex::new(tag.map(str::to_owned)));
            source.put("a.bin", b"source");
            let destination = MockBackend::new("dst", false);
            for on_conflict in [ConflictResolution::Fail, ConflictResolution::Overwrite] {
                if matches!(on_conflict, ConflictResolution::Overwrite) {
                    destination.put("b.bin", b"existing");
                }
                let before = destination.get("b.bin");
                let result = move_via_copy_with_verify_and_control(
                    &source,
                    &make_ref("src", "a.bin"),
                    &destination,
                    &make_ref("dst", "b.bin"),
                    &tx,
                    MoveCopyOptions {
                        on_conflict,
                        ..Default::default()
                    },
                )
                .await;
                assert!(matches!(result, Err(BackendError::Unsupported { .. })));
                assert_eq!(destination.get("b.bin"), before);
                assert_eq!(*destination.stream_writes.lock().unwrap(), 0);
                assert!(source.read_ranges.lock().unwrap().is_empty());
                assert!(source.get("a.bin").is_some());
            }
        }
    }

    #[tokio::test]
    async fn relay_move_trashes_only_a_matching_revision_captured_before_the_copy() {
        let old = r#""old""#;
        let new = r#""new""#;
        let payload = b"same bytes even after a revision change";
        for live in [old, new] {
            let mut source = MockBackend::new("src", false);
            source.conditional_trash_etag = Some(Mutex::new(Some(old.into())));
            source.put("a.bin", payload);
            let mut destination = MockBackend::new("dst", false);
            let gate = Arc::new(VerificationReadGate {
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                cancel_on_finish: None,
            });
            destination.verification_read_gate = Some(gate.clone());
            let src = make_ref("src", "a.bin");
            let dst = make_ref("dst", "b.bin");
            let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                let (result, ()) = tokio::join!(
                    move_via_copy_with_verify_and_control(
                        &source,
                        &src,
                        &destination,
                        &dst,
                        &tx,
                        MoveCopyOptions::default(),
                    ),
                    async {
                        gate.started.notified().await;
                        assert_eq!(
                            destination.get("b.bin").as_deref(),
                            Some(payload.as_slice())
                        );
                        *source
                            .conditional_trash_etag
                            .as_ref()
                            .unwrap()
                            .lock()
                            .unwrap() = Some(live.into());
                        gate.release.notify_one();
                    },
                );
                result
            })
            .await
            .unwrap();
            if live == old {
                assert_eq!(result.unwrap().source_etag.as_deref(), Some(old));
            } else {
                assert!(matches!(result, Err(BackendError::Conflict { .. })));
            }
            assert!(source.deleted_paths().is_empty());
            assert_eq!(source.get("a.bin").is_none(), old == live);
            assert_eq!(
                destination.get("b.bin").as_deref(),
                Some(payload.as_slice())
            );
        }
    }

    #[tokio::test]
    async fn untagged_source_update_after_verification_is_not_deleted() {
        let mut source = MockBackend::new("src", false);
        source.can_etag = false;
        source.put("a.bin", b"copied bytes");
        let destination = MockBackend::new("dst", false);
        let src = make_ref("src", "a.bin");
        let dst = make_ref("dst", "b.bin");
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, None, false));

        client_relay_copy(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("copy succeeds");
        assert!(verify_copy(&source, &src, &destination, &dst, true, false)
            .await
            .unwrap()
            .is_ok());
        source.put("a.bin", b"concurrent update");

        let result = delete_source_after_verify(&source, &src, None).await;

        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));
        assert!(source.deleted_paths().is_empty());
        assert_eq!(
            source.get("a.bin").as_deref(),
            Some(b"concurrent update".as_slice())
        );
        assert_eq!(
            destination.get("b.bin").as_deref(),
            Some(b"copied bytes".as_slice())
        );
    }

    #[tokio::test]
    async fn delete_after_verify_rejects_unconditional_removal_for_etag_backend() {
        let mut source = MockBackend::new("s3", false);
        source.can_etag = true;
        source.put("a.bin", b"keep source bytes");
        let src = make_ref("s3", "a.bin");

        let result = delete_source_after_verify(&source, &src, Some("\"etag-17\"")).await;

        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));
        assert!(source.deleted_paths().is_empty());
        assert_eq!(
            source.get("a.bin").as_deref(),
            Some(b"keep source bytes".as_slice())
        );
    }

    #[tokio::test]
    async fn move_via_relay_with_verify_does_not_delete_on_mismatch() {
        let src_backend = MockBackend::new("src", false);
        let dst_backend = MockBackend::new("dst", true);

        let src = make_ref("src", "a.bin");
        let dst = make_ref("dst", "b.bin");
        src_backend.put("a.bin", b"source-bytes");

        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let result = execute_copy_delete_move(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            MoveCopyOptions::default(),
        )
        .await;

        assert!(result.is_err());
        assert!(src_backend.deleted_paths().is_empty());
    }

    #[tokio::test]
    async fn client_relay_copy_rejects_short_stream_without_full_completion_progress() {
        let src_backend = MockBackend::new("src", false);
        src_backend.put("from.bin", b"abcdef");
        src_backend.short_next_reads(1);
        let dst_root = tempdir().expect("create dst tempdir");
        let dst_backend = LocalFsAdapter::new(
            dst_root.path().to_path_buf(),
            BackendId("local-dst".to_string()),
        );
        let (tx, rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let error = client_relay_copy(
            &src_backend,
            &make_ref("src", "from.bin"),
            &dst_backend,
            &make_ref("local-dst", "to.bin"),
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect_err("short stream must fail the relay");

        let BackendError::Internal(error) = error else {
            panic!("expected an I/O error");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert!(matches!(src_backend.read_ranges().as_slice(), [None]));
        assert!(!dst_root.path().join("to.bin").exists());
        assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 0);
        let progress = rx.borrow();
        assert_eq!(progress.files_completed, 0);
        assert!(progress.bytes_completed < 6);
    }

    #[tokio::test]
    async fn client_relay_copy_prefers_streaming_destination_write() {
        let src_backend = MockBackend::new("src", false);
        let dst_backend = MockBackend::new("dst", false);

        let src = make_ref("src", "from.bin");
        let dst = make_ref("dst", "to.bin");
        src_backend.put("from.bin", b"abcdef");

        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let result = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("relay copy should succeed");

        assert_eq!(result.bytes_transferred, 6);
        assert_eq!(dst_backend.stream_write_count(), 1);
    }

    #[tokio::test]
    async fn client_relay_copy_uses_chunked_range_reads_for_large_sources() {
        let src_backend = MockBackend::new("s3", false);
        let dst_backend = MockBackend::new("local", false);

        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 17;
        let mut payload = vec![0u8; total_len as usize];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        src_backend.put("large.bin", &payload);

        let src = make_ref("s3", "large.bin");
        let dst = make_ref("local", "large-copy.bin");
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let result = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        )
        .await
        .expect("chunked relay copy should succeed");

        assert_eq!(result.bytes_transferred, total_len);
        assert_eq!(dst_backend.get("large-copy.bin"), Some(payload));

        let ranges = src_backend.read_ranges();
        assert!(ranges.iter().all(Option::is_some));
        assert_eq!(
            ranges
                .iter()
                .filter_map(|range| range.as_ref())
                .map(|range| range.offset)
                .collect::<Vec<_>>(),
            vec![
                0,
                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES,
                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
            ]
        );
    }

    #[tokio::test]
    async fn upload_only_relay_backpressures_range_capable_source() {
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
        let mut source = MockBackend::new("range-source", false);
        source.generate_source("generated.bin", total_len);
        let mut destination = MockBackend::new("upload-only-destination", false);
        destination.range_write_supported = false;
        let gate = Arc::new(StreamWriteGate::new(Arc::clone(&source.source_bytes_read)));
        destination.stream_write_gate = Some(Arc::clone(&gate));
        let src = make_ref("range-source", "generated.bin");
        let dst = make_ref("upload-only-destination", "large-copy.bin");
        let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));

        let transfer = client_relay_copy(
            &source,
            &src,
            &destination,
            &dst,
            &tx,
            CopyRelayOptions::default(),
        );
        tokio::pin!(transfer);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut transfer => panic!("upload completed before its source was released: {result:?}"),
                () = gate.started.notified() => {},
            }
        })
        .await
        .expect("destination should consume source data promptly");

        let bytes_at_first_write = gate.source_bytes_at_first_write.load(Ordering::Relaxed);
        assert_eq!(bytes_at_first_write, STREAM_PROBE_CHUNK_BYTES as u64);
        assert!(bytes_at_first_write < total_len);
        tokio::task::yield_now().await;
        assert_eq!(
            source.source_bytes_read.load(Ordering::Relaxed),
            bytes_at_first_write,
            "source must not read ahead while destination consumption is paused"
        );

        gate.release.notify_one();
        let result = transfer.await.expect("streaming relay should complete");
        assert_eq!(result.bytes_transferred, total_len);
        let source_ranges = source.read_ranges();
        assert_eq!(source_ranges.len(), 1);
        assert!(source_ranges[0].is_none());
        assert_eq!(source.source_bytes_read.load(Ordering::Relaxed), total_len);
        let output = destination.get("large-copy.bin").unwrap();
        assert_eq!(output.len() as u64, total_len);
        assert!(output
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == (index % 251) as u8));
    }

    #[tokio::test]
    async fn chunked_copy_retries_transient_range_read_and_write_failures() {
        let src_backend = MockBackend::new("s3:retry-source", false);
        let dst_backend = MockBackend::new("s3:retry-destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 17;
        let payload = (0..total_len)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        src_backend.put("retry.bin", &payload);
        src_backend.fail_next_reads(2);
        src_backend.short_next_reads(1);
        dst_backend.fail_next_range_writes(1);

        let src = make_ref("s3:retry-source", "retry.bin");
        let dst = make_ref("s3:retry-destination", "retry-copy.bin");
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });
        let retry_policy = RetryPolicy {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };

        let result = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions {
                retry_policy: Some(&retry_policy),
                ..CopyRelayOptions::default()
            },
        )
        .await
        .expect("transient failures should be retried");

        assert_eq!(result.bytes_transferred, total_len);
        assert_eq!(dst_backend.get("retry-copy.bin"), Some(payload));
        assert_eq!(src_backend.read_ranges().len(), 6);
        assert_eq!(dst_backend.range_write_count(), 4);
    }

    #[tokio::test]
    async fn completed_range_copy_cleans_journal_and_refuses_final_path_resume() {
        let src_backend = MockBackend::new("s3", false);
        let dst_root = tempdir().unwrap();
        let dst_backend = LocalFsAdapter::new(dst_root.path().into(), BackendId("local".into()));
        let store_dir = tempdir().expect("jobstore tempdir");
        let job_store = Arc::new(
            JobStore::open(&store_dir.path().join("jobs.sqlite3")).expect("open jobstore"),
        );
        let job_id = JobId(41);
        job_store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-09T00:00:00Z".into(),
                updated_at: "2026-07-09T00:00:00Z".into(),
                description: "resumable copy".into(),
                retained_move: false,
                tasks: vec![PersistedTask {
                    id: TaskId(7),
                    job_id: job_id.clone(),
                    kind: TaskKind::Copy,
                    state: TaskState::Running,
                    src_backend: Some("s3".into()),
                    src_stable_id: Some("test".into()),
                    src_display_path: Some("resume.bin".into()),
                    dst_backend: Some("local".into()),
                    dst_stable_id: Some("test".into()),
                    dst_display_path: Some("resume-copy.bin".into()),
                    installed_path: None,
                    bytes_total: 0,
                    bytes_completed: 0,
                    error_message: None,
                }],
            })
            .expect("save job");

        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
        let payload = vec![42u8; total_len as usize];
        src_backend.put("resume.bin", &payload);

        let src = make_ref("s3", "resume.bin");
        let dst = make_ref("local", "resume-copy.bin");
        let resumable = ResumableTransferContext {
            job_store: Arc::clone(&job_store),
            job_id: job_id.clone(),
            entry_index: 7,
        };
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions {
                resumable: Some(&resumable),
                ..CopyRelayOptions::default()
            },
        )
        .await
        .expect("resumable chunked copy should succeed");

        let chunks = job_store
            .load_chunk_states(&job_id)
            .expect("load chunk states");
        assert!(
            chunks.is_empty(),
            "successful installation removes range state"
        );
        assert!(job_store.load_range_session(&job_id, 7).unwrap().is_none());
        // Legacy completed rows with matching checksums and source etags are not
        // evidence of stage ownership, even if the final destination matches.
        for offset in (0..total_len).step_by(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES as usize) {
            let len = (total_len - offset).min(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES);
            job_store
                .upsert_chunk_state(&iris_jobstore::repository::PersistedChunkStateRow {
                    job_id: job_id.clone(),
                    entry_index: 7,
                    offset,
                    len,
                    state: PersistedChunkState::Completed,
                    etag: Some(format!("etag-{total_len}")),
                    checksum: Some(crate::chunked::range_checksum(
                        &payload[offset as usize..(offset + len) as usize],
                    )),
                })
                .unwrap();
        }
        job_store.flush().unwrap();
        // A completed journal and byte-identical final file still do not establish
        // an owned staging object. A new attempt must conflict, never resume from it.
        let result = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions {
                resumable: Some(&resumable),
                ..CopyRelayOptions::default()
            },
        )
        .await;
        assert!(matches!(result, Err(BackendError::Conflict { .. })));
        assert_eq!(
            std::fs::read(dst_root.path().join("resume-copy.bin")).unwrap(),
            payload
        );
        assert_eq!(
            src_backend.read_ranges().len(),
            6,
            "all ranges belong to the fresh staging session"
        );
        assert_eq!(std::fs::read_dir(dst_root.path()).unwrap().count(), 1);
    }

    async fn owned_range_attempt(
        source: &MockBackend,
        destination: &LocalFsAdapter,
        dst: &ObjectRef,
        store: &Arc<JobStore>,
        control: &TransferControl,
        tx: &watch::Sender<ProgressInfo>,
        version: Option<&str>,
    ) -> Result<(), BackendError> {
        let total_len = source
            .stat(&make_ref("source", "source"))
            .await?
            .size
            .unwrap();
        copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
            src_backend: source,
            src: make_ref("source", "source"),
            dst_backend: destination,
            dst,
            on_conflict: ConflictResolution::Fail,
            total_len,
            source_identity: version.map(str::to_owned),
            requested_in_flight: 1,
            recorder: Some(ChunkStateRecorder::new(
                Arc::clone(store),
                JobId(45),
                0,
                None,
            )),
            progress_tx: tx,
            pause_rx: control.pause_receiver(),
            cancel_token: control.cancel_token(),
            retry_policy: RetryPolicy {
                max_retries: 0,
                ..RetryPolicy::default()
            },
        })
        .await
    }

    #[tokio::test]
    async fn owned_range_installed_recovery_verifies_identity_chunks_and_move() {
        for scenario in [
            "copy",
            "identity removed",
            "owner removed",
            "stage removed",
            "replacement",
            "checksum",
            "incomplete",
            "source mismatch",
            "move",
            "move replacement",
            "move checksum",
            "move verify failure",
        ] {
            let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
            let root = tempdir().unwrap();
            let db = root.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let job_id = JobId(45);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: String::new(),
                    updated_at: String::new(),
                    description: "installed range recovery".into(),
                    retained_move: false,
                    tasks: vec![],
                })
                .unwrap();
            let payload = vec![9; total_len as usize];
            let mut source = MockBackend::new("source", false);
            source.can_etag = false;
            source.put("source", &payload);
            let src = make_ref("source", "source");
            let version = source_resume_identity(&source.stat(&src).await.unwrap()).unwrap();
            let destination =
                LocalFsAdapter::new(root.path().into(), BackendId("destination".into()));
            let dst = make_ref("destination", "final");
            let control = TransferControl::new();
            let cancel = control.cancel_token();
            source.on_second_range = Some(Box::new(move || {
                cancel.cancel();
                Ok(())
            }));
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            assert!(owned_range_attempt(
                &source,
                &destination,
                &dst,
                &store,
                &control,
                &tx,
                Some(&version)
            )
            .await
            .is_err());
            source.on_second_range = None;
            let session = store.load_range_session(&job_id, 0).unwrap().unwrap();
            assert!(session.file_identity.is_some());
            let stage_path = root
                .path()
                .join(format!(".iris-range-{}", session.session_id));
            // Prepare every chunk and durable journal row, then simulate the precise
            // no-replace install boundary without a timing hook or process kill.
            let stage = destination
                .open_range_write(
                    &dst,
                    total_len,
                    &session.session_id,
                    &session.binding,
                    session.file_identity.as_deref(),
                )
                .await
                .unwrap();
            let mut expected_ranges = Vec::new();
            for offset in (0..total_len).step_by(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES as usize)
            {
                let len = (total_len - offset).min(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES);
                let bytes = payload[offset as usize..(offset + len) as usize].to_vec();
                stage
                    .write_range(
                        Box::pin(std::io::Cursor::new(bytes.clone())),
                        ByteRange {
                            offset,
                            length: Some(len),
                        },
                    )
                    .await
                    .unwrap();
                store
                    .upsert_chunk_state(&iris_jobstore::repository::PersistedChunkStateRow {
                        job_id: job_id.clone(),
                        entry_index: 0,
                        offset,
                        len,
                        state: PersistedChunkState::Completed,
                        etag: Some(format!("stage:{}", session.session_id)),
                        checksum: Some(crate::chunked::range_checksum(&bytes)),
                    })
                    .unwrap();
                expected_ranges.push((offset, len));
            }
            drop(stage);
            store
                .persist_range_chunk_checksums(&session, &expected_ranges)
                .unwrap();
            let final_path = root.path().join("final");
            assert!(!final_path.exists());
            std::fs::rename(stage_path.join("data"), &final_path).unwrap();
            let mut original = None;
            match scenario {
                "identity removed" => std::fs::remove_file(stage_path.join("identity")).unwrap(),
                "owner removed" => {
                    std::fs::remove_file(stage_path.join("identity")).unwrap();
                    std::fs::remove_file(stage_path.join("owner")).unwrap();
                }
                "stage removed" => std::fs::remove_dir_all(&stage_path).unwrap(),
                "replacement" | "move replacement" => {
                    // Keep the installed inode alive so even identical bytes/size
                    // cannot accidentally reuse the recorded identity.
                    let displaced = root.path().join("displaced");
                    std::fs::rename(&final_path, &displaced).unwrap();
                    original = Some(displaced);
                    std::fs::write(&final_path, &payload).unwrap();
                }
                "checksum" | "move checksum" => {
                    use std::io::Write;
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&final_path)
                        .unwrap();
                    file.write_all(b"corrupt").unwrap();
                }
                "incomplete" => {
                    let mut row = store.load_chunk_states(&job_id).unwrap().pop().unwrap();
                    row.state = PersistedChunkState::Pending;
                    store.upsert_chunk_state(&row).unwrap();
                    store.flush().unwrap();
                }
                "move verify failure" => source.put("source", &vec![7; total_len as usize]),
                _ => (),
            }
            // A fresh store exercises durable proof, not an in-memory session.
            drop(store);
            let store = Arc::new(JobStore::open(&db).unwrap());
            source.read_ranges.lock().unwrap().clear();
            let result = if scenario.starts_with("move") {
                let context = ResumableTransferContext {
                    job_store: Arc::clone(&store),
                    job_id: job_id.clone(),
                    entry_index: 0,
                };
                execute_copy_delete_move(
                    &source,
                    &src,
                    &destination,
                    &dst,
                    &tx,
                    MoveCopyOptions {
                        resumable: Some(&context),
                        user_requested_strong_verify: true,
                        ..MoveCopyOptions::default()
                    },
                )
                .await
                .map(|_| ())
            } else {
                owned_range_attempt(
                    &source,
                    &destination,
                    &dst,
                    &store,
                    &TransferControl::new(),
                    &tx,
                    Some(if scenario == "source mismatch" {
                        "changed"
                    } else {
                        &version
                    }),
                )
                .await
            };
            let succeeds = matches!(
                scenario,
                "copy" | "identity removed" | "owner removed" | "stage removed"
            );
            assert_eq!(result.is_ok(), succeeds, "{scenario}: {result:?}");
            if succeeds {
                assert_eq!(std::fs::read(&final_path).unwrap(), payload, "{scenario}");
                assert!(
                    store.load_range_session(&job_id, 0).unwrap().is_none(),
                    "{scenario}"
                );
                assert!(
                    store.load_chunk_states(&job_id).unwrap().is_empty(),
                    "{scenario}"
                );
                assert!(!stage_path.exists(), "{scenario}");
                if scenario == "move" {
                    assert_eq!(source.deleted_paths(), vec!["source".to_owned()]);
                    // No range reads for copying; the full read is move verification.
                    assert_eq!(source.read_ranges().len(), 1);
                    assert!(source.read_ranges()[0].is_none());
                } else {
                    assert!(
                        source.read_ranges().is_empty(),
                        "recovery reread source: {scenario}"
                    );
                }
            } else {
                assert!(source.deleted_paths().is_empty(), "{scenario}");
                assert!(source.get("source").is_some(), "{scenario}");
                if !matches!(scenario, "checksum" | "move checksum") {
                    assert_eq!(std::fs::read(&final_path).unwrap(), payload, "{scenario}");
                }
            }
            drop(original);
        }
    }

    #[tokio::test]
    async fn owned_range_restart_resume_validates_session_and_cleans_lifecycle() {
        for scenario in [
            "resume",
            "stale row",
            "stale length",
            "corrupt range",
            "corrupt earlier with later intact",
            "source mismatch",
            "destination mismatch",
            "stage replaced",
            "missing stage",
            "missing data",
            "short data",
            "partial intent",
            "partial identity",
            "empty stage",
            "canceled transition",
            "no identity",
            "lossless path",
            "concurrent",
            "concurrent source mismatch",
            "final conflict",
            "terminal failure",
        ] {
            // macOS filesystems reject non-UTF-8 path bytes, so the synthetic
            // lossy-root scenario cannot be created there. Other platforms and
            // the fail-closed adapter tests still cover that contract.
            #[cfg(target_os = "macos")]
            if scenario == "lossless path" {
                continue;
            }
            let total_len = CHUNKED_RANGE_MIN_BYTES + 1;
            let root = tempdir().unwrap();
            let destination_root = {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt;
                    if scenario == "lossless path" {
                        root.path()
                            .join(std::ffi::OsString::from_vec(b"native-\xff".to_vec()))
                    } else {
                        root.path().to_owned()
                    }
                }
                #[cfg(not(unix))]
                {
                    root.path().to_owned()
                }
            };
            std::fs::create_dir_all(&destination_root).unwrap();
            let store_dir = tempdir().unwrap();
            let db = store_dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&db).unwrap());
            let mut job = PersistedJob {
                id: JobId(45),
                state: JobState::Running,
                created_at: String::new(),
                updated_at: String::new(),
                description: "owned range".into(),
                retained_move: false,
                tasks: vec![],
            };
            store.save_job(&job).unwrap();
            let mut source = MockBackend::new("source", false);
            let payload = vec![9; total_len as usize];
            let mut changed_payload = None;
            source.put("source", &payload);
            let destination =
                LocalFsAdapter::new(destination_root.clone(), BackendId("destination".into()));
            let dst = make_ref("destination", "final");
            let control = TransferControl::new();
            let cancel_second = control.cancel_token();
            let cancel_third = control.cancel_token();
            if scenario == "corrupt earlier with later intact" {
                source.on_third_range = Some(Box::new(move || {
                    cancel_third.cancel();
                    Ok(())
                }));
            } else {
                source.on_second_range = Some(Box::new(move || {
                    cancel_second.cancel();
                    Ok(())
                }));
            }
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            assert!(owned_range_attempt(
                &source,
                &destination,
                &dst,
                &store,
                &control,
                &tx,
                Some("v1")
            )
            .await
            .is_err());
            store.flush().unwrap();
            assert_eq!(
                tx.borrow().bytes_completed,
                if scenario == "corrupt earlier with later intact" {
                    crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
                } else {
                    crate::chunked::CHUNKED_RANGE_CHUNK_BYTES
                },
                "{scenario}"
            );
            assert!(!destination_root.join("final").exists());
            let session = store.load_range_session(&job.id, 0).unwrap().unwrap();
            let stage_path = destination_root.join(format!(".iris-range-{}", session.session_id));
            assert!(stage_path.join("data").is_file());
            let rows = store.load_chunk_states(&job.id).unwrap();
            assert_eq!(
                rows.iter()
                    .filter(|row| row.state == PersistedChunkState::Completed)
                    .count(),
                if scenario == "corrupt earlier with later intact" {
                    2
                } else {
                    1
                }
            );
            drop(store);
            let store = Arc::new(JobStore::open(&db).unwrap());
            source.on_second_range = None;
            source.on_third_range = None;
            source.read_ranges.lock().unwrap().clear();
            let mut version = Some("v1");
            let mut retry_dst = dst.clone();
            let mut old_data = None;
            match scenario {
                "stale row" => {
                    let mut row = rows[0].clone();
                    row.etag = Some("stage:other-session".into());
                    store.upsert_chunk_state(&row).unwrap();
                    store.flush().unwrap();
                }
                "stale length" => {
                    let mut row = rows[0].clone();
                    row.len -= 1;
                    store.upsert_chunk_state(&row).unwrap();
                    store.flush().unwrap();
                }
                "corrupt range" | "corrupt earlier with later intact" => {
                    use std::io::Write;
                    let mut data = std::fs::OpenOptions::new()
                        .write(true)
                        .open(stage_path.join("data"))
                        .unwrap();
                    data.write_all(b"different").unwrap();
                }
                "source mismatch" => {
                    version = Some("v2");
                    changed_payload = Some(vec![7; total_len as usize]);
                    source.put("source", changed_payload.as_ref().unwrap());
                }
                "no identity" => version = None,
                "destination mismatch" => {
                    version = Some("v2");
                    retry_dst.display_path = "elsewhere".into();
                }
                "stage replaced" => {
                    // Keep the old inode alive so replacement cannot reuse it.
                    old_data = Some(std::fs::File::open(stage_path.join("data")).unwrap());
                    std::fs::remove_file(stage_path.join("data")).unwrap();
                    std::fs::write(stage_path.join("data"), &payload).unwrap();
                }
                "missing stage" => std::fs::remove_dir_all(&stage_path).unwrap(),
                "missing data" => std::fs::remove_file(stage_path.join("data")).unwrap(),
                "short data" => std::fs::OpenOptions::new()
                    .write(true)
                    .open(stage_path.join("data"))
                    .unwrap()
                    .set_len(1)
                    .unwrap(),
                "partial identity" => std::fs::write(stage_path.join("identity"), b"[").unwrap(),
                "partial intent" => {
                    std::fs::remove_file(stage_path.join("data")).unwrap();
                    std::fs::remove_file(stage_path.join("identity")).unwrap();
                    let owner = std::fs::read(stage_path.join("owner")).unwrap();
                    std::fs::write(stage_path.join("owner"), &owner[..owner.len() / 2]).unwrap();
                }
                "empty stage" => {
                    std::fs::remove_dir_all(&stage_path).unwrap();
                    std::fs::create_dir(&stage_path).unwrap();
                }
                "canceled transition" => {
                    store
                        .update_job_state(&job.id, &JobState::Canceled, "now")
                        .unwrap();
                    store.flush().unwrap();
                    assert!(!stage_path.exists());
                    assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                    assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
                    assert!(store.save_range_session(&session).is_err());
                    continue;
                }
                "final conflict" => {
                    std::fs::write(destination_root.join("final"), &payload).unwrap()
                }
                "terminal failure" => {
                    source.on_second_range = Some(Box::new(|| {
                        Err(BackendError::Unsupported {
                            operation: "terminal read failure",
                        })
                    }))
                }
                "concurrent" | "concurrent source mismatch" => {
                    if scenario == "concurrent source mismatch" {
                        version = Some("v2");
                    }
                    let owner = destination
                        .open_range_write(
                            &dst,
                            total_len,
                            &session.session_id,
                            &session.binding,
                            session.file_identity.as_deref(),
                        )
                        .await
                        .unwrap();
                    let result = owned_range_attempt(
                        &source,
                        &destination,
                        &dst,
                        &store,
                        &TransferControl::new(),
                        &tx,
                        version,
                    )
                    .await;
                    assert!(result.is_err());
                    assert!(source.read_ranges().is_empty());
                    // Job deletion must not remove a live owner's stage or its journal.
                    job.state = JobState::Canceled;
                    assert!(store.save_job(&job).is_err());
                    assert!(store.load_range_session(&job.id, 0).unwrap().is_some());
                    drop(owner);
                    store.save_job(&job).unwrap();
                    assert!(!stage_path.exists());
                    assert!(store.load_job(&job.id).unwrap().is_none());
                    continue;
                }
                _ => (),
            }
            let result = owned_range_attempt(
                &source,
                &destination,
                &retry_dst,
                &store,
                &TransferControl::new(),
                &tx,
                version,
            )
            .await;
            match scenario {
                "resume"
                | "stale row"
                | "stale length"
                | "missing stage"
                | "missing data"
                | "short data"
                | "partial intent"
                | "partial identity"
                | "empty stage"
                | "corrupt range"
                | "corrupt earlier with later intact"
                | "no identity"
                | "lossless path"
                | "source mismatch" => {
                    result.unwrap();
                    let reads = source.read_ranges();
                    assert_eq!(
                        reads.len(),
                        if matches!(
                            scenario,
                            "resume" | "lossless path" | "corrupt earlier with later intact"
                        ) {
                            2
                        } else {
                            3
                        },
                        "{scenario}"
                    );
                    if scenario == "resume" {
                        assert!(reads.iter().all(|r| r.as_ref().unwrap().offset > 0));
                    }
                    assert_eq!(
                        std::fs::read(destination_root.join("final"))
                            .unwrap()
                            .as_slice(),
                        changed_payload.as_deref().unwrap_or(&payload)
                    );
                    if scenario == "corrupt earlier with later intact" {
                        assert_eq!(
                            reads
                                .iter()
                                .filter_map(|range| range.as_ref().map(|range| range.offset))
                                .collect::<Vec<_>>(),
                            vec![0, crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2]
                        );
                    }
                    if scenario == "source mismatch" {
                        assert_eq!(
                            reads
                                .iter()
                                .filter_map(|range| range.as_ref().map(|range| range.offset))
                                .collect::<Vec<_>>(),
                            vec![
                                0,
                                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES,
                                crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2
                            ]
                        );
                    }
                    assert!(!stage_path.exists());
                    assert!(std::fs::read_dir(&destination_root).unwrap().all(|entry| {
                        !entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".iris-range-")
                    }));
                    assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                    assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
                }
                "final conflict" | "terminal failure" => {
                    assert!(result.is_err());
                    if scenario == "final conflict" {
                        assert!(matches!(result, Err(BackendError::Conflict { .. })));
                        assert_eq!(
                            std::fs::read(destination_root.join("final")).unwrap(),
                            payload
                        );
                    }
                    assert!(!stage_path.exists());
                    assert!(store.load_range_session(&job.id, 0).unwrap().is_none());
                    assert!(store.load_chunk_states(&job.id).unwrap().is_empty());
                }
                _ => {
                    assert!(result.is_err(), "{scenario}");
                    assert!(source.read_ranges().is_empty(), "{scenario}");
                    assert!(store.load_range_session(&job.id, 0).unwrap().is_some());
                    if scenario != "stage replaced" {
                        store.remove_range_session(&job.id, 0).unwrap();
                        assert!(!stage_path.exists());
                    } else {
                        assert!(
                            store.remove_range_session(&job.id, 0).is_err(),
                            "never delete an unowned replacement"
                        );
                    }
                }
            }
            drop(old_data);
        }
    }

    #[tokio::test]
    async fn multipart_completion_recovery_never_confuses_conflict_cleanup_with_success() {
        // Cover conflict cleanup after success, retry, cancellation and crash,
        // plus lost-response recovery for an upload without a known conflict.
        let no_retries = RetryPolicy {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };
        for scenario in [
            "abort",
            "abort failure",
            "abort retries",
            "interrupted abort",
            "canceled abort",
            "lost completion",
        ] {
            let mut src_backend = MockBackend::new("s3:source", false);
            // This test covers multipart recovery independently of S3 move capability.
            src_backend.can_etag = false;
            let mut dst_backend = MockBackend::new("s3-multipart:destination", false);
            let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
            src_backend.put("source.bin", &vec![1; total_len as usize]);
            if scenario == "lost completion" {
                dst_backend.multipart_interrupt_after_completion = true;
            } else {
                dst_backend.multipart_competing_data = Some(vec![2; total_len as usize]);
            }
            if matches!(scenario, "abort failure" | "abort retries") {
                dst_backend.fail_next_aborts(1);
            } else if matches!(scenario, "interrupted abort" | "canceled abort") {
                dst_backend
                    .multipart_interrupt_after_abort
                    .store(1, Ordering::Relaxed);
            }
            let src = make_ref("s3:source", "source.bin");
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            let dir = tempdir().unwrap();
            let path = dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&path).unwrap());
            let job_id = JobId(44);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "conditional completion recovery".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let control = TransferControl::new();
            {
                let context = ResumableTransferContext {
                    job_store: Arc::clone(&store),
                    job_id: job_id.clone(),
                    entry_index: 0,
                };
                let transfer = execute_copy_delete_move(
                    &src_backend,
                    &src,
                    &dst_backend,
                    &dst,
                    &tx,
                    MoveCopyOptions {
                        control: (scenario == "canceled abort").then_some(&control),
                        retry_policy: (scenario == "abort failure").then_some(&no_retries),
                        resumable: Some(&context),
                        ..MoveCopyOptions::default()
                    },
                );
                tokio::pin!(transfer);
                if matches!(
                    scenario,
                    "interrupted abort" | "canceled abort" | "lost completion"
                ) {
                    tokio::select! {
                        result = &mut transfer => panic!("expected interruption, got {result:?}"),
                        () = async {
                            tokio::time::timeout(
                                Duration::from_secs(5),
                                dst_backend.multipart_interrupted.notified(),
                            )
                            .await
                            .expect("multipart operation did not reach its interruption point");
                        } => {},
                    }
                    if scenario == "canceled abort" {
                        control.cancel();
                        assert!(matches!(
                            transfer.await,
                            Err(BackendError::Internal(error)) if error.to_string() == "transfer canceled"
                        ));
                    }
                    // The other interruptions model exit after the remote side effect,
                    // before the local record can be removed.
                } else {
                    assert!(matches!(transfer.await, Err(BackendError::Conflict { .. })));
                }
            }
            assert!(src_backend.deleted_paths().is_empty());
            assert!(
                dst_backend.multipart_uploads.lock().unwrap().is_empty()
                    || scenario == "abort failure"
            );
            drop(store);
            let store = Arc::new(JobStore::open(&path).unwrap());
            let record = store.load_multipart_upload(&job_id, 0).unwrap();
            if matches!(scenario, "abort" | "abort retries") {
                assert!(record.is_none());
                if scenario == "abort retries" {
                    assert_eq!(dst_backend.abort_call_count(), 2);
                }
                continue;
            }
            assert_eq!(
                record.unwrap().cleanup_pending,
                scenario != "lost completion"
            );
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            let result = execute_copy_delete_move(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    resumable: Some(&context),
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            if scenario == "lost completion" {
                assert!(matches!(
                    result,
                    Err(BackendError::Unsupported {
                        operation: "move source without conditional revision removal"
                    })
                ));
                assert!(src_backend.deleted_paths().is_empty());
                assert_eq!(
                    src_backend.get("source.bin"),
                    Some(vec![1; total_len as usize])
                );
                assert_eq!(
                    dst_backend.get("destination.bin"),
                    Some(vec![1; total_len as usize])
                );
            } else {
                assert!(matches!(result, Err(BackendError::Conflict { .. })));
                assert!(
                    src_backend.deleted_paths().is_empty(),
                    "conflict must not reach source deletion"
                );
                assert_eq!(
                    src_backend.get("source.bin"),
                    Some(vec![1; total_len as usize])
                );
                assert_eq!(
                    dst_backend.get("destination.bin"),
                    Some(vec![2; total_len as usize])
                );
                assert_eq!(dst_backend.abort_call_count(), 2);
            }
            assert_eq!(dst_backend.created_multipart_uploads(), 1);
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
            assert!(dst_backend.multipart_uploads.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn multipart_recovery_abort_retry_preserves_untagged_source() {
        let mut source = MockBackend::new("s3:source", false);
        // This test covers multipart recovery independently of S3 move capability.
        source.can_etag = false;
        let destination = MockBackend::new("s3-multipart:destination", false);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
        let contents = vec![7; total_len as usize];
        source.put("source.bin", &contents);
        destination.put("destination.bin", &contents);
        destination.fail_next_completes(2);
        destination.fail_next_aborts(1);

        let directory = tempdir().unwrap();
        let path = directory.path().join("jobs.sqlite3");
        let store = Arc::new(JobStore::open(&path).unwrap());
        let job_id = JobId(96);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "multipart recovery abort retry".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let (progress_tx, _progress_rx) =
            watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id: job_id.clone(),
            entry_index: 0,
        };
        let retry_policy = RetryPolicy {
            max_retries: 1,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };

        let result = execute_copy_delete_move(
            &source,
            &make_ref("s3:source", "source.bin"),
            &destination,
            &make_ref("s3-multipart:destination", "destination.bin"),
            &progress_tx,
            MoveCopyOptions {
                retry_policy: Some(&retry_policy),
                resumable: Some(&context),
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(BackendError::Unsupported {
                operation: "move source without conditional revision removal"
            })
        ));

        assert_eq!(destination.abort_call_count(), 2);
        assert_eq!(destination.created_multipart_uploads(), 1);
        assert_eq!(destination.get("destination.bin"), Some(contents.clone()));
        assert!(source.deleted_paths().is_empty());
        assert_eq!(source.get("source.bin"), Some(contents));
        assert!(destination.multipart_uploads.lock().unwrap().is_empty());
        assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
    }

    #[tokio::test]
    async fn multipart_list_error_verifies_content_before_recovery() {
        use iris_jobstore::repository::PersistedMultipartUpload;
        async fn setup_list_store(
            dst_bytes: &[u8],
            fail_dst_reads: u32,
        ) -> (
            tempfile::TempDir,
            MockBackend,
            MockBackend,
            Arc<JobStore>,
            JobId,
        ) {
            let src_backend = MockBackend::new("s3:source", false);
            let dst_backend = MockBackend::new("s3-multipart:destination", false);
            src_backend.put("source.bin", b"abc");
            dst_backend.put("destination.bin", dst_bytes);
            if fail_dst_reads > 0 {
                dst_backend.fail_next_reads(fail_dst_reads);
            }
            let dir = tempdir().unwrap();
            let path = dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&path).unwrap());
            let job_id = JobId(91);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "list recovery".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            // A valid record whose remote upload is gone forces the
            // ListParts-error recovery path on the next resume.
            store
                .save_multipart_upload(&PersistedMultipartUpload {
                    job_id: job_id.clone(),
                    entry_index: 0,
                    destination_backend: "s3-multipart:destination".into(),
                    destination_path: "destination.bin".into(),
                    source_identity: Some("source-etag".into()),
                    upload_id: "missing-upload".into(),
                    total_len: 3,
                    part_size: 2,
                    cleanup_pending: false,
                })
                .unwrap();
            (dir, src_backend, dst_backend, store, job_id)
        }
        async fn run_list_copy(
            src_backend: &MockBackend,
            dst_backend: &MockBackend,
            store: &Arc<JobStore>,
            job_id: &JobId,
        ) -> Result<(), BackendError> {
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(3), false));
            let (_pause_tx, pause_rx) = watch::channel(false);
            copy_chunked_to_multipart(MultipartCopyRequest {
                src_backend,
                src: make_ref("s3:source", "source.bin"),
                dst_backend,
                dst: &make_ref("s3-multipart:destination", "destination.bin"),
                on_conflict: ConflictResolution::Fail,
                total_len: 3,
                part_size: 2,
                source_identity: Some("source-etag".into()),
                requested_in_flight: 1,
                job_store: Arc::clone(store),
                job_id: job_id.clone(),
                entry_index: 0,
                progress_tx: &tx,
                retry: ChunkRetryControls {
                    policy: RetryPolicy {
                        max_retries: 0,
                        initial_delay: Duration::ZERO,
                        max_delay: Duration::ZERO,
                        backoff_factor: 2.0,
                    },
                    pause_rx,
                    cancel_token: CancellationToken::new(),
                },
            })
            .await
        }
        // A missing upload plus same-size competing bytes must never recover
        // as success.
        {
            let (_dir, src, dst, store, job_id) = setup_list_store(b"xyz", 0).await;
            let result = run_list_copy(&src, &dst, &store, &job_id).await;
            assert!(
                matches!(result, Err(BackendError::Conflict { .. })),
                "same-size competitor must conflict, got {result:?}"
            );
            assert_eq!(dst.get("destination.bin"), Some(b"xyz".to_vec()));
        }
        // A transient ListParts failure is not evidence the upload disappeared;
        // keep the persisted session instead of creating an orphan replacement.
        {
            let (_dir, src, dst, store, job_id) = setup_list_store(b"xyz", 0).await;
            let session = dst
                .create_multipart_upload(
                    &make_ref("s3-multipart:destination", "destination.bin"),
                    ConflictResolution::Fail,
                )
                .await
                .unwrap();
            store
                .save_multipart_upload(&PersistedMultipartUpload {
                    job_id: job_id.clone(),
                    entry_index: 0,
                    destination_backend: "s3-multipart:destination".into(),
                    destination_path: "destination.bin".into(),
                    source_identity: Some("source-etag".into()),
                    upload_id: session.upload_id.clone(),
                    total_len: 3,
                    part_size: 2,
                    cleanup_pending: false,
                })
                .unwrap();
            dst.fail_next_lists(1);
            let result = run_list_copy(&src, &dst, &store, &job_id).await;
            assert!(matches!(result, Err(BackendError::Network(_))));
            assert_eq!(dst.created_multipart_uploads(), 1);
            assert_eq!(
                store
                    .load_multipart_upload(&job_id, 0)
                    .unwrap()
                    .unwrap()
                    .upload_id,
                session.upload_id
            );
            assert!(dst.list_multipart_parts(&session).await.is_ok());
        }
        // Byte-identical destination recovers a lost response.
        {
            let (_dir, src, dst, store, job_id) = setup_list_store(b"abc", 0).await;
            run_list_copy(&src, &dst, &store, &job_id)
                .await
                .expect("exact content must recover");
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
            assert_eq!(dst.get("destination.bin"), Some(b"abc".to_vec()));
        }
        // An unverifiable destination must not report success.
        {
            let (_dir, src, dst, store, job_id) = setup_list_store(b"abc", 1).await;
            let result = run_list_copy(&src, &dst, &store, &job_id).await;
            assert!(result.is_err(), "unverifiable destination must not succeed");
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn cancel_during_multipart_recovery_probes_keeps_the_journal() {
        use iris_jobstore::repository::PersistedMultipartUpload;

        let no_retries = RetryPolicy {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            backoff_factor: 2.0,
        };
        for scenario in [
            "missing-session verification",
            "completion verification",
            "completion list",
        ] {
            let source = MockBackend::new("s3:source", false);
            source.put("source.bin", b"abc");
            let mut destination = MockBackend::new("s3-multipart:destination", false);
            destination.put("destination.bin", b"abc");
            let directory = tempdir().unwrap();
            let store = Arc::new(JobStore::open(&directory.path().join("jobs.sqlite3")).unwrap());
            let job_id = JobId(match scenario {
                "missing-session verification" => 94,
                "completion verification" => 95,
                _ => 96,
            });
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "cancellable multipart recovery probe".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            let destination_ref = make_ref("s3-multipart:destination", "destination.bin");
            let session = if scenario == "missing-session verification" {
                MultipartUploadSession {
                    upload_id: "missing-upload".into(),
                    destination: destination_ref.clone(),
                }
            } else {
                destination
                    .create_multipart_upload(&destination_ref, ConflictResolution::Overwrite)
                    .await
                    .unwrap()
            };
            store
                .save_multipart_upload(&PersistedMultipartUpload {
                    job_id: job_id.clone(),
                    entry_index: 0,
                    destination_backend: "s3-multipart:destination".into(),
                    destination_path: "destination.bin".into(),
                    source_identity: Some("source-etag".into()),
                    upload_id: session.upload_id.clone(),
                    total_len: 3,
                    part_size: 2,
                    cleanup_pending: false,
                })
                .unwrap();
            if scenario != "missing-session verification" {
                destination.fail_next_completes(1);
            }

            let gate = Arc::new(VerificationReadGate {
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                cancel_on_finish: None,
            });
            if scenario == "completion list" {
                destination.multipart_list_gate_at = Some((1, Arc::clone(&gate)));
            } else {
                destination.verification_read_gate = Some(Arc::clone(&gate));
            }
            let control = TransferControl::new();
            let (progress_tx, _progress_rx) =
                watch::channel(ProgressInfo::single_file(0, Some(3), false));
            let transfer = copy_chunked_to_multipart(MultipartCopyRequest {
                src_backend: &source,
                src: make_ref("s3:source", "source.bin"),
                dst_backend: &destination,
                dst: &destination_ref,
                on_conflict: ConflictResolution::Overwrite,
                total_len: 3,
                part_size: 2,
                source_identity: Some("source-etag".into()),
                requested_in_flight: 1,
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
                progress_tx: &progress_tx,
                retry: ChunkRetryControls {
                    policy: no_retries.clone(),
                    pause_rx: control.pause_receiver(),
                    cancel_token: control.cancel_token(),
                },
            });
            tokio::pin!(transfer);
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    () = gate.started.notified() => {},
                    result = &mut transfer => panic!("{scenario} transfer ended before probe: {result:?}"),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{scenario} recovery probe did not start"));
            control.cancel();
            let error = tokio::time::timeout(Duration::from_secs(2), &mut transfer)
                .await
                .expect("canceled recovery probe did not stop")
                .expect_err("cancellation must not report success");
            assert!(
                matches!(&error, BackendError::Internal(error) if error.to_string() == "transfer canceled"),
                "expected cancellation, got {error:?}"
            );
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
            assert_eq!(source.deleted_paths(), Vec::<String>::new());
            assert_eq!(destination.get("destination.bin"), Some(b"abc".to_vec()));
            if scenario != "missing-session verification" {
                assert!(destination.list_multipart_parts(&session).await.is_ok());
            }
        }
    }

    #[tokio::test]
    async fn multipart_move_never_deletes_source_without_byte_identical_recovery() {
        // A same-size competitor behind a completion error must keep the source.
        {
            let mut src_backend = MockBackend::new("s3:source", false);
            src_backend.can_etag = false;
            let dst_backend = MockBackend::new("s3-multipart:destination", false);
            let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
            src_backend.put("source.bin", &vec![1; total_len as usize]);
            dst_backend.put("destination.bin", &vec![2; total_len as usize]);
            dst_backend.fail_next_completes(1);
            let src = make_ref("s3:source", "source.bin");
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            let dir = tempdir().unwrap();
            let path = dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&path).unwrap());
            let job_id = JobId(93);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "move competitor".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            let no_retries = RetryPolicy {
                max_retries: 0,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
                backoff_factor: 2.0,
            };
            let result = execute_copy_delete_move(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    resumable: Some(&context),
                    retry_policy: Some(&no_retries),
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            assert!(result.is_err(), "competitor must not move, got {result:?}");
            assert!(
                src_backend.deleted_paths().is_empty(),
                "competitor must not delete the source"
            );
            assert_eq!(
                dst_backend.get("destination.bin"),
                Some(vec![2; total_len as usize])
            );
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
            assert_eq!(dst_backend.multipart_uploads.lock().unwrap().len(), 1);
        }
        // Byte-identical destination behind a completion error is safe only
        // after aborting the still-live upload.

        {
            let mut src_backend = MockBackend::new("s3:source", false);
            src_backend.can_etag = false;
            let dst_backend = MockBackend::new("s3-multipart:destination", false);
            let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
            src_backend.put("source.bin", &vec![1; total_len as usize]);
            dst_backend.put("destination.bin", &vec![1; total_len as usize]);
            dst_backend.fail_next_completes(1);
            let src = make_ref("s3:source", "source.bin");
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            let dir = tempdir().unwrap();
            let path = dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&path).unwrap());
            let job_id = JobId(94);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "move exact".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            let no_retries = RetryPolicy {
                max_retries: 0,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
                backoff_factor: 2.0,
            };
            let result = execute_copy_delete_move(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    resumable: Some(&context),
                    retry_policy: Some(&no_retries),
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            assert!(matches!(
                result,
                Err(BackendError::Unsupported {
                    operation: "move source without conditional revision removal"
                })
            ));
            assert!(src_backend.deleted_paths().is_empty());
            assert!(src_backend.get("source.bin").is_some());
            assert_eq!(dst_backend.abort_call_count(), 1);
            assert!(dst_backend.multipart_uploads.lock().unwrap().is_empty());
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_none());
        }
        // If cleanup of a live upload fails, neither the source nor journal
        // can be discarded even though matching bytes already exist.
        {
            let mut src_backend = MockBackend::new("s3:source", false);
            src_backend.can_etag = false;
            let dst_backend = MockBackend::new("s3-multipart:destination", false);
            let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES;
            src_backend.put("source.bin", &vec![1; total_len as usize]);
            dst_backend.put("destination.bin", &vec![1; total_len as usize]);
            dst_backend.fail_next_completes(1);
            dst_backend.fail_next_aborts(1);
            let src = make_ref("s3:source", "source.bin");
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            let dir = tempdir().unwrap();
            let path = dir.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&path).unwrap());
            let job_id = JobId(95);
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "move cleanup failure".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            let (tx, _rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let context = ResumableTransferContext {
                job_store: Arc::clone(&store),
                job_id: job_id.clone(),
                entry_index: 0,
            };
            let no_retries = RetryPolicy {
                max_retries: 0,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
                backoff_factor: 2.0,
            };
            let result = execute_copy_delete_move(
                &src_backend,
                &src,
                &dst_backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    resumable: Some(&context),
                    retry_policy: Some(&no_retries),
                    ..MoveCopyOptions::default()
                },
            )
            .await;
            assert!(matches!(result, Err(BackendError::Network(_))));
            assert!(src_backend.deleted_paths().is_empty());
            assert!(store.load_multipart_upload(&job_id, 0).unwrap().is_some());
            assert_eq!(dst_backend.multipart_uploads.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn local_relay_overwrites_s3_like_destination_across_multipart_threshold() {
        let root = tempdir().unwrap();
        let source = LocalFsAdapter::new(root.path().into(), BackendId("local-src".into()));
        let src = make_ref("local-src", "source");
        let mut destination = MockBackend::new("s3-multipart:destination", false);
        destination.expect_overwrite = true;
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        let other = make_ref("s3-multipart:destination", "other.bin");
        destination.put(&other.display_path, b"unrelated destination");
        let store = Arc::new(JobStore::open(&root.path().join("jobs.sqlite3")).unwrap());
        let job_id = JobId(1);
        store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "multipart overwrite".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .unwrap();
        let context = ResumableTransferContext {
            job_store: Arc::clone(&store),
            job_id,
            entry_index: 0,
        };
        let retry = RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        };
        let options = CopyRelayOptions {
            on_conflict: ConflictResolution::Overwrite,
            resumable: Some(&context),
            retry_policy: Some(&retry),
            ..CopyRelayOptions::default()
        };
        for total_len in [CHUNKED_RANGE_MIN_BYTES - 1, CHUNKED_RANGE_MIN_BYTES] {
            let payload: Vec<_> = (0..total_len).map(|i| (i % 251) as u8).collect();
            fs::write(root.path().join("source"), &payload)
                .await
                .unwrap();
            let old = vec![0xa5; total_len as usize + 37];
            destination.put(&dst.display_path, &old);
            let (tx, rx) = watch::channel(ProgressInfo::single_file(0, Some(total_len), false));
            let copy = |target, on_conflict| {
                client_relay_copy(
                    &source,
                    &src,
                    &destination,
                    target,
                    &tx,
                    CopyRelayOptions {
                        on_conflict,
                        ..options.clone()
                    },
                )
            };
            let multipart = total_len == CHUNKED_RANGE_MIN_BYTES;
            if multipart {
                destination.fail_next_completes(1);
                assert!(
                    matches!(copy(&dst, ConflictResolution::Overwrite).await, Err(BackendError::Network(detail)) if detail.message == "injected multipart complete failure")
                );
                assert_eq!(rx.borrow().files_completed, 0);
                assert_eq!(
                    destination.get(&dst.display_path).as_deref(),
                    Some(old.as_slice())
                );
                assert!(store
                    .load_multipart_upload(&context.job_id, 0)
                    .unwrap()
                    .is_some());
                assert_eq!(destination.created_multipart_uploads(), 1);

                // Reusing the same journal entry must not let a copy to another
                // exact key finish the pending overwrite at the original key.
                for on_conflict in [ConflictResolution::Overwrite, ConflictResolution::Fail] {
                    assert!(
                        matches!(copy(&other, on_conflict).await, Err(BackendError::Conflict { object }) if object.display_path == other.display_path)
                    );
                }
                assert_eq!(
                    destination.get(&dst.display_path).as_deref(),
                    Some(old.as_slice())
                );
            }
            let result = copy(&dst, ConflictResolution::Overwrite).await.unwrap();
            assert_eq!(result.bytes_transferred, total_len);
            assert_eq!(rx.borrow().files_completed, 1);
            assert_eq!(destination.get(&dst.display_path), Some(payload));
            assert_eq!(
                destination.get(&other.display_path).as_deref(),
                Some(b"unrelated destination".as_slice())
            );
            assert_eq!(destination.stream_write_count(), 1);
            assert_eq!(
                destination.created_multipart_uploads(),
                u32::from(multipart)
            );
            assert!(store
                .load_multipart_upload(&context.job_id, 0)
                .unwrap()
                .is_none());
        }
    }

    struct StaleMultipartFixture {
        _directory: tempfile::TempDir,
        source: MockBackend,
        destination: MockBackend,
        store: Arc<JobStore>,
        job_id: JobId,
        stale: MultipartUploadSession,
    }

    impl StaleMultipartFixture {
        async fn new(job_id: JobId) -> Self {
            let source = MockBackend::new("s3:source", false);
            source.put("source.bin", b"new");
            let destination = MockBackend::new("s3-multipart:destination", false);
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            let stale = destination
                .create_multipart_upload(&dst, ConflictResolution::Overwrite)
                .await
                .unwrap();
            destination
                .upload_multipart_part(&stale, 1, Arc::from(&b"ol"[..]))
                .await
                .unwrap();

            let directory = tempdir().unwrap();
            let database = directory.path().join("jobs.sqlite3");
            let store = Arc::new(JobStore::open(&database).unwrap());
            store
                .save_job(&PersistedJob {
                    id: job_id.clone(),
                    state: JobState::Running,
                    created_at: "2026-07-10T00:00:00Z".into(),
                    updated_at: "2026-07-10T00:00:00Z".into(),
                    description: "stale multipart retirement".into(),
                    retained_move: false,
                    tasks: Vec::new(),
                })
                .unwrap();
            store
                .save_multipart_upload(&PersistedMultipartUpload {
                    job_id: job_id.clone(),
                    entry_index: 0,
                    destination_backend: "s3-multipart:destination".into(),
                    destination_path: "destination.bin".into(),
                    source_identity: Some("source-v1".into()),
                    upload_id: stale.upload_id.clone(),
                    total_len: 3,
                    part_size: 2,
                    cleanup_pending: false,
                })
                .unwrap();

            Self {
                _directory: directory,
                source,
                destination,
                store,
                job_id,
                stale,
            }
        }

        fn journaled_upload(&self) -> Option<PersistedMultipartUpload> {
            self.store.load_multipart_upload(&self.job_id, 0).unwrap()
        }

        async fn stream_copy(
            &self,
            dst: &ObjectRef,
            entry_index: u64,
            control: Option<&TransferControl>,
        ) -> Result<(), BackendError> {
            let (progress_tx, _progress_rx) =
                watch::channel(ProgressInfo::single_file(0, Some(3), false));
            client_relay_copy(
                &self.source,
                &make_ref("s3:source", "source.bin"),
                &self.destination,
                dst,
                &progress_tx,
                CopyRelayOptions {
                    on_conflict: ConflictResolution::Overwrite,
                    control,
                    resumable: Some(&ResumableTransferContext {
                        job_store: Arc::clone(&self.store),
                        job_id: self.job_id.clone(),
                        entry_index,
                    }),
                    retry_policy: Some(&RetryPolicy {
                        max_retries: 0,
                        ..RetryPolicy::default()
                    }),
                },
            )
            .await
            .map(|_| ())
        }

        async fn copy(
            &self,
            max_retries: u32,
            cancel_token: tokio_util::sync::CancellationToken,
        ) -> Result<(), BackendError> {
            let (progress_tx, _progress_rx) =
                watch::channel(ProgressInfo::single_file(0, Some(3), false));
            let (_pause_tx, pause_rx) = watch::channel(false);
            let src = make_ref("s3:source", "source.bin");
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            copy_chunked_to_multipart(MultipartCopyRequest {
                src_backend: &self.source,
                src,
                dst_backend: &self.destination,
                dst: &dst,
                on_conflict: ConflictResolution::Overwrite,
                total_len: 3,
                part_size: 2,
                source_identity: Some("source-v2".into()),
                requested_in_flight: 1,
                job_store: Arc::clone(&self.store),
                job_id: self.job_id.clone(),
                entry_index: 0,
                progress_tx: &progress_tx,
                retry: ChunkRetryControls {
                    policy: RetryPolicy {
                        max_retries,
                        initial_delay: Duration::ZERO,
                        max_delay: Duration::ZERO,
                        backoff_factor: 2.0,
                    },
                    pause_rx,
                    cancel_token,
                },
            })
            .await
        }
    }

    #[tokio::test]
    async fn stream_fallback_retires_stale_multipart_before_writing() {
        let fixture = StaleMultipartFixture::new(JobId(93)).await;
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        fixture.destination.put("destination.bin", b"old");
        fixture.destination.fail_next_aborts(1);

        assert!(matches!(
            fixture.stream_copy(&dst, 0, None).await,
            Err(BackendError::Network(_))
        ));
        assert_eq!(fixture.destination.abort_call_count(), 1);
        assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"old".to_vec())
        );
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id
        );

        fixture.stream_copy(&dst, 0, None).await.unwrap();
        assert_eq!(fixture.destination.abort_call_count(), 2);
        assert_eq!(fixture.destination.created_multipart_uploads(), 1);
        assert_eq!(fixture.destination.stream_write_count(), 1);
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"new".to_vec())
        );
        assert!(fixture.journaled_upload().is_none());
    }

    #[tokio::test]
    async fn stream_fallback_checks_exact_entry_and_destination_binding() {
        let fixture = StaleMultipartFixture::new(JobId(93)).await;
        let other_path = make_ref("s3-multipart:destination", "other.bin");
        let other_backend = make_ref("s3-multipart:other", "destination.bin");
        for dst in [&other_path, &other_backend] {
            assert!(matches!(
                fixture.stream_copy(dst, 0, None).await,
                Err(BackendError::Conflict { .. })
            ));
        }
        assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());

        fixture.stream_copy(&other_path, 1, None).await.unwrap();
        assert_eq!(fixture.destination.get("other.bin"), Some(b"new".to_vec()));
        assert_eq!(fixture.destination.abort_call_count(), 0);
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id
        );
    }

    #[tokio::test]
    async fn stream_fallback_does_not_overwrite_a_pending_multipart_conflict() {
        let fixture = StaleMultipartFixture::new(JobId(93)).await;
        let dst = make_ref("s3-multipart:destination", "destination.bin");
        fixture.destination.put("destination.bin", b"old");
        let mut upload = fixture.journaled_upload().unwrap();
        upload.cleanup_pending = true;
        fixture.store.save_multipart_upload(&upload).unwrap();
        fixture.destination.fail_next_aborts(1);

        assert!(matches!(
            fixture.stream_copy(&dst, 0, None).await,
            Err(BackendError::Conflict { .. })
        ));
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id
        );

        assert!(matches!(
            fixture.stream_copy(&dst, 0, None).await,
            Err(BackendError::Conflict { .. })
        ));
        assert_eq!(fixture.destination.abort_call_count(), 2);
        assert!(fixture.journaled_upload().is_none());
        assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"old".to_vec())
        );
    }

    #[tokio::test]
    async fn stale_multipart_session_stays_journaled_until_abort_succeeds() {
        let fixture = StaleMultipartFixture::new(JobId(93)).await;
        fixture.destination.fail_next_aborts(1);
        assert!(matches!(
            fixture
                .copy(0, tokio_util::sync::CancellationToken::new())
                .await,
            Err(BackendError::Network(_))
        ));
        assert_eq!(fixture.destination.created_multipart_uploads(), 1);
        assert_eq!(fixture.destination.abort_call_count(), 1);
        assert!(fixture.source.read_ranges().is_empty());
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id
        );
        assert_eq!(
            fixture
                .destination
                .list_multipart_parts(&fixture.stale)
                .await
                .unwrap()[0]
                .size,
            2,
            "stale bytes remain owned until the upload is confirmed aborted"
        );

        fixture
            .destination
            .abort_multipart_upload(&fixture.stale)
            .await
            .expect("simulate remote abort succeeding before a crash");
        assert_eq!(
            fixture.journaled_upload().unwrap().upload_id,
            fixture.stale.upload_id,
            "the old upload ID remains durable until cleanup is observed"
        );
        fixture
            .copy(0, tokio_util::sync::CancellationToken::new())
            .await
            .expect("retry proceeds after stale session absence is confirmed");
        assert_eq!(fixture.destination.created_multipart_uploads(), 2);
        assert_eq!(fixture.destination.abort_call_count(), 3);
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"new".to_vec())
        );
        assert!(fixture
            .destination
            .multipart_uploads
            .lock()
            .unwrap()
            .is_empty());
        assert!(fixture.journaled_upload().is_none());
    }

    #[tokio::test]
    async fn stale_multipart_abort_retries_transient_errors() {
        let fixture = StaleMultipartFixture::new(JobId(94)).await;
        fixture.destination.fail_next_aborts(1);

        fixture
            .copy(1, tokio_util::sync::CancellationToken::new())
            .await
            .expect("abort retries once before replacing the stale session");

        assert_eq!(fixture.destination.abort_call_count(), 2);
        assert_eq!(fixture.destination.created_multipart_uploads(), 2);
        assert_eq!(
            fixture.destination.get("destination.bin"),
            Some(b"new".to_vec())
        );
        assert!(fixture.journaled_upload().is_none());
    }

    #[tokio::test]
    async fn cancellation_interrupts_stale_multipart_abort_without_replacement() {
        for stream_fallback in [false, true] {
            let fixture = StaleMultipartFixture::new(JobId(95)).await;
            let dst = make_ref("s3-multipart:destination", "destination.bin");
            fixture
                .destination
                .multipart_interrupt_after_abort
                .store(1, Ordering::Relaxed);
            let control = TransferControl::new();
            let transfer = async {
                if stream_fallback {
                    fixture.stream_copy(&dst, 0, Some(&control)).await
                } else {
                    fixture.copy(1, control.cancel_token()).await
                }
            };
            tokio::pin!(transfer);
            tokio::select! {
                result = &mut transfer => panic!("expected the stalled abort, got {result:?}"),
                result = tokio::time::timeout(
                    Duration::from_secs(5),
                    fixture.destination.multipart_interrupted.notified(),
                ) => result.expect("abort did not reach its interruption point"),
            }
            control.cancel();

            assert!(matches!(
                transfer.await,
                Err(BackendError::Internal(error)) if error.to_string() == "transfer canceled"
            ));
            assert_eq!(fixture.destination.abort_call_count(), 1);
            assert_eq!(fixture.destination.created_multipart_uploads(), 1);
            assert!(fixture.source.read_ranges().is_empty());
            assert!(fixture.destination.write_lengths.lock().unwrap().is_empty());
            assert!(fixture
                .destination
                .multipart_uploads
                .lock()
                .unwrap()
                .is_empty());
            assert_eq!(
                fixture.journaled_upload().unwrap().upload_id,
                fixture.stale.upload_id,
                "canceling must retain the cleanup handle"
            );

            if stream_fallback {
                fixture.stream_copy(&dst, 0, None).await
            } else {
                fixture.copy(0, CancellationToken::new()).await
            }
            .expect("the resumed retry resolves the already-aborted upload as NotFound");
            assert_eq!(fixture.destination.abort_call_count(), 2);
            assert_eq!(
                fixture.destination.created_multipart_uploads(),
                if stream_fallback { 1 } else { 2 }
            );
            assert_eq!(
                fixture.destination.get("destination.bin"),
                Some(b"new".to_vec())
            );
            assert!(fixture.journaled_upload().is_none());
        }
    }

    #[tokio::test]
    async fn multipart_copy_resumes_remote_parts_after_jobstore_reopen() {
        let src_backend = MockBackend::new("s3:multipart-source", false);
        let dst_backend = MockBackend::new("s3-multipart:destination", false);
        let store_dir = tempdir().expect("jobstore tempdir");
        let db_path = store_dir.path().join("jobs.sqlite3");
        let job_id = JobId(43);
        let total_len = crate::chunked::CHUNKED_RANGE_MIN_BYTES + 1;
        let payload = (0..total_len)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        src_backend.put("resume-upload.bin", &payload);
        let src = make_ref("s3:multipart-source", "resume-upload.bin");
        let dst = make_ref("s3-multipart:destination", "uploaded.bin");
        let (tx, _rx) = watch::channel(ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total: None,
        });

        let first_store = Arc::new(JobStore::open(&db_path).expect("open first jobstore"));
        first_store
            .save_job(&PersistedJob {
                id: job_id.clone(),
                state: JobState::Running,
                created_at: "2026-07-10T00:00:00Z".into(),
                updated_at: "2026-07-10T00:00:00Z".into(),
                description: "resumable multipart copy".into(),
                retained_move: false,
                tasks: Vec::new(),
            })
            .expect("save multipart job");
        let first_context = ResumableTransferContext {
            job_store: Arc::clone(&first_store),
            job_id: job_id.clone(),
            entry_index: 9,
        };
        dst_backend.fail_multipart_after_successes(1);
        let first_result = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions {
                resumable: Some(&first_context),
                ..CopyRelayOptions::default()
            },
        )
        .await;
        assert!(first_result.is_err());
        assert!(first_store
            .load_multipart_upload(&job_id, 9)
            .expect("load interrupted upload")
            .is_some());
        drop(first_context);
        drop(first_store);

        dst_backend.fail_multipart_after_successes(u32::MAX);
        let resumed_store = Arc::new(JobStore::open(&db_path).expect("reopen jobstore"));
        let resumed_context = ResumableTransferContext {
            job_store: Arc::clone(&resumed_store),
            job_id: job_id.clone(),
            entry_index: 9,
        };
        let resumed = client_relay_copy(
            &src_backend,
            &src,
            &dst_backend,
            &dst,
            &tx,
            CopyRelayOptions {
                resumable: Some(&resumed_context),
                ..CopyRelayOptions::default()
            },
        )
        .await
        .expect("multipart upload should resume");

        assert_eq!(resumed.bytes_transferred, total_len);
        assert_eq!(dst_backend.get("uploaded.bin"), Some(payload));
        assert_eq!(dst_backend.created_multipart_uploads(), 1);
        assert!(resumed_store
            .load_multipart_upload(&job_id, 9)
            .expect("load completed upload")
            .is_none());
    }

    // Synthetic integrated Move cancellation against the real S3Adapter.
    // Blocks the first UploadPartCopy response, cancels with the real
    // TransferControl, then asserts no later part/complete, abort, no source
    // delete, and pin release. Uses only synthetic mock HTTP (no live S3).
    #[tokio::test]
    async fn s3_server_move_cancel_during_part_aborts_without_completing_or_deleting() {
        use iris_backends::s3::test_support::pinned_move_cancel;

        const VERSION: &str = "move-version-1";
        // COPY_PART_MAX_BYTES + 1 forces a two-part pinned multipart copy
        // (>5 GB CopyObject limit) so cancelling during part 1 can prove
        // part 2 is never issued.
        const SIZE: u64 = 5 * 1024 * 1024 * 1024 + 1;

        // Wrapper observes pin lifecycle; S3 release itself is a no-op
        // in-memory version binding, so the executor's call is the signal.
        struct S3PinObserver {
            inner: Arc<iris_backends::s3::adapter::S3Adapter>,
            release_calls: AtomicU32,
            delete_calls: AtomicU32,
        }

        #[async_trait]
        impl BackendAdapter for S3PinObserver {
            async fn connect(&self) -> Result<BackendSession, BackendError> {
                self.inner.connect().await
            }
            async fn list_names(
                &self,
                dir: &ObjectRef,
                cursor: Option<iris_core_domain::types::list::ListCursor>,
            ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
                self.inner.list_names(dir, cursor).await
            }
            async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
                self.inner.stat(object).await
            }
            async fn read(
                &self,
                object: &ObjectRef,
                range: Option<ByteRange>,
            ) -> Result<ReadHandle, BackendError> {
                self.inner.read(object, range).await
            }
            async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
                self.inner.pin_move_source(source).await
            }
            async fn delete_pinned_move_source(
                &self,
                source: &ObjectRef,
            ) -> Result<(), BackendError> {
                self.delete_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.delete_pinned_move_source(source).await
            }
            async fn release_move_source_pin(
                &self,
                source: &ObjectRef,
            ) -> Result<(), BackendError> {
                self.release_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.release_move_source_pin(source).await
            }
            async fn write_object(
                &self,
                dst: &ObjectRef,
                data: Vec<u8>,
                on_conflict: ConflictResolution,
            ) -> Result<OperationTicket, BackendError> {
                self.inner.write_object(dst, data, on_conflict).await
            }
            async fn mkdir(
                &self,
                parent: &ObjectRef,
                name: &str,
            ) -> Result<ObjectRef, BackendError> {
                self.inner.mkdir(parent, name).await
            }
            async fn copy(
                &self,
                src: &ObjectRef,
                dst: &ObjectRef,
                options: CopyOptions,
            ) -> Result<OperationTicket, BackendError> {
                self.inner.copy(src, dst, options).await
            }
            async fn copy_with_control(
                &self,
                src: &ObjectRef,
                dst: &ObjectRef,
                options: CopyOptions,
                control: Option<&dyn CopyControl>,
            ) -> Result<OperationTicket, BackendError> {
                self.inner
                    .copy_with_control(src, dst, options, control)
                    .await
            }
            async fn copy_pinned_move(
                &self,
                src: &ObjectRef,
                dst: &ObjectRef,
                options: CopyOptions,
                control: Option<&dyn CopyControl>,
            ) -> Result<Option<ObjectRef>, BackendError> {
                self.inner
                    .copy_pinned_move(src, dst, options, control)
                    .await
            }
            async fn pinned_move_checksum_evidence(
                &self,
                src: &ObjectRef,
                dst: &ObjectRef,
            ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
                self.inner.pinned_move_checksum_evidence(src, dst).await
            }
            async fn move_object(
                &self,
                src: &ObjectRef,
                dst: &ObjectRef,
                options: MoveOptions,
            ) -> Result<OperationTicket, BackendError> {
                self.inner.move_object(src, dst, options).await
            }
            async fn delete(
                &self,
                object: &ObjectRef,
                mode: DeleteMode,
            ) -> Result<OperationTicket, BackendError> {
                self.inner.delete(object, mode).await
            }
            async fn get_metadata(
                &self,
                object: &ObjectRef,
                level: MetadataLevel,
            ) -> Result<MetadataResult, BackendError> {
                self.inner.get_metadata(object, level).await
            }
            async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
                self.inner.get_stable_id(object).await
            }
            fn capabilities(&self) -> CapabilitySet {
                self.inner.capabilities()
            }
        }

        let (adapter, handle) = pinned_move_cancel(VERSION, SIZE);
        // Production policy is unchanged: default endpoint allows pinning.
        assert!(adapter.capabilities().can_pin_move_source);
        let observed = S3PinObserver {
            inner: Arc::new(adapter),
            release_calls: AtomicU32::new(0),
            delete_calls: AtomicU32::new(0),
        };

        let src = make_ref("s3:test", "source.txt");
        let mut dst = make_ref("s3:test", "target.txt");
        // make_ref reuses one stable id; an immutable-source move needs
        // distinct exact keys.
        dst.key.stable_id = StableId("target.txt".into());
        let control = TransferControl::new();
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));

        // Block the first UploadPartCopy so cancellation lands while the part
        // is issued, then let it settle.
        let (started, resume_tx) = handle.hold_part_one();
        // Await the issued part; never drop the copy future on cancellation.
        let mut pending = Box::pin(move_via_copy_with_verify_and_control(
            &observed,
            &src,
            &observed,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                on_conflict: ConflictResolution::Fail,
                control: Some(&control),
                ..MoveCopyOptions::default()
            },
        ));
        let timeout = std::time::Duration::from_secs(5);
        tokio::select! {
            result = &mut pending => panic!("move returned before gated UploadPartCopy: {result:?}"),
            ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
        };
        control.cancel();
        assert!(
            futures_util::poll!(&mut pending).is_pending(),
            "issued part must settle"
        );
        resume_tx.send(()).expect("issued part must not be dropped");
        let result = tokio::time::timeout(timeout, pending).await.unwrap();
        let Err(BackendError::Internal(error)) = result else {
            panic!("expected transfer cancellation, got {result:?}");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(error.to_string(), "transfer canceled");

        let requests = handle.requests();
        // Pin + stat + dst preflight + probe + tagging + create + part 1 + abort.
        assert_eq!(requests.len(), 8, "{requests:?}");
        assert_eq!(requests[6].0, "PUT");
        assert!(requests[6].1.contains("partNumber=1"));
        assert!(requests[6].1.contains("uploadId=first"));
        let copy_sources = handle.copy_sources();
        assert_eq!(copy_sources.len(), 1);
        assert!(copy_sources[0].contains("versionId=move-version-1"));
        // No later part and no completion after the issued part settles.
        assert!(!requests
            .iter()
            .any(|(method, uri)| { method == "PUT" && uri.contains("partNumber=2") }));
        assert!(!requests
            .iter()
            .any(|(method, uri)| method == "POST" && uri.contains("uploadId=")));
        assert_eq!(handle.pending_responses(), 0);
        // The multipart upload is aborted, not completed.
        assert_eq!(requests[7].0, "DELETE");
        assert!(requests[7].1.contains("AbortMultipartUpload"));
        assert!(requests[7].1.contains("uploadId=first"));
        // The pinned source is not deleted: the only DELETE is the abort.
        assert_eq!(
            requests
                .iter()
                .filter(|(method, _)| *method == "DELETE")
                .count(),
            1
        );
        assert!(!requests
            .iter()
            .any(|(method, uri)| { method == "DELETE" && uri.contains("source.txt") }));
        assert_eq!(observed.delete_calls.load(Ordering::Relaxed), 0);
        // The executor releases the move pin even after cancellation.
        // Caveat: S3 release is a no-op version binding, so this counter
        // proves the executor called release; there is no S3-side effect.
        assert_eq!(observed.release_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn server_move_pinned_checksum_proof_skips_body_reads() {
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
            source: Some(PinnedObjectChecksum {
                sha256: [7u8; 32],
                size: b"pinned bytes".len() as u64,
            }),
            destination: Some(PinnedObjectChecksum {
                sha256: [7u8; 32],
                size: b"pinned bytes".len() as u64,
            }),
        });
        let original = b"pinned bytes".to_vec();
        backend.put("a.bin", &original);
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await
        .expect("pinned proof must verify");
        assert!(result.destination.is_some());
        assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
        // A strong proof skips streaming body GETs entirely.
        assert!(backend.read_ranges().is_empty());
        assert_eq!(
            *backend.removed_revision.lock().unwrap(),
            Some(original.clone())
        );
        assert_eq!(backend.get("b.bin").as_deref(), Some(original.as_slice()));
    }

    #[tokio::test]
    async fn server_move_without_pinned_proof_falls_back_to_streaming() {
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.put("a.bin", b"streamed bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await
        .expect("streaming fallback must verify");
        // The pinned hook performed the single server-side copy; no proof means
        // fallback streaming SHA-256 reads of both revisions.
        assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.read_ranges().len(), 2);
        assert!(backend.removed_revision.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn server_move_pinned_checksum_mismatch_keeps_source() {
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.pinned_proof_error.store(1, Ordering::Relaxed);
        backend.put("a.bin", b"pinned bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(result.is_err(), "mismatch must fail verification");
        // The single pinned copy still happened exactly once before verification.
        assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
        // Fail-closed: the pinned source is never deleted and no body fallback
        // is needed to establish the mismatch.
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert!(backend.deleted_paths().is_empty());
        assert!(backend.read_ranges().is_empty());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn server_move_one_sided_source_proof_hashes_only_destination() {
        use sha2::{Digest, Sha256};
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        let original = b"pinned bytes".to_vec();
        let digest: [u8; 32] = Sha256::digest(&original).into();
        // Source-only evidence: the verifier must hash exactly the opposite
        // exact ref (destination) and compare digest plus streamed length.
        *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
            source: Some(PinnedObjectChecksum {
                sha256: digest,
                size: original.len() as u64,
            }),
            destination: None,
        });
        backend.put("a.bin", &original);
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await
        .expect("one-sided proof must verify");
        assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.checksum_calls.load(Ordering::Relaxed), 1);
        // Exactly one stream read (destination); the source stream is skipped.
        assert_eq!(backend.read_ranges().len(), 1);
        assert!(backend.removed_revision.lock().unwrap().is_some());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn server_move_one_sided_mismatch_and_read_error_keep_source() {
        use sha2::{Digest, Sha256};
        // Digest mismatch on the single probed side fails before deletion.
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        let original = b"pinned bytes".to_vec();
        *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
            source: Some(PinnedObjectChecksum {
                sha256: [9u8; 32],
                size: original.len() as u64,
            }),
            destination: None,
        });
        backend.put("a.bin", &original);
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(result.is_err(), "one-sided mismatch must fail verification");
        assert_eq!(backend.read_ranges().len(), 1);
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert!(backend.deleted_paths().is_empty());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);

        // A read failure while hashing the opposite side also fails closed
        // before deletion.
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        let digest: [u8; 32] = Sha256::digest(&original).into();
        *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
            source: Some(PinnedObjectChecksum {
                sha256: digest,
                size: original.len() as u64,
            }),
            destination: None,
        });
        backend.put("a.bin", &original);
        backend.fail_next_reads(1);
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await;
        assert!(
            result.is_err(),
            "one-sided read error must fail verification"
        );
        assert_eq!(backend.read_ranges().len(), 1);
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert!(backend.deleted_paths().is_empty());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn server_move_hook_unhandled_falls_back_to_single_ordinary_copy() {
        // When the hook cannot handle the pinned source the executor must call
        // ordinary copy exactly once and still verify via streaming fallback.
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.hook_unhandled.store(1, Ordering::Relaxed);
        backend.put("a.bin", b"fallback bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                ..MoveCopyOptions::default()
            },
        )
        .await
        .expect("ordinary fallback must verify via streaming");
        assert_eq!(backend.copy_pinned_calls.load(Ordering::Relaxed), 1);
        assert_eq!(backend.copy_calls.load(Ordering::Relaxed), 1);
        assert!(backend.removed_revision.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn server_move_destination_currentness_permits_deletion_for_both_proofs() {
        // Unchanged destination keeps the source-deletion permit for the
        // metadata-checksum path (proof) and the streaming-fallback path.
        for with_proof in [true, false] {
            let mut backend = MockBackend::new("versioned", false);
            backend.versioned = true;
            if with_proof {
                *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                    source: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                    destination: Some(PinnedObjectChecksum {
                        sha256: [7u8; 32],
                        size: b"pinned bytes".len() as u64,
                    }),
                });
            }
            backend.put("a.bin", b"pinned bytes");
            let src = make_ref("versioned", "a.bin");
            let mut dst = make_ref("versioned", "b.bin");
            dst.key.stable_id = StableId("b.bin".into());
            let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
            move_via_copy_with_verify_and_control(
                &backend,
                &src,
                &backend,
                &dst,
                &tx,
                MoveCopyOptions {
                    server_side: true,
                    ..MoveCopyOptions::default()
                },
            )
            .await
            .expect("current destination must permit deletion");
            assert_eq!(
                backend.destination_current_calls.load(Ordering::Relaxed),
                1,
                "currentness probe must run after verification"
            );
            assert!(backend.removed_revision.lock().unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn server_move_cancellation_during_destination_currentness_keeps_source() {
        let control = TransferControl::new();
        let mut backend = MockBackend::new("versioned", false);
        backend.versioned = true;
        backend.cancel_during_destination_currentness = Some(control.clone());
        backend.put("a.bin", b"pinned bytes");
        let src = make_ref("versioned", "a.bin");
        let mut dst = make_ref("versioned", "b.bin");
        dst.key.stable_id = StableId("b.bin".into());
        let (tx, rx) = watch::channel(ProgressInfo::single_file(0, None, false));

        let result = move_via_copy_with_verify_and_control(
            &backend,
            &src,
            &backend,
            &dst,
            &tx,
            MoveCopyOptions {
                server_side: true,
                control: Some(&control),
                ..MoveCopyOptions::default()
            },
        )
        .await;

        let Err(BackendError::Internal(error)) = result else {
            panic!("expected cancellation during currentness probe, got {result:?}");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(error.to_string(), "transfer canceled");
        assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
        assert!(backend.removed_revision.lock().unwrap().is_none());
        assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
        assert_eq!(rx.borrow().files_completed, 0);
    }

    #[tokio::test]
    async fn server_move_destination_supersession_and_missing_keep_source_for_both_proofs() {
        // Superseded (1) and missing (2) destinations fail closed for both the
        // checksum-proof and streaming-fallback verification paths.
        for with_proof in [true, false] {
            for stale in [1u32, 2u32] {
                let mut backend = MockBackend::new("versioned", false);
                backend.versioned = true;
                if with_proof {
                    *backend.pinned_proof.lock().unwrap() = Some(PinnedMoveChecksumEvidence {
                        source: Some(PinnedObjectChecksum {
                            sha256: [7u8; 32],
                            size: b"pinned bytes".len() as u64,
                        }),
                        destination: Some(PinnedObjectChecksum {
                            sha256: [7u8; 32],
                            size: b"pinned bytes".len() as u64,
                        }),
                    });
                }
                backend.stale_destination.store(stale, Ordering::Relaxed);
                backend.put("a.bin", b"pinned bytes");
                let src = make_ref("versioned", "a.bin");
                let mut dst = make_ref("versioned", "b.bin");
                dst.key.stable_id = StableId("b.bin".into());
                let (tx, _) = watch::channel(ProgressInfo::single_file(0, None, false));
                let result = move_via_copy_with_verify_and_control(
                    &backend,
                    &src,
                    &backend,
                    &dst,
                    &tx,
                    MoveCopyOptions {
                        server_side: true,
                        ..MoveCopyOptions::default()
                    },
                )
                .await;
                assert!(
                    result.is_err(),
                    "stale={stale} proof={with_proof} must fail closed"
                );
                assert_eq!(backend.destination_current_calls.load(Ordering::Relaxed), 1);
                assert!(backend.removed_revision.lock().unwrap().is_none());
                assert_eq!(backend.pin_release_calls.load(Ordering::Relaxed), 1);
            }
        }
    }
}
