//! Relay copy of a stream into a destination backend.

use super::*;

pub(super) enum RelayMode {
    Copy,
    Move,
    PinnedMove,
}

pub(super) async fn relay_copy(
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
pub(super) async fn preserve_destination_mtime(
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    mtime: SystemTime,
) {
    match dst_backend.set_installed_file_mtime(dst, mtime).await {
        Ok(()) | Err(BackendError::Unsupported { .. }) => {}
        Err(error) => warn!(
            dst_path_hash = %iris_core_domain::observability::path_hash(&dst.display_path),
            "failed to preserve the source modification time: {error}"
        ),
    }
}

pub(super) async fn relay_copy_data(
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
            // Chunked sessions refuse automatic rename, so the requested reference
            // is the exact installed destination for the final checksum check.
            return Ok(finish_file(progress_tx, total_len, Some(dst.clone())));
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
        let install_id = copy_chunked_with_range_writes(ChunkedRangeWriteRequest {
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
        let mut installed = dst.clone();
        if let Some(id) = install_id {
            installed.key.stable_id = id;
        }
        return Ok(finish_file(progress_tx, total_bytes, Some(installed)));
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

pub(super) async fn write_relay_stream(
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
        .write_from_reader_with_control(
            dst,
            Box::pin(reader),
            total_bytes,
            on_conflict,
            Some(Arc::new(control.clone())),
        )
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
    let destination = write_result.destination.or_else(|| {
        write_result.stable_id.map(|id| {
            let mut destination = dst.clone();
            destination.key.stable_id = id;
            destination
        })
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
        copy_undo_guard: None,
    })
}

/// Reports a single-file transfer as complete, with the exact destination when known.
pub fn finish_file(
    progress_tx: &watch::Sender<ProgressInfo>,
    bytes: u64,
    destination: Option<ObjectRef>,
) -> TransferResult {
    let _ = progress_tx.send(ProgressInfo::single_file(bytes, Some(bytes), true));
    TransferResult {
        source_etag: None,
        removed_pinned_source: false,
        bytes_transferred: bytes,
        destination,
        destination_etag: None,
        copy_undo_guard: None,
    }
}
