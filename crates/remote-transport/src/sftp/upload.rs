//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const EARLY_STAGE_SYNC_BYTES: u64 = iris_platform_integration::copy::WRITEBACK_HINT_INTERVAL_BYTES;

fn next_writeback_end(
    scheduled: u64,
    acknowledged: u64,
    length: u64,
    full_sync_seen: bool,
) -> Option<u64> {
    if scheduled >= length || acknowledged <= scheduled {
        return None;
    }
    let interval_end = scheduled.saturating_add(EARLY_STAGE_SYNC_BYTES).min(length);
    if full_sync_seen && acknowledged < interval_end {
        return None;
    }
    Some(if full_sync_seen {
        interval_end
    } else {
        acknowledged.min(interval_end)
    })
}

pub enum StageUpload<'a> {
    Copy,
    /// Windows verifies the held installation instead of the private stage.
    Move {
        readback: Option<&'a mut dyn iris_core_domain::types::read_handle::StageReadback>,
        trace: Option<&'a StageUploadTrace>,
    },
}

/// Events recorded by an opt-in mapped-upload timing trace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum StageUploadEvent {
    SourceEof,
    FsyncStarted,
    FsyncFinished,
    FinalFstatFinished,
    WritebackHintFinished,
    ReadbackStarted,
    ReadbackFinished,
    ReadbackCloseStarted,
    ReadbackCloseFinished,
    UploadCloseStarted,
    UploadCloseFinished,
}

const STAGE_UPLOAD_EVENT_COUNT: usize = StageUploadEvent::UploadCloseFinished as usize + 1;

/// Effective SFTP payload sizes after peer/client limits, plus bounded request windows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StageUploadTransferParameters {
    pub read_payload_bytes: usize,
    pub write_payload_bytes: usize,
    pub read_request_window: usize,
    pub write_request_window: usize,
}

/// Lightweight, optional timing and transfer parameters for one measured staged upload.
///
/// Event times are relative to the caller-supplied origin. The collector does
/// not affect transfer decisions and is intended for focused performance traces.
pub struct StageUploadTrace {
    origin: Instant,
    events: [AtomicU64; STAGE_UPLOAD_EVENT_COUNT],
    transfer_parameters: Mutex<Option<StageUploadTransferParameters>>,
}

impl StageUploadTrace {
    pub fn new(origin: Instant) -> Self {
        Self {
            origin,
            events: std::array::from_fn(|_| AtomicU64::new(0)),
            transfer_parameters: Mutex::new(None),
        }
    }

    pub fn mark(&self, event: StageUploadEvent) {
        self.mark_at(event, Instant::now());
    }

    pub fn mark_at(&self, event: StageUploadEvent, at: Instant) {
        let nanos = at
            .saturating_duration_since(self.origin)
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        self.events[event as usize].store(nanos.saturating_add(1), Ordering::Relaxed);
    }

    pub fn elapsed(&self, event: StageUploadEvent) -> Option<Duration> {
        self.events[event as usize]
            .load(Ordering::Relaxed)
            .checked_sub(1)
            .map(Duration::from_nanos)
    }

    fn set_transfer_parameters(&self, parameters: StageUploadTransferParameters) {
        if let Ok(mut slot) = self.transfer_parameters.lock() {
            *slot = Some(parameters);
        }
    }

    /// Available after the move upload binds its parallel SFTP readback handle.
    pub fn transfer_parameters(&self) -> Option<StageUploadTransferParameters> {
        self.transfer_parameters.lock().ok().and_then(|slot| *slot)
    }
}

// Advance the contiguous acknowledged prefix. WRITE replies may finish out
// of order; only a prefix with every earlier range acknowledged is readable
// back safely on the verifier channel.
type WriteAck<'a> = Pin<Box<dyn Future<Output = (u64, io::Result<()>, bool)> + Send + 'a>>;

fn note_ack(
    pending: &mut BTreeMap<u64, u64>,
    prefix: &mut u64,
    acked: Option<&tokio::sync::watch::Sender<u64>>,
    written: Option<&AtomicBool>,
    (offset, reply, wrote_bytes): (u64, io::Result<()>, bool),
    length: u64,
    write_size: usize,
) -> io::Result<()> {
    reply?;
    if wrote_bytes {
        if let Some(written) = written {
            written.store(true, Ordering::Relaxed);
        }
    }
    let Some(acked) = acked else { return Ok(()) };
    pending.insert(offset, (length - offset).min(write_size as u64));
    let mut now = *prefix;
    while let Some(count) = pending.remove(&now) {
        now += count;
    }
    if now != *prefix {
        *prefix = now;
        let _ = acked.send(now);
    }
    Ok(())
}

fn challenge_needs_sync(result: &Result<Vec<u8>, SftpError>, challenge: &[u8]) -> bool {
    match result {
        Ok(bytes) => bytes.as_slice() != challenge,
        Err(SftpError::Status(status)) => status.status_code == StatusCode::Eof,
        Err(_) => false,
    }
}

async fn read_stage_challenge(
    handle: &SftpHandle,
    parallel: Option<&SftpHandle>,
    offset: u64,
    length: u32,
) -> (
    Result<Vec<u8>, SftpError>,
    Option<Result<Vec<u8>, SftpError>>,
) {
    tokio::join!(handle.read(offset, length), async {
        match parallel {
            Some(reader) => Some(reader.read(offset, length).await),
            None => None,
        }
    })
}

impl SftpClient {
    // Pool one verifier SFTP subsystem per session. Prefer a second channel on
    // the authenticated SSH connection: it has an independent request loop
    // without another login. If the server cannot open that channel, use a
    // second SSH connection. A timed-out session is terminal for the job, so
    // never spend a login on its verifier.
    async fn verifier_client(&self) -> Option<SftpClient> {
        if self.has_timed_out() {
            return None;
        }
        let mut slot = self.0.verifier.lock().await;
        if let Some(client) = slot.as_ref().filter(|client| !client.is_retired()) {
            return Some(client.clone());
        }
        *slot = None;
        if let Some(ssh) = self.0.ssh.as_ref() {
            if let Ok(stream) = open_sftp_channel(ssh).await {
                if let Ok(client) = Self::init_with_timeout(
                    stream,
                    None,
                    self.0.setup_timeout,
                    Arc::clone(&self.0.timed_out),
                    None,
                )
                .await
                {
                    *slot = Some(client.clone());
                    return Some(client);
                }
            }
        }
        if self.has_timed_out() {
            return None;
        }
        let options = self.0.connection_options.as_ref()?;
        let client = Self::connect_inner(options, None, None, Arc::clone(&self.0.timed_out))
            .await
            .ok()?;
        *slot = Some(client.clone());
        Some(client)
    }

    // The caller binds this handle to the mounted stage with the same fresh
    // challenge used by the upload handle.
    async fn open_parallel_readback(&self, path: &str) -> Option<Arc<SftpHandle>> {
        tokio::time::timeout(self.0.setup_timeout, async {
            self.verifier_client()
                .await?
                .open_handle(path, Some(OpenFlags::READ))
                .await
                .ok()
                .map(Arc::new)
        })
        .await
        .ok()
        .flatten()
    }

    async fn open_empty_stage(&self, path: &str) -> Option<Arc<SftpHandle>> {
        let handle = self
            .open_handle(path, Some(OpenFlags::READ | OpenFlags::WRITE))
            .await
            .ok()?;
        let id = handle.id.as_ref()?;
        let attrs = self.0.reply(self.0.raw.fstat(id).await).ok()?.attrs;
        (attrs.file_type().is_file() && attrs.size == Some(0)).then(|| Arc::new(handle))
    }

    /// Open without create or truncate. Bind the SSH handle to the mounted
    /// writer with a fresh challenge written *after* opening the SFTP handle.
    /// `false` leaves the input untouched and the stage empty for mount I/O.
    pub async fn try_upload_stage(
        &self,
        path: &str,
        stage: &mut tokio::fs::File,
        reader: Pin<&mut (dyn AsyncRead + Send)>,
        length: u64,
        upload: StageUpload<'_>,
    ) -> io::Result<bool> {
        let (is_move, readback, trace) = match upload {
            StageUpload::Move { readback, trace } => (true, readback, trace),
            StageUpload::Copy => (false, None, None),
        };
        // Flushing the mounted descriptor need not commit another server's
        // writes. Fall back before touching the input if we cannot sync them.
        if is_move && !self.0.fsync {
            return Ok(false);
        }
        let raw = &self.0.raw;
        let wants_parallel = is_move && readback.is_some() && length > EARLY_STAGE_SYNC_BYTES;
        let open_parallel = async {
            if wants_parallel {
                self.open_parallel_readback(path).await
            } else {
                None
            }
        };
        // Bind the mounted stage while the verifier connection is still
        // being set up: neither side waits for the other until both handles
        // must observe the challenge. `None` leaves the input untouched and
        // the stage empty for mount I/O.
        let prelude = async {
            if !matches!(self.lstat(path).await, Ok(attrs) if attrs.file_type().is_file() && attrs.size == Some(0))
            {
                return Ok(None);
            }
            let Some(handle) = self.open_empty_stage(path).await else {
                return Ok(None);
            };
            let id = handle.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
            let header = DATA_HEADER + 4 + id.as_bytes().len() as u64 + 8;
            let Some(write_size) =
                payload_size(self.0.limits.packet_len, self.0.limits.write_len, header)
            else {
                let _ = handle.finish_transfer().await;
                return Ok(None);
            };
            let mut challenge = [0; 32];
            if self.0.read_size < challenge.len() {
                let _ = handle.finish_transfer().await;
                return Ok(None);
            }
            let window = transfer_window(write_size);
            if self.has_timed_out() {
                let _ = handle.finish_transfer().await;
                return Ok(None);
            }
            getrandom::fill(&mut challenge)
                .map_err(|_| std::io::Error::other("cannot bind upload stage"))?;
            // A truncate to zero can force the entire subsequent copy to disk
            // at CLOSE (ext4 auto_da_alloc). For multi-packet copies put the
            // challenge beyond the first packet instead. Shrinking away the
            // challenge leaves a hole which the first WRITE fills; the stage
            // must still grow to pass the final size check. Move uploads sync
            // the completed remote file.
            let offset = if !is_move && length >= write_size as u64 + challenge.len() as u64 {
                stage.seek(io::SeekFrom::Start(write_size as u64)).await?
            } else {
                0
            };
            stage.write_all(&challenge).await?;
            stage.flush().await?;
            Ok(Some((handle, offset, window, write_size, challenge)))
        };
        let (parallel_candidate, prelude_result) = tokio::join!(open_parallel, prelude);
        let (handle, offset, window, write_size, challenge) = match prelude_result {
            Ok(Some(parts)) => parts,
            Ok(None) => {
                if let Some(reader) = parallel_candidate {
                    let _ = reader.finish_transfer().await;
                }
                return Ok(false);
            }
            Err(error) => {
                if let Some(reader) = parallel_candidate {
                    // Report the bind error, but still await this CLOSE attempt
                    // instead of dropping the handle into a detached task.
                    let _ = reader.finish_transfer().await;
                }
                return Err(error);
            }
        };
        let id = handle.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
        // The peer read proves the mount challenge reached the bound handle.
        // On incoherent mounts, force writeback only after stale bytes or EOF,
        // then retry before falling back without touching the input.
        let mut challenge_reads = read_stage_challenge(
            &handle,
            parallel_candidate.as_deref(),
            offset,
            challenge.len() as u32,
        )
        .await;
        if challenge_needs_sync(&challenge_reads.0, &challenge) {
            stage.sync_data().await?;
            challenge_reads = read_stage_challenge(
                &handle,
                parallel_candidate.as_deref(),
                offset,
                challenge.len() as u32,
            )
            .await;
        }
        let (matched, parallel_match) = challenge_reads;
        // Truncate through the mount to discard cached challenge bytes.
        if !matches!(matched, Ok(bytes) if bytes == challenge) {
            let reset = async {
                stage.set_len(0).await?;
                stage.rewind().await
            };
            let close_parallel = async {
                match parallel_candidate {
                    Some(reader) => reader.finish_transfer().await,
                    None => Ok(()),
                }
            };
            let (reset_result, parallel_result, writer_result) =
                tokio::join!(reset, close_parallel, handle.finish_transfer());
            reset_result?;
            parallel_result?;
            writer_result?;
            return Ok(false);
        }
        let mut parallel_handle = match (parallel_candidate, parallel_match) {
            (Some(reader), Some(Ok(bytes))) if bytes == challenge => Some(reader),
            (Some(reader), _) => {
                reader.finish_transfer().await?;
                None
            }
            (None, _) => None,
        };
        if let (Some(trace), Some(reader)) = (trace, parallel_handle.as_ref()) {
            trace.set_transfer_parameters(StageUploadTransferParameters {
                read_payload_bytes: reader.session.read_size,
                write_payload_bytes: write_size,
                read_request_window: transfer_window(reader.session.read_size),
                write_request_window: window,
            });
        }
        let reset_result = async {
            stage.set_len(offset).await?;
            if self.0.reply(raw.fstat(id).await)?.attrs.size != Some(offset) {
                return Err(io::Error::other("SFTP stage reset not visible"));
            }
            Ok::<(), io::Error>(())
        }
        .await;
        if let Err(error) = reset_result {
            let close_parallel = async {
                match parallel_handle.take() {
                    Some(reader) => reader.finish_transfer().await,
                    None => Ok(()),
                }
            };
            let _ = tokio::join!(close_parallel, handle.finish_transfer());
            return Err(error);
        }
        if is_move {
            // Move uploads may omit all-zero ranges. Pre-size the fresh stage
            // through the mount first so those ranges are guaranteed holes,
            // and require the bound SFTP handle to observe the same length
            // before consuming any source bytes.
            let prepared = async {
                stage.set_len(length).await?;
                Ok::<bool, io::Error>(self.0.reply(raw.fstat(id).await)?.attrs.size == Some(length))
            }
            .await;
            match prepared {
                Ok(true) => {}
                Ok(false) => {
                    let reset = async {
                        stage.set_len(0).await?;
                        stage.rewind().await
                    };
                    let close_parallel = async {
                        match parallel_handle.take() {
                            Some(reader) => reader.finish_transfer().await,
                            None => Ok(()),
                        }
                    };
                    let (reset_result, parallel_result, writer_result) =
                        tokio::join!(reset, close_parallel, handle.finish_transfer());
                    reset_result?;
                    parallel_result?;
                    writer_result?;
                    return Ok(false);
                }
                Err(error) => {
                    let close_parallel = async {
                        match parallel_handle.take() {
                            Some(reader) => reader.finish_transfer().await,
                            None => Ok(()),
                        }
                    };
                    let _ = tokio::join!(close_parallel, handle.finish_transfer());
                    return Err(error);
                }
            }
        }

        // Read through the separately bound subsystem when available; the
        // original writer handle remains the safe fallback for servers that
        // reject an additional session channel.
        let (progress, gate) = is_move.then(|| tokio::sync::watch::channel(0_u64)).unzip();
        let wrote_any = is_move.then(|| Arc::new(AtomicBool::new(false)));
        let upload_trace = trace;
        let writeback_trace = trace;
        let close_trace = trace;
        let upload_wrote_any = wrote_any.as_ref().map(Arc::clone);
        let upload = async move {
            let mut pending = BTreeMap::new();
            let mut prefix = 0;
            let mut writes: stream::FuturesUnordered<WriteAck<'_>> =
                stream::FuturesUnordered::new();
            let session = &self.0;
            let mut data = vec![0; length.min(write_size as u64) as usize];
            let mut reader = reader;
            for offset in (0..length).step_by(write_size) {
                let count = (length - offset).min(write_size as u64) as usize;
                // Keep the same partial read across replies. A paused source
                // must not hide a rejected WRITE or its timeout. Count replies
                // behind a gap against the window too, bounding reordering.
                let read = reader.read_exact(&mut data[..count]);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        biased;
                        Some(result) = writes.next(), if !writes.is_empty() => {
                            note_ack(
                                &mut pending,
                                &mut prefix,
                                progress.as_ref(),
                                upload_wrote_any.as_deref(),
                                result,
                                length,
                                write_size,
                            )?;
                        }
                        result = &mut read, if writes.len() + pending.len() < window => { result?; break; }
                    }
                }
                if is_move && data[..count].iter().all(|byte| *byte == 0) {
                    // The stage is fresh and already sized, so this range is
                    // a zero-filled hole. Mark it acknowledged for the full
                    // readback verifier without sending redundant SFTP data.
                    note_ack(
                        &mut pending,
                        &mut prefix,
                        progress.as_ref(),
                        upload_wrote_any.as_deref(),
                        (offset, Ok(()), false),
                        length,
                        write_size,
                    )?;
                } else {
                    let framing = raw.write_nowait(id, offset, &data[..count])?;
                    writes.push(Box::pin(async move {
                        (
                            offset,
                            session
                                .reply(framing.await)
                                .map(|_| ())
                                .map_err(io::Error::from),
                            true,
                        )
                    }));
                }
            }
            let drain = async {
                while let Some(result) = writes.next().await {
                    note_ack(
                        &mut pending,
                        &mut prefix,
                        progress.as_ref(),
                        upload_wrote_any.as_deref(),
                        result,
                        length,
                        write_size,
                    )?;
                }
                let mut extra = [0; 1];
                if reader.read(&mut extra).await? != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "upload source grew",
                    ));
                }
                Ok::<(), io::Error>(())
            };
            let sync = async {
                if is_move {
                    // All WRITE packets are already queued on this SFTP
                    // subsystem. Keep the final durability barrier in that
                    // request order, but overlap it with the remaining ACKs.
                    if let Some(trace) = upload_trace {
                        trace.mark(StageUploadEvent::FsyncStarted);
                    }
                    self.0.reply(raw.fsync(id).await)?;
                    if let Some(trace) = upload_trace {
                        trace.mark(StageUploadEvent::FsyncFinished);
                    }
                }
                Ok::<(), io::Error>(())
            };
            tokio::try_join!(drain, sync)?;
            let attrs = self.0.reply(raw.fstat(id).await)?.attrs;
            if let Some(trace) = upload_trace {
                trace.mark(StageUploadEvent::FinalFstatFinished);
            }
            if attrs.size != Some(length) {
                return Err(io::Error::other("SFTP stage length changed"));
            }
            Ok(())
        };
        let early_stage_sync: BoxFuture<'_, io::Result<()>> = if length > EARLY_STAGE_SYNC_BYTES {
            if let (Some(gate), Ok(mount_stage)) = (gate.as_ref(), stage.try_clone().await) {
                let mut acknowledged = gate.clone();
                let wrote_any = Arc::clone(wrote_any.as_ref().expect("move write tracking"));
                // Clone the already-open mount handle, never reopen the staging
                // pathname. Hint writeback for each acknowledged range while
                // later writes continue; existing completion checks and the
                // move-only final server fsync still gate publication.
                Box::pin(async move {
                    let mut scheduled = 0_u64;
                    let mut full_sync_seen = false;
                    while scheduled < length {
                        let target = if full_sync_seen {
                            scheduled.saturating_add(EARLY_STAGE_SYNC_BYTES).min(length)
                        } else {
                            scheduled.saturating_add(1)
                        };
                        // Copy the prefix out before awaiting the hint.
                        let prefix = match acknowledged.wait_for(|p| *p >= target).await {
                            Ok(prefix) => *prefix,
                            // Upload completion or its error settles the stage.
                            Err(_) => break,
                        };
                        let Some(end) =
                            next_writeback_end(scheduled, prefix, length, full_sync_seen)
                        else {
                            break;
                        };
                        if wrote_any.load(Ordering::Relaxed) {
                            let hint = iris_platform_integration::copy::hint_writeback(
                                &mount_stage,
                                scheduled,
                                end,
                            )
                            .await;
                            if let Some(trace) = writeback_trace {
                                trace.mark(StageUploadEvent::WritebackHintFinished);
                            }
                            full_sync_seen |=
                                hint == iris_platform_integration::copy::WritebackHint::FullSync;
                        }
                        scheduled = end;
                    }
                    Ok(())
                })
            } else {
                Box::pin(async { Ok(()) })
            }
        } else {
            Box::pin(async { Ok(()) })
        };
        let transfer_result = if let Some(observe) = readback {
            let verifier = parallel_handle.as_ref().unwrap_or(&handle);
            let chunks = Arc::clone(verifier).transfer_chunks(length, gate.clone());
            let mut stream = StreamReader::new(chunks);
            let result =
                tokio::try_join!(upload, early_stage_sync, observe.verify(stage, &mut stream))
                    .map(|_| ());
            // Release the stream's handle clone so finish_transfer can take
            // sole ownership below.
            drop(stream);
            result
        } else {
            tokio::try_join!(upload, early_stage_sync).map(|_| ())
        };
        // CLOSE must precede publication, for the parallel handle too: await
        // both (and surface their errors) instead of dropping them into a
        // detached task while the caller renames the stage through the mount.
        let parallel_close = async {
            match parallel_handle.take() {
                Some(reader) => {
                    if let Some(trace) = close_trace {
                        trace.mark(StageUploadEvent::ReadbackCloseStarted);
                    }
                    let result = reader.finish_transfer().await;
                    if let Some(trace) = close_trace {
                        trace.mark(StageUploadEvent::ReadbackCloseFinished);
                    }
                    result
                }
                None => Ok(()),
            }
        };
        let writer_close = async {
            if let Some(trace) = close_trace {
                trace.mark(StageUploadEvent::UploadCloseStarted);
            }
            let result = handle.finish_transfer().await;
            if let Some(trace) = close_trace {
                trace.mark(StageUploadEvent::UploadCloseFinished);
            }
            result
        };
        let (parallel_result, writer_result) = tokio::join!(parallel_close, writer_close);
        parallel_result?;
        transfer_result?;
        writer_result?;
        Ok(true)
    }
}

#[cfg(test)]
mod writeback_tests {
    use super::{next_writeback_end, EARLY_STAGE_SYNC_BYTES};

    #[test]
    fn ranged_hints_follow_acknowledged_prefixes() {
        let length = EARLY_STAGE_SYNC_BYTES * 3;
        assert_eq!(
            next_writeback_end(0, 256 * 1024, length, false),
            Some(256 * 1024)
        );
        assert_eq!(
            next_writeback_end(256 * 1024, EARLY_STAGE_SYNC_BYTES * 2, length, false),
            Some(EARLY_STAGE_SYNC_BYTES + 256 * 1024)
        );
    }

    #[test]
    fn full_sync_hints_wait_for_intervals_and_one_tail() {
        let start = 256 * 1024;
        let interval_end = start + EARLY_STAGE_SYNC_BYTES;
        let length = interval_end + 512 * 1024;
        assert_eq!(
            next_writeback_end(start, interval_end - 1, length, true),
            None
        );
        assert_eq!(
            next_writeback_end(start, interval_end, length, true),
            Some(interval_end)
        );
        assert_eq!(
            next_writeback_end(interval_end, length - 1, length, true),
            None
        );
        assert_eq!(
            next_writeback_end(interval_end, length, length, true),
            Some(length)
        );
    }
}
