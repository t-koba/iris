//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use std::collections::BTreeMap;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub enum StageUpload<'a> {
    Copy,
    /// Windows verifies the held installation instead of the private stage.
    Move {
        readback: Option<&'a mut dyn iris_core_domain::types::read_handle::StageReadback>,
    },
}

// Each phase is a barrier. Drain both replies even on error, but don't
// charge an extra network round trip for the verification channel.
async fn both<T, F: Future<Output = io::Result<()>>>(
    writer: T,
    verifier: Option<T>,
    request: impl Fn(T) -> F,
) -> io::Result<()> {
    let Some(verifier) = verifier else {
        return request(writer).await;
    };
    let (write, read) = tokio::join!(request(writer), request(verifier));
    write.and(read)
}

// Advance the contiguous acknowledged prefix. WRITE replies may finish out
// of order; only a prefix with every earlier range acknowledged is readable
// back safely on the verifier channel.
type WriteAck<'a> = Pin<Box<dyn Future<Output = (u64, io::Result<()>)> + Send + 'a>>;

fn note_ack(
    pending: &mut BTreeMap<u64, u64>,
    prefix: &mut u64,
    acked: &tokio::sync::watch::Sender<u64>,
    offset: u64,
    count: u64,
    reply: io::Result<()>,
) -> io::Result<()> {
    reply?;
    pending.insert(offset, count);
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

impl SftpClient {
    // OpenSSH runs requests on one subsystem serially: a READ behind
    // FSYNC waits for disk. Try one more subsystem per login, not per file.
    async fn readback_channel(&self) -> Option<&Self> {
        let ssh = self.0.ssh.as_ref()?;
        self.0
            .readback
            .get_or_init(|| async {
                let setup = async {
                    let stream = open_sftp_channel(ssh).await.ok()?;
                    Self::init(stream, None).await.ok()
                };
                tokio::time::timeout(std::time::Duration::from_secs(KEEPALIVE_SECS), setup)
                    .await
                    .ok()
                    .flatten()
            })
            .await
            .as_ref()
    }

    async fn open_empty_stage(&self, path: &str, flags: OpenFlags) -> Option<Arc<SftpHandle>> {
        let handle = self.open_handle(path, Some(flags)).await.ok()?;
        let id = handle.id.as_ref()?;
        let attrs = self.0.reply(self.0.raw.fstat(id).await).ok()?.attrs;
        (attrs.file_type().is_file() && attrs.size == Some(0)).then(|| Arc::new(handle))
    }

    /// Open without create or truncate. Bind the SSH handle to the mounted
    /// writer with a fresh challenge written *after* opening both handles.
    /// `false` leaves the input untouched and the stage empty for mount I/O.
    pub async fn try_upload_stage(
        &self,
        path: &str,
        stage: &mut tokio::fs::File,
        reader: Pin<&mut (dyn AsyncRead + Send)>,
        length: u64,
        upload: StageUpload<'_>,
    ) -> io::Result<bool> {
        // Take the readback observer out once, up front: the overlapped
        // verification future borrows it for the whole payload, and the
        // sequential path below borrows it again after that future is done.
        let (is_move, mut readback) = match upload {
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
        let Some(handle) = self
            .open_empty_stage(path, OpenFlags::READ | OpenFlags::WRITE)
            .await
        else {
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
        let verifier = if is_move && readback.is_some() && length > (window * write_size) as u64 {
            match self.readback_channel().await {
                Some(channel) if channel.0.read_size >= challenge.len() => {
                    channel.open_empty_stage(path, OpenFlags::READ).await
                }
                _ => None,
            }
        } else {
            None
        };
        if self.has_timed_out() {
            return Ok(false);
        }
        getrandom::fill(&mut challenge)
            .map_err(|_| std::io::Error::other("cannot bind upload stage"))?;
        stage.write_all(&challenge).await?;
        stage.flush().await?;
        stage.sync_all().await?;
        // Both handles must see the same fresh challenge before either is trusted.
        let matched = both(&handle, verifier.as_ref(), |opened| async move {
            if opened.read(0, challenge.len() as u32).await? != challenge {
                return Err(io::Error::other("SFTP stage challenge mismatch"));
            }
            Ok(())
        })
        .await;
        // Truncate through the mount to discard cached challenge bytes.
        // We need the server to see the reset, not a durable empty file.
        stage.set_len(0).await?;
        if matched.is_err() {
            stage.rewind().await?;
            return Ok(false);
        }
        both(&handle, verifier.as_ref(), |opened| async move {
            let session = &opened.session;
            let bound = opened.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
            if session.reply(session.raw.fstat(bound).await)?.attrs.size != Some(0) {
                return Err(io::Error::other("SFTP stage reset not visible"));
            }
            Ok(())
        })
        .await?;

        // With a second channel, verification overlaps the payload: the
        // gated stream issues READs only for acknowledged ranges, in offset
        // order, through the handle bound above before the first byte.
        let (acked_tx, acked_rx) = tokio::sync::watch::channel(0_u64);
        let mut acked_pending = BTreeMap::new();
        let mut acked_prefix = 0_u64;
        // Declared before `verify` so the reader drops after the future
        // borrowing it; the sequential branch drops both explicitly first.
        let mut gated_reader = None;
        let mut verify: Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> =
            Box::pin(std::future::pending());
        let mut verifying = false;
        if let Some(channel) = &verifier {
            if let Some(observe) = readback.as_mut() {
                let bound = Arc::clone(channel);
                gated_reader = Some(StreamReader::new(
                    bound.gated_transfer_chunks(length, acked_rx),
                ));
                let fut =
                    observe.verify(stage, gated_reader.as_mut().expect("gated reader just set"));
                verify = Box::pin(fut);
                verifying = true;
            }
        }

        // Bounded parallel requests, all acknowledged before CLOSE. No retry
        // through the mount once the source has been consumed.
        let mut writes: stream::FuturesUnordered<WriteAck<'_>> = stream::FuturesUnordered::new();
        let session = &self.0;
        let mut data = vec![0; length.min(write_size as u64) as usize];
        let mut reader = reader;
        for offset in (0..length).step_by(write_size) {
            if writes.len() == window {
                tokio::select! {
                    biased;
                    result = writes.next() => {
                        let (done, reply) = result.expect("full write window");
                        note_ack(
                            &mut acked_pending,
                            &mut acked_prefix,
                            &acked_tx,
                            done,
                            (length - done).min(write_size as u64),
                            reply,
                        )?;
                    }
                    result = &mut verify, if verifying => {
                        verifying = false;
                        result?;
                    }
                }
            }
            let count = (length - offset).min(write_size as u64) as usize;
            // A paused source must not hide a rejected WRITE or its timeout.
            // Keep the same read across replies: read_exact can be partial.
            {
                let read = reader.read_exact(&mut data[..count]);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        biased;
                        Some(result) = writes.next(), if !writes.is_empty() => {
                            let (done, reply) = result;
                            note_ack(
                                &mut acked_pending,
                                &mut acked_prefix,
                                &acked_tx,
                                done,
                                (length - done).min(write_size as u64),
                                reply,
                            )?;
                        }
                        result = &mut verify, if verifying => {
                            verifying = false;
                            result?;
                        }
                        result = &mut read => { result?; break; }
                    }
                }
            }
            // The session frames the borrowed bytes immediately. Only the
            // acknowledgements remain in flight, not a task per packet.
            let framing = raw.write_nowait(id, offset, &data[..count])?;
            // Tag each reply with its offset so the verifier gate can track
            // the contiguous acknowledged prefix. The session frames the
            // borrowed bytes immediately; the reply future owns no buffer.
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
            let (done, reply) = result;
            note_ack(
                &mut acked_pending,
                &mut acked_prefix,
                &acked_tx,
                done,
                (length - done).min(write_size as u64),
                reply,
            )?;
        }
        if reader.read(&mut [0]).await? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upload source grew",
            ));
        }
        if self.0.reply(raw.fstat(id).await)?.attrs.size != Some(length) {
            return Err(io::Error::other("SFTP stage length changed"));
        }
        if is_move {
            // Always sync the writing handle; never reopen a path for verification.
            // With a second channel the readback verified each range as its
            // WRITE was acknowledged, during the payload; sync overlaps its tail.
            let sync = async {
                self.0.reply(raw.fsync(id).await)?;
                Ok::<_, io::Error>(())
            };
            if verifying {
                let _ = acked_tx.send(length);
                tokio::try_join!(sync, verify.as_mut())?;
                // The gated stream cloned the verifier handle; release it
                // (verify first: it borrows the reader) so finish_transfer
                // below sees the sole remaining strong reference.
                drop(verify);
                drop(gated_reader);
            } else if verifier.is_some() {
                // Verification already finished during the payload.
                sync.await?;
                drop(verify);
                drop(gated_reader);
            } else {
                drop(verify);
                drop(gated_reader);
                sync.await?;
                if let Some(observe) = readback.as_mut() {
                    let bound = verifier.as_ref().unwrap_or(&handle);
                    let chunks = Arc::clone(bound).transfer_chunks(length);
                    observe
                        .verify(stage, &mut StreamReader::new(chunks))
                        .await?;
                }
            }
        }
        both(handle, verifier, SftpHandle::finish_transfer).await?;
        Ok(true)
    }
}
