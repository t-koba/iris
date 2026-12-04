//! Exact-ID Drive overwrites. A comparison is not a server-side write condition;
//! uncertainty never authorizes replacing bytes that match neither snapshot.
use super::transfer_driver::DestinationWriteEvidence;
use super::*;
use crate::undo::UndoItem;
use crate::undo_backup::{SnapshotLease, SnapshotStore};
use iris_core_domain::types::read_handle::ReadHandle;
use iris_transfer::executor::client_relay_copy_from_handle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
pub(super) struct DriveOverwrites {
    store: Mutex<Option<SnapshotStore>>,
    active: Mutex<HashSet<(BackendId, String)>>,
    recovery: Mutex<HashMap<(BackendId, String), Recovery>>,
}

type Target = (BackendId, String);
type Transfer = (JobId, usize);

#[derive(Clone)]
struct Recovery {
    overwrite: DriveOverwrite,
    undo: bool,
    transfer: Option<Transfer>,
    uncertain: bool,
}

#[derive(Debug)]
struct Change {
    source: ObjectRef,
    target: ObjectRef,
    before: SnapshotLease,
    after: SnapshotLease,
    before_mtime: Option<SystemTime>,
    after_mtime: Option<SystemTime>,
}

/// The journal owns both leases together. Equality is identity of this capture, not its bytes.
#[derive(Clone, Debug)]
pub(crate) struct DriveOverwrite(Arc<Change>);

impl PartialEq for DriveOverwrite {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for DriveOverwrite {}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

struct Reservation<'a> {
    state: &'a DriveOverwrites,
    key: Target,
}

struct ApplyContext<'a> {
    progress: &'a watch::Sender<ProgressInfo>,
    control: Option<&'a TransferControl>,
    evidence: Option<&'a DestinationWriteEvidence>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(&self.state.active).remove(&self.key);
    }
}

impl DriveOverwrites {
    fn reserve(&self, target: &ObjectRef) -> Result<Reservation<'_>, String> {
        let key = (target.key.backend_id.clone(), target.display_path.clone());
        if !lock(&self.active).insert(key.clone()) {
            return Err("Another Drive overwrite is in progress for this target".into());
        }
        Ok(Reservation { state: self, key })
    }

    pub(super) fn discard_unchanged(&self, job: &JobId, index: Option<usize>) {
        lock(&self.recovery).retain(|_, recovery| {
            recovery.uncertain
                || !recovery
                    .transfer
                    .as_ref()
                    .is_some_and(|(id, task)| id == job && index.is_none_or(|index| index == *task))
        });
    }

    pub(super) fn shutdown(&self) {
        lock(&self.recovery).clear();
        if let Some(store) = lock(&self.store).take() {
            if let Err(error) = store.close() {
                tracing::warn!(%error, "Could not close the Undo snapshot session");
            }
        }
    }
}

impl AppRuntime {
    async fn overwrite_store(self: &Arc<Self>) -> Result<SnapshotStore, String> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = lock(&runtime.drive_overwrites.store);
            if let Some(store) = store.as_ref() {
                return Ok(store.clone());
            }
            let created = SnapshotStore::new().map_err(snapshot_error)?;
            *store = Some(created.clone());
            Ok(created)
        })
        .await
        .map_err(snapshot_error)?
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Carries exact endpoints and the parent transfer controls"
    )]
    pub(super) async fn overwrite_drive_file(
        self: &Arc<Self>,
        source: &ObjectRef,
        destination: &Path,
        dst: &ResolvedBackend,
        target: &ObjectRef,
        transfer: Transfer,
        progress: &watch::Sender<ProgressInfo>,
        control: &TransferControl,
        evidence: &DestinationWriteEvidence,
    ) -> Result<(u64, UndoItem), String> {
        let source_path = Path::new(&source.display_path);
        let src = self.resolve_backend(source_path);
        let source = self.source_object_ref(source, &src)?;
        let reservation = self.drive_overwrites.reserve(target)?;
        let saved = reservation.saved();
        let owner_changed = saved
            .as_ref()
            .is_some_and(|saved| saved.transfer.as_ref() != Some(&transfer));
        let superseded = if owner_changed {
            if let Some(saved) = saved.as_ref().filter(|saved| saved.uncertain) {
                if !same_target(&saved.overwrite.0.target, target) {
                    return Err(recovery_error(
                        "The previous Drive overwrite target identity changed",
                    ));
                }
                match compare(
                    dst.adapter.as_ref(),
                    target,
                    &saved.overwrite.0.before,
                    Some(&saved.overwrite.0.after),
                    Some(control),
                )
                .await?
                {
                    Match::Expected | Match::Replacement => Some(saved.clone()),
                    Match::Neither => {
                        return Err(recovery_error(
                            "The previous Drive overwrite target matches neither retained snapshot",
                        ));
                    }
                }
            } else {
                lock(&self.drive_overwrites.recovery).remove(&reservation.key);
                None
            }
        } else {
            None
        };
        let overwrite = if let Some(saved) = saved.as_ref().filter(|_| !owner_changed) {
            if saved.undo
                || saved.transfer.is_none()
                || saved.overwrite.0.source.key != source.key
                || !same_target(&saved.overwrite.0.target, target)
            {
                return Err(recovery_error(
                    "A different Drive write still needs reconciliation",
                ));
            }
            saved.overwrite.clone()
        } else {
            let store = self.overwrite_store().await?;
            let (after, after_mtime) =
                capture(&store, src.adapter.as_ref(), &source, false, control).await?;
            wait_if_paused_or_canceled(control).await?;
            let (before, before_mtime) =
                capture(&store, dst.adapter.as_ref(), target, true, control).await?;
            DriveOverwrite(Arc::new(Change {
                source,
                target: target.clone(),
                before,
                after,
                before_mtime,
                after_mtime,
            }))
        };
        let result = reservation
            .apply(
                dst.adapter.as_ref(),
                &overwrite,
                false,
                Some(transfer),
                superseded.as_ref(),
                ApplyContext {
                    progress,
                    control: Some(control),
                    evidence: Some(evidence),
                },
            )
            .await;
        self.invalidate_transfer_path(destination, dst, target);
        if result.is_ok() {
            self.remember_remote_destination_if_known(dst, target);
        }
        result.map(|bytes| {
            (
                bytes,
                UndoItem {
                    source_path: source_path.to_owned(),
                    destination_path: destination.to_owned(),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: Some(overwrite),
                },
            )
        })
    }

    pub(super) async fn drive_move_target_matches_source(
        self: &Arc<Self>,
        source: &ObjectRef,
        dst: &ResolvedBackend,
        target: &ObjectRef,
        control: &TransferControl,
    ) -> Result<bool, String> {
        let src = self.resolve_backend(Path::new(&source.display_path));
        let source = self.source_object_ref(source, &src)?;
        let store = self.overwrite_store().await?;
        let (snapshot, _) = capture(&store, src.adapter.as_ref(), &source, false, control).await?;
        Ok(matches!(
            compare(dst.adapter.as_ref(), target, &snapshot, None, Some(control),).await?,
            Match::Expected
        ))
    }

    pub(crate) async fn replay_drive_overwrite(
        &self,
        item: &UndoItem,
        undo: bool,
    ) -> Result<(), String> {
        let overwrite = item
            .drive_overwrite
            .as_ref()
            .ok_or("Missing Drive overwrite snapshots")?;
        let target = &overwrite.0.target;
        let dst = self.resolve_backend(&item.destination_path);
        if dst.backend_id != target.key.backend_id {
            return Err("The exact Drive target backend is unavailable".into());
        }
        let reservation = self.drive_overwrites.reserve(target)?;
        let (progress, _) = watch::channel(ProgressInfo::single_file(0, None, false));
        let result = reservation
            .apply(
                dst.adapter.as_ref(),
                overwrite,
                undo,
                None,
                None,
                ApplyContext {
                    progress: &progress,
                    control: None,
                    evidence: None,
                },
            )
            .await;
        self.invalidate_transfer_path(&item.destination_path, &dst, target);
        if result.is_ok() {
            self.remember_remote_destination_if_known(&dst, target);
        }
        result.map(|_| ())
    }

    // Even when a listing now says the name is missing, a retry must not create a new ID.
    pub(super) fn check_drive_overwrite_target(
        &self,
        target: &ObjectRef,
        expected: Option<&ObjectRef>,
    ) -> Result<(), String> {
        if expected.is_some_and(|expected| !same_target(expected, target)) {
            return Err("The Drive overwrite target no longer matches the selected file".into());
        }
        let key = (target.key.backend_id.clone(), target.display_path.clone());
        if lock(&self.drive_overwrites.recovery)
            .get(&key)
            .is_some_and(|saved| !same_target(&saved.overwrite.0.target, target))
        {
            return Err(recovery_error(
                "The Drive overwrite target identity changed",
            ));
        }
        Ok(())
    }
}

fn same_target(a: &ObjectRef, b: &ObjectRef) -> bool {
    a.key == b.key && a.parent_stable_id == b.parent_stable_id && a.display_path == b.display_path
}

impl Reservation<'_> {
    fn saved(&self) -> Option<Recovery> {
        lock(&self.state.recovery).get(&self.key).cloned()
    }

    async fn apply(
        &self,
        backend: &dyn BackendAdapter,
        overwrite: &DriveOverwrite,
        undo: bool,
        transfer: Option<Transfer>,
        superseded: Option<&Recovery>,
        context: ApplyContext<'_>,
    ) -> Result<u64, String> {
        let ApplyContext {
            progress,
            control,
            evidence,
        } = context;
        let change = &overwrite.0;
        let (expected, replacement, mtime) = if undo {
            (&change.after, &change.before, change.before_mtime)
        } else {
            (&change.before, &change.after, change.after_mtime)
        };
        let saved = self.saved();
        if let Some(superseded) = superseded {
            if !saved.as_ref().is_some_and(|saved| {
                saved.overwrite == superseded.overwrite
                    && saved.undo == superseded.undo
                    && saved.transfer == superseded.transfer
                    && saved.uncertain == superseded.uncertain
            }) {
                return Err(recovery_error(
                    "The previous Drive recovery changed before replacement",
                ));
            }
        } else if saved
            .as_ref()
            .is_some_and(|saved| saved.overwrite != *overwrite || saved.undo != undo)
        {
            return Err(recovery_error(
                "A different Drive write still needs reconciliation",
            ));
        }
        if let Some(control) = control {
            wait_if_paused_or_canceled(control).await?;
        }
        let handle = replacement.read_handle().await.map_err(snapshot_error)?;
        let uncertain = superseded.is_none() && saved.as_ref().is_some_and(|saved| saved.uncertain);
        match compare(
            backend,
            &change.target,
            expected,
            uncertain.then_some(replacement),
            control,
        )
        .await
        {
            Ok(Match::Expected) => {}
            Ok(Match::Replacement) => {
                lock(&self.state.recovery).remove(&self.key);
                return Ok(
                    iris_transfer::executor::finish_file(progress, replacement.len())
                        .bytes_transferred,
                );
            }
            Ok(Match::Neither) => {
                let error = "Drive target bytes no longer match the expected snapshot";
                return Err(if uncertain {
                    recovery_error(error)
                } else {
                    error.into()
                });
            }
            Err(error) => {
                return Err(if uncertain {
                    recovery_error(&error)
                } else {
                    error
                })
            }
        }
        if let Some(control) = control {
            wait_if_paused_or_canceled(control).await?;
        }
        // Install recovery ownership before the write, also covering a dropped future.
        lock(&self.state.recovery).insert(
            self.key.clone(),
            Recovery {
                overwrite: overwrite.clone(),
                undo,
                transfer: transfer.clone(),
                uncertain: true,
            },
        );
        if let Some(evidence) = evidence {
            evidence.may_have_written();
        }
        let result = client_relay_copy_from_handle(
            handle,
            mtime,
            backend,
            &change.target,
            progress,
            ConflictResolution::Overwrite,
            control,
        )
        .await;
        let error = match result {
            Ok(result)
                if result
                    .destination
                    .as_ref()
                    .is_some_and(|dst| same_target(dst, &change.target)) =>
            {
                lock(&self.state.recovery).remove(&self.key);
                return Ok(result.bytes_transferred);
            }
            Ok(_) => "Drive did not confirm the exact overwrite target".to_owned(),
            Err(error) => error.to_string(),
        };
        // A canceled write may have reached Drive. Do not start another full read or
        // release either snapshot; the owning transfer can reconcile on a later retry.
        if control.is_some_and(|control| control.cancel_token().is_cancelled()) {
            return Err(recovery_error("transfer canceled"));
        }
        // Reconcile an ambiguous response only while the transfer remains active.
        let comparison = compare(
            backend,
            &change.target,
            replacement,
            Some(expected),
            control,
        )
        .await;
        if control.is_some_and(|control| control.cancel_token().is_cancelled()) {
            return Err(recovery_error("transfer canceled"));
        }
        match comparison {
            Ok(Match::Expected) => {
                lock(&self.state.recovery).remove(&self.key);
                Ok(
                    iris_transfer::executor::finish_file(progress, replacement.len())
                        .bytes_transferred,
                )
            }
            Ok(Match::Replacement) => {
                if let Some(recovery) = lock(&self.state.recovery).get_mut(&self.key) {
                    recovery.uncertain = false;
                }
                Err(error)
            }
            Ok(Match::Neither) => Err(recovery_error(&error)),
            Err(compare_error) => Err(recovery_error(&compare_error)),
        }
    }
}

fn snapshot_error(error: impl std::fmt::Display) -> String {
    format!("Drive overwrite snapshot: {error}")
}

fn recovery_error(error: &str) -> String {
    format!("{error}. Drive overwrite was not reconciled; both snapshots are kept for this session")
}

fn is_drive(object: &ObjectRef) -> bool {
    object.key.backend_id.0.starts_with("google-drive:")
}

async fn full_handle(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
) -> Result<(ReadHandle, Option<u64>, Option<SystemTime>), String> {
    let id = &object.key.stable_id;
    if id.0.is_empty() || id.0.starts_with("pending:") || (is_drive(object) && id.0 == "root") {
        return Err("Drive overwrite requires exact file identities".into());
    }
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
        != *id
    {
        return Err("Drive overwrite file identity changed".into());
    }
    Ok((handle, metadata.size, metadata.mtime))
}

async fn capture(
    store: &SnapshotStore,
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    require_binary_size: bool,
    control: &TransferControl,
) -> Result<(SnapshotLease, Option<SystemTime>), String> {
    wait_if_paused_or_canceled(control).await?;
    let cancel_token = control.cancel_token();
    let (handle, metadata_size, mtime) = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err("transfer canceled".into()),
        result = full_handle(backend, object, require_binary_size) => result?,
    };
    let content_length = handle.content_length;
    let snapshot = capture_controlled(store, handle.stream, control).await?;
    if content_length.is_some_and(|size| size != snapshot.len())
        || metadata_size.is_some_and(|size| size != snapshot.len())
    {
        return Err("Drive overwrite stream did not match its declared size".into());
    }
    if backend
        .get_stable_id(object)
        .await
        .map_err(snapshot_error)?
        != object.key.stable_id
    {
        return Err("Drive overwrite file identity changed during capture".into());
    }
    Ok((snapshot, mtime))
}

async fn capture_controlled<R>(
    store: &SnapshotStore,
    mut source: R,
    control: &TransferControl,
) -> Result<SnapshotLease, String>
where
    R: tokio::io::AsyncRead + Unpin + Send,
{
    const RELAY_CHUNK: usize = 64 * 1024;
    let (writer, reader) = tokio::io::duplex(RELAY_CHUNK);
    let capture = async { store.capture(reader).await.map_err(snapshot_error) };
    let cancel_token = control.cancel_token();
    let relay = async move {
        let mut writer = writer;
        let mut buffer = vec![0; RELAY_CHUNK];
        loop {
            wait_if_paused_or_canceled(control).await?;
            let read = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err("transfer canceled".to_string()),
                result = source.read(&mut buffer) => result.map_err(|error| error.to_string())?,
            };
            if read == 0 {
                return Ok(());
            }
            let mut offset = 0;
            while offset < read {
                let written = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err("transfer canceled".to_string()),
                    result = writer.write(&buffer[offset..read]) => result.map_err(|error| error.to_string())?,
                };
                if written == 0 {
                    return Err("Drive overwrite snapshot relay closed unexpectedly".into());
                }
                offset += written;
            }
        }
    };
    let (snapshot, ()) = tokio::try_join!(capture, relay)?;
    Ok(snapshot)
}

#[derive(PartialEq, Eq)]
enum Match {
    Expected,
    Replacement,
    Neither,
}

async fn read_for_compare<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<usize, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    if let Some(control) = control {
        wait_if_paused_or_canceled(control).await?;
        let cancel_token = control.cancel_token();
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => Err("transfer canceled".into()),
            result = reader.read(buffer) => result.map_err(snapshot_error),
        }
    } else {
        reader.read(buffer).await.map_err(snapshot_error)
    }
}

async fn read_exact_for_compare<R>(
    reader: &mut R,
    buffer: &mut [u8],
    control: Option<&TransferControl>,
) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buffer.len() {
        let count = read_for_compare(reader, &mut buffer[filled..], control).await?;
        if count == 0 {
            return Err(snapshot_error(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        filled += count;
    }
    Ok(())
}

async fn compare(
    backend: &dyn BackendAdapter,
    target: &ObjectRef,
    expected: &SnapshotLease,
    replacement: Option<&SnapshotLease>,
    control: Option<&TransferControl>,
) -> Result<Match, String> {
    let (handle, size, _) = if let Some(control) = control {
        let cancel_token = control.cancel_token();
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err("transfer canceled".into()),
            result = full_handle(backend, target, true) => result?,
        }
    } else {
        full_handle(backend, target, true).await?
    };
    let size = size.ok_or("Drive target size is unavailable")?;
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
        } else if read_for_compare(&mut remote, &mut chunk[..1], control).await? != 0 {
            return Err("Drive target stream is longer than its declared size".into());
        }
        for candidate in [&mut expected, &mut replacement] {
            if let Some(reader) = candidate {
                if n == 0 {
                    // Verify the snapshot terminator even for an empty object.
                    if read_for_compare(reader, &mut previous[..1], control).await? != 0 {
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

#[cfg(test)]
mod tests;
