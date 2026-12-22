//! Bounded stream capture and comparison used by Drive overwrite recovery.

use super::*;

pub(super) fn snapshot_error(error: impl std::fmt::Display) -> String {
    format!("Drive overwrite snapshot: {error}")
}

pub(in crate::runtime) async fn delete_exact_source(
    backend: &dyn BackendAdapter,
    source: &ObjectRef,
    source_etag: Option<&str>,
) -> Result<(), String> {
    let conditional = backend.capabilities().can_conditional_trash;
    let result = delete_source_after_verify(backend, source, source_etag).await;
    if result.is_ok() {
        return Ok(());
    }
    let error = result.expect_err("checked failed cleanup");
    // A conditional conflict proves the pinned revision changed. Other failures
    // may be lost acknowledgements; a missing source means cleanup already completed.
    if conditional && matches!(error, BackendError::Conflict { .. }) {
        return Err(recovery_error(&error.to_string()));
    }
    let delete_error = Some(error.to_string());
    match backend.stat(source).await {
        Err(error) if is_not_found(&error) => Ok(()),
        Ok(_) => Err(recovery_error(
            delete_error
                .as_deref()
                .unwrap_or("Drive move source still exists after deletion"),
        )),
        Err(error) => Err(recovery_error(&error.to_string())),
    }
}

pub(super) fn is_not_found(error: &BackendError) -> bool {
    matches!(error, BackendError::NotFound { .. })
        || matches!(
            error,
            BackendError::Internal(cause)
                if cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
        )
}

pub(super) fn recovery_error(error: &str) -> String {
    format!("{error}. Drive overwrite was not reconciled; both snapshots are kept for this session")
}

pub(super) fn is_drive(object: &ObjectRef) -> bool {
    is_google_drive_backend_id(&object.key.backend_id)
}

/// A pause drops this read attempt, leaving the caller's captured bytes intact.
pub(super) async fn read_until_paused<T>(
    control: Option<&TransferControl>,
    read: impl std::future::Future<Output = Result<T, String>>,
) -> Result<Option<T>, String> {
    let Some(control) = control else {
        return read.await.map(Some);
    };
    let cancel = control.cancel_token();
    let mut pause = control.pause_receiver();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("transfer canceled".into()),
        result = async {
            pause.wait_for(|paused| !*paused).await.map_err(snapshot_error)?;
            tokio::select! {
                biased;
                paused = pause.wait_for(|paused| *paused) => {
                    paused.map_err(snapshot_error)?;
                    Ok(None)
                }
                result = read => result.map(Some),
            }
        } => result,
    }
}

/// Recreate only read-only, retryable probes on resume, never a backend write.
pub(super) async fn read_probe<T, F>(
    control: Option<&TransferControl>,
    mut probe: impl FnMut() -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    loop {
        if let Some(result) = read_until_paused(control, probe()).await? {
            return Ok(result);
        }
    }
}

pub(super) async fn full_handle(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
) -> Result<(ReadHandle, MetadataResult, StableId), String> {
    let id = &object.key.stable_id;
    if id.0.is_empty() || id.0.starts_with("pending:") || (is_drive(object) && id.0 == "root") {
        return Err("Drive overwrite requires exact file identities".into());
    }
    // LocalFs ObjectRefs use path keys for listing; capture the OS identity separately.
    let identity = if (backend as &dyn std::any::Any).is::<LocalFsAdapter>() {
        backend
            .get_stable_id(object)
            .await
            .map_err(snapshot_error)?
    } else {
        id.clone()
    };
    let metadata = backend.stat(object).await.map_err(snapshot_error)?;
    if metadata.is_dir
        || (require_binary_size
            && is_drive(object)
            && metadata.content_type.as_deref().is_none_or(|mime| {
                let mime = mime.trim().to_ascii_lowercase();
                mime.is_empty() || mime.starts_with("application/vnd.google-apps.")
            }))
    {
        return Err("Drive overwrite requires binary files, not directories or exports".into());
    }
    if require_binary_size && metadata.size.is_none() {
        return Err("Drive overwrite requires a known binary file size (not an export)".into());
    }
    let handle = backend.read(object, None).await.map_err(snapshot_error)?;
    if handle.content_range.is_some()
        || (require_binary_size && handle.content_length != metadata.size)
        || metadata
            .size
            .zip(handle.content_length)
            .is_some_and(|(expected, actual)| expected != actual)
    {
        return Err("Drive overwrite requires a full stream matching the file size".into());
    }
    if backend
        .get_stable_id(object)
        .await
        .map_err(snapshot_error)?
        != identity
    {
        return Err("Drive overwrite file identity changed".into());
    }
    Ok((handle, metadata, identity))
}

pub(super) async fn capture(
    store: &SnapshotStore,
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
    control: &TransferControl,
) -> Result<(SnapshotLease, MetadataResult), String> {
    let (handle, metadata, identity) = read_probe(Some(control), || async {
        full_handle(backend, object, require_binary_size).await
    })
    .await?;
    let content_length = handle.content_length;
    let snapshot = capture_controlled(store, handle.stream, control).await?;
    if content_length.is_some_and(|size| size != snapshot.len())
        || metadata.size.is_some_and(|size| size != snapshot.len())
    {
        return Err("Drive overwrite stream did not match its declared size".into());
    }
    if read_probe(Some(control), || async {
        backend.get_stable_id(object).await.map_err(snapshot_error)
    })
    .await?
        != identity
    {
        return Err("Drive overwrite file identity changed during capture".into());
    }
    Ok((snapshot, metadata))
}

pub(super) async fn capture_controlled<R>(
    store: &SnapshotStore,
    mut source: R,
    control: &TransferControl,
) -> Result<SnapshotLease, String>
where
    R: tokio::io::AsyncRead + Unpin + Send,
{
    const RELAY_CHUNK: usize = 64 * 1024;
    let (mut writer, reader) = tokio::io::duplex(RELAY_CHUNK);
    let capture = async { store.capture(reader).await.map_err(snapshot_error) };
    let relay = async move {
        let mut buffer = vec![0; RELAY_CHUNK];
        loop {
            let read = read_stream(&mut source, &mut buffer, Some(control)).await?;
            if read == 0 {
                return Ok(());
            }
            writer
                .write_all(&buffer[..read])
                .await
                .map_err(snapshot_error)?;
        }
    };
    let cancel = control.cancel_token();
    // The snapshot can still be flushing after the relay reaches EOF.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("transfer canceled".into()),
        result = async { tokio::try_join!(capture, relay).map(|(snapshot, ())| snapshot) } => result,
    }
}

pub(super) async fn snapshots_equal(
    first: &SnapshotLease,
    second: &SnapshotLease,
    control: Option<&TransferControl>,
) -> Result<bool, String> {
    if first.len() != second.len() {
        return Ok(false);
    }
    let mut remaining = first.len();
    let mut first = first.reader().await.map_err(snapshot_error)?;
    let mut second = second.reader().await.map_err(snapshot_error)?;
    let mut first_chunk = [0; 16 * 1024];
    let mut second_chunk = [0; 16 * 1024];
    while remaining > 0 {
        let count = remaining.min(first_chunk.len() as u64) as usize;
        read_exact_for_compare(&mut first, &mut first_chunk[..count], control).await?;
        read_exact_for_compare(&mut second, &mut second_chunk[..count], control).await?;
        if first_chunk[..count] != second_chunk[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    let mut extra = [0; 1];
    Ok(read_stream(&mut first, &mut extra, control).await? == 0
        && read_stream(&mut second, &mut extra, control).await? == 0)
}

#[derive(PartialEq, Eq)]
pub(super) enum Match {
    Expected,
    Replacement,
    Neither,
}

pub(super) async fn read_stream<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<usize, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    loop {
        // AsyncReadExt::read is cancellation safe; keep the reader at the same offset.
        if let Some(count) = read_until_paused(control, async {
            reader.read(buffer).await.map_err(snapshot_error)
        })
        .await?
        {
            return Ok(count);
        }
    }
}

pub(super) async fn read_exact_for_compare<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buffer.len() {
        let count = read_stream(reader, &mut buffer[filled..], control).await?;
        if count == 0 {
            return Err(snapshot_error(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        filled += count;
    }
    Ok(())
}

pub(super) async fn compare(
    backend: &dyn BackendAdapter,
    target: &ObjectRef,
    expected: &SnapshotLease,
    replacement: Option<&SnapshotLease>,
    control: Option<&TransferControl>,
) -> Result<Match, String> {
    let (handle, metadata, _) = read_probe(control, || full_handle(backend, target, true)).await?;
    let size = metadata.size.ok_or("Drive target size is unavailable")?;
    let mut remote = handle.stream;
    let mut expected = if expected.len() == size {
        Some(expected.reader().await.map_err(snapshot_error)?)
    } else {
        None
    };
    let mut replacement = match replacement {
        Some(lease) if lease.len() == size => Some(lease.reader().await.map_err(snapshot_error)?),
        _ => None,
    };
    let mut chunk = vec![0; 16 * 1024];
    let mut previous = vec![0; chunk.len()];
    let mut remaining = size;
    while expected.is_some() || replacement.is_some() {
        let n = remaining.min(chunk.len() as u64) as usize;
        if n > 0 {
            read_exact_for_compare(&mut remote, &mut chunk[..n], control).await?;
        } else if read_stream(&mut remote, &mut chunk[..1], control).await? != 0 {
            return Err("Drive target stream is longer than its declared size".into());
        }
        for candidate in [&mut expected, &mut replacement] {
            if let Some(reader) = candidate {
                if n == 0 {
                    // Verify the snapshot terminator even for an empty object.
                    if read_stream(reader, &mut previous[..1], control).await? != 0 {
                        return Err("Unexpected trailing Drive snapshot data".into());
                    }
                } else {
                    read_exact_for_compare(reader, &mut previous[..n], control).await?;
                    if previous[..n] != chunk[..n] {
                        *candidate = None;
                    }
                }
            }
        }
        if n == 0 {
            break;
        }
        remaining -= n as u64;
    }
    Ok(if expected.is_some() {
        Match::Expected
    } else if replacement.is_some() {
        Match::Replacement
    } else {
        Match::Neither
    })
}
