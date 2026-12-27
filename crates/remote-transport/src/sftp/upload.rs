//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use std::collections::BTreeMap;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const EARLY_STAGE_SYNC_BYTES: u64 = 8 * 1024 * 1024;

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
    // A separate subsystem gets an independent server request loop for the
    // readback stream. The caller binds its opened handle to the mounted stage
    // with the same fresh challenge used by the upload handle.
    async fn open_parallel_readback(&self, path: &str) -> Option<Arc<SftpHandle>> {
        let ssh = self.0.ssh.as_ref()?;
        tokio::time::timeout(self.0.setup_timeout, async {
            let stream = open_sftp_channel(ssh).await.ok()?;
            let client = SftpClient::init_with_timeout(
                stream,
                None,
                self.0.setup_timeout,
                Arc::clone(&self.0.timed_out),
            )
            .await
            .ok()?;
            client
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
        if !matches!(self.lstat(path).await, Ok(attrs) if attrs.file_type().is_file() && attrs.size == Some(0))
        {
            return Ok(false);
        }
        let Some(handle) = self.open_empty_stage(path).await else {
            return Ok(false);
        };
        let id = handle.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
        let raw = &self.0.raw;
        let mut challenge = [0; 32];
        let limits = self.0.limits;
        let header = DATA_HEADER + 4 + id.as_bytes().len() as u64 + 8;
        let Some(write_size) = payload_size(limits.packet_len, limits.write_len, header) else {
            return Ok(false);
        };
        if self.0.read_size < challenge.len() {
            return Ok(false);
        }
        let window = transfer_window(write_size);
        if self.has_timed_out() {
            return Ok(false);
        }
        getrandom::fill(&mut challenge)
            .map_err(|_| std::io::Error::other("cannot bind upload stage"))?;
        // A truncate to zero can force the entire subsequent copy to disk
        // at CLOSE (ext4 auto_da_alloc). For multi-packet copies put the
        // challenge beyond the first packet instead. Shrinking away the
        // challenge leaves a hole which the first WRITE fills; the stage
        // must still grow to pass the final size check. Move uploads sync
        // the completed remote file.
        let wants_parallel = is_move && readback.is_some() && length > EARLY_STAGE_SYNC_BYTES;
        let open_parallel = async {
            if wants_parallel {
                self.open_parallel_readback(path).await
            } else {
                None
            }
        };
        let bind_stage = async {
            let offset = if !is_move && length >= write_size as u64 + challenge.len() as u64 {
                stage.seek(io::SeekFrom::Start(write_size as u64)).await?
            } else {
                0
            };
            stage.write_all(&challenge).await?;
            stage.flush().await?;
            Ok::<_, io::Error>(offset)
        };
        // Opening the readback channel while the mount handle writes the
        // challenge keeps setup off the payload's critical path. Both SFTP
        // handles must observe the challenge before either can carry data.
        let (parallel_candidate, bind_result) = tokio::join!(open_parallel, bind_stage);
        let offset = match bind_result {
            Ok(offset) => offset,
            Err(error) => {
                if let Some(reader) = parallel_candidate {
                    // Report the bind error, but still await this CLOSE attempt
                    // instead of dropping the handle into a detached task.
                    let _ = reader.finish_transfer().await;
                }
                return Err(error);
            }
        };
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
            while let Some(result) = writes.next().await {
                note_ack(
                    &mut pending,
                    &mut prefix,
                    progress.as_ref(),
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
            if self.0.reply(raw.fstat(id).await)?.attrs.size != Some(length) {
                return Err(io::Error::other("SFTP stage length changed"));
            }
            if is_move {
                self.0.reply(raw.fsync(id).await)?;
            }
            Ok(())
        };
        let early_stage_sync: BoxFuture<'_, io::Result<()>> = if length > EARLY_STAGE_SYNC_BYTES {
            if let (Some(gate), Ok(mount_stage)) = (gate.as_ref(), stage.try_clone().await) {
                let mut acknowledged = gate.clone();
                // Clone the already-open mount handle, never reopen the staging
                // pathname. Hint writeback for each acknowledged range while
                // later writes continue; the final server fsync below remains
                // mandatory before the stage can be published.
                Box::pin(async move {
                    let mut scheduled = 0_u64;
                    while scheduled < length {
                        // Copy the prefix out before awaiting the hint.
                        let prefix = match acknowledged.wait_for(|p| *p > scheduled).await {
                            Ok(prefix) => *prefix,
                            // The upload finished or failed; its mandatory
                            // final sync (or the error) settles the stage.
                            Err(_) => break,
                        };
                        let end = prefix.min(scheduled + EARLY_STAGE_SYNC_BYTES).min(length);
                        iris_platform_integration::copy::hint_writeback(
                            &mount_stage,
                            scheduled,
                            end,
                        )
                        .await;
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
        // it (and surface its error) instead of dropping it into a detached
        // task while the caller renames the stage through the mount.
        if let Some(reader) = parallel_handle.take() {
            reader.finish_transfer().await?;
        }
        transfer_result?;
        handle.finish_transfer().await?;
        Ok(true)
    }
}
