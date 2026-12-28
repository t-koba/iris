//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use std::collections::BTreeMap;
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
    },
}

// Advance the contiguous acknowledged prefix. WRITE replies may finish out
// of order; only a prefix with every earlier range acknowledged is readable
// back safely on the verifier channel.
type WriteAck<'a> = Pin<Box<dyn Future<Output = (u64, io::Result<()>)> + Send + 'a>>;

fn note_ack(
    pending: &mut BTreeMap<u64, u64>,
    prefix: &mut u64,
    acked: Option<&tokio::sync::watch::Sender<u64>>,
    (offset, reply): (u64, io::Result<()>),
    length: u64,
    write_size: usize,
) -> io::Result<()> {
    reply?;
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
        let (is_move, readback) = match upload {
            StageUpload::Move { readback } => (true, readback),
            StageUpload::Copy => (false, None),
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
            if let Some(reader) = parallel_candidate {
                reader.finish_transfer().await?;
            }
            stage.set_len(0).await?;
            stage.rewind().await?;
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
        let reset_result = async {
            stage.set_len(offset).await?;
            if self.0.reply(raw.fstat(id).await)?.attrs.size != Some(offset) {
                return Err(io::Error::other("SFTP stage reset not visible"));
            }
            Ok::<(), io::Error>(())
        }
        .await;
        if let Err(error) = reset_result {
            if let Some(reader) = parallel_handle.take() {
                let _ = reader.finish_transfer().await;
            }
            return Err(error);
        }

        // Read through the separately bound subsystem when available; the
        // original writer handle remains the safe fallback for servers that
        // reject an additional session channel.
        let (progress, gate) = is_move.then(|| tokio::sync::watch::channel(0_u64)).unzip();
        let upload = async move {
            let mut pending = BTreeMap::new();
            let mut prefix = 0;
            let mut writes: stream::FuturesUnordered<WriteAck<'_>> =
                stream::FuturesUnordered::new();
            let session = &self.0;
            // Queue a server fsync for each completed interval of
            // acknowledged writes, so the flush overlaps the remaining
            // writes and the readback instead of tailing the transfer.
            // The final fsync below still gates publication.
            let mut syncs: stream::FuturesUnordered<
                Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>,
            > = stream::FuturesUnordered::new();
            let mut next_sync_at = EARLY_STAGE_SYNC_BYTES;
            macro_rules! queue_due_syncs {
                () => {
                    if is_move {
                        while prefix >= next_sync_at && next_sync_at < length {
                            syncs.push(Box::pin(async move {
                                session.reply(raw.fsync(id).await)?;
                                Ok::<(), io::Error>(())
                            }));
                            next_sync_at += EARLY_STAGE_SYNC_BYTES;
                        }
                    }
                };
            }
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
                            note_ack(&mut pending, &mut prefix, progress.as_ref(), result, length, write_size)?;
                            queue_due_syncs!();
                        }
                        Some(result) = syncs.next(), if !syncs.is_empty() => {
                            result?;
                        }
                        result = &mut read, if writes.len() + pending.len() < window => { result?; break; }
                    }
                }
                let framing = raw.write_nowait(id, offset, &data[..count])?;
                writes.push(Box::pin(async move {
                    (
                        offset,
                        session
                            .reply(framing.await)
                            .map(|_| ())
                            .map_err(io::Error::from),
                    )
                }));
            }
            let drain = async {
                while let Some(result) = writes.next().await {
                    note_ack(
                        &mut pending,
                        &mut prefix,
                        progress.as_ref(),
                        result,
                        length,
                        write_size,
                    )?;
                    queue_due_syncs!();
                }
                while let Some(result) = syncs.next().await {
                    result?;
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
                    self.0.reply(raw.fsync(id).await)?;
                }
                Ok::<(), io::Error>(())
            };
            tokio::try_join!(drain, sync)?;
            if self.0.reply(raw.fstat(id).await)?.attrs.size != Some(length) {
                return Err(io::Error::other("SFTP stage length changed"));
            }
            Ok(())
        };
        let early_stage_sync: BoxFuture<'_, io::Result<()>> = if length > EARLY_STAGE_SYNC_BYTES {
            if let (Some(gate), Ok(mount_stage)) = (gate.as_ref(), stage.try_clone().await) {
                let mut acknowledged = gate.clone();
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
                        let hint = iris_platform_integration::copy::hint_writeback(
                            &mount_stage,
                            scheduled,
                            end,
                        )
                        .await;
                        full_sync_seen |=
                            hint == iris_platform_integration::copy::WritebackHint::FullSync;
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
                Some(reader) => reader.finish_transfer().await,
                None => Ok(()),
            }
        };
        let (parallel_result, writer_result) =
            tokio::join!(parallel_close, handle.finish_transfer());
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
