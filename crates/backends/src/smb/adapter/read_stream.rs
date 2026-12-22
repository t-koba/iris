//! The native SMB read stream handed out for file reads.

use super::*;

#[derive(Clone)]
pub(super) enum NativeSmbReadSource {
    Owned(SmbHandle),
    Pinned(Arc<SmbMoveSourcePin>),
}

pub(super) struct NativeSmbReadStream {
    native: SmbNativeSession,
    pool: Arc<SmbPool>,
    source: Option<NativeSmbReadSource>,
    next_offset: u64,
    remaining: u64,
    buffer: Vec<u8>,
    buffer_offset: usize,
    read_future: Option<ReadChunkFuture>,
    close_future: Option<CloseFileFuture>,
    failed: bool,
}

impl NativeSmbReadStream {
    pub(super) fn open(
        pool: Arc<SmbPool>,
        native: SmbNativeSession,
        source: NativeSmbReadSource,
        total_size: u64,
        range: Option<ByteRange>,
        mut initial_data: Vec<u8>,
    ) -> ReadHandle {
        let offset = range.as_ref().map_or(0, |range| range.offset);
        let available = total_size.saturating_sub(offset);
        let length = range
            .as_ref()
            .and_then(|range| range.length)
            .unwrap_or(available)
            .min(available);
        initial_data.truncate(usize::try_from(length).unwrap_or(usize::MAX));
        ReadHandle {
            stream: Box::pin(Self {
                native,
                pool,
                source: Some(source),
                next_offset: offset.saturating_add(initial_data.len() as u64),
                remaining: length - initial_data.len() as u64,
                buffer: initial_data,
                buffer_offset: 0,
                read_future: None,
                close_future: None,
                failed: false,
            }),
            content_length: Some(length),
            content_range: range,
        }
    }

    fn poll_buffer(&mut self, read_buf: &mut ReadBuf<'_>) -> bool {
        if self.buffer_offset >= self.buffer.len() {
            self.buffer.clear();
            self.buffer_offset = 0;
            return false;
        }

        let available = self.buffer.len() - self.buffer_offset;
        let to_copy = available.min(read_buf.remaining());
        read_buf.put_slice(&self.buffer[self.buffer_offset..self.buffer_offset + to_copy]);
        self.buffer_offset += to_copy;
        true
    }

    fn start_next_read(&mut self) {
        let source = self.source.clone().expect("SMB read source before EOF");
        const PIPELINE_DEPTH: usize = 8;
        let mut ranges = Vec::with_capacity(PIPELINE_DEPTH);
        for _ in 0..PIPELINE_DEPTH {
            if self.remaining == 0 {
                break;
            }
            let length = self.remaining.min(u64::from(DEFAULT_READ_CHUNK_LENGTH)) as u32;
            ranges.push(SmbReadRange {
                offset: self.next_offset,
                length,
            });
            self.next_offset = self.next_offset.saturating_add(u64::from(length));
            self.remaining -= u64::from(length);
        }
        let actor = self.native.actor.clone();
        let pool = Arc::clone(&self.pool);
        let generation = self.native.generation;
        self.read_future = Some(Box::pin(async move {
            let pin_file;
            let file = match &source {
                NativeSmbReadSource::Owned(file) => file,
                NativeSmbReadSource::Pinned(pin) => {
                    pin_file = pin.active_file().await.map_err(std::io::Error::other)?;
                    &*pin_file
                }
            };
            // Pipeline failures/cancellation can leave sibling READs in flight.
            // Invalidate before unlocking the pin so neither CLOSE nor SET_INFO
            // can race those requests on a usable generation.
            let mut guard = SmbGenerationGuard::new(&pool, generation);
            let chunks =
                read_file_ranges_pipelined(&actor, file, ranges.iter().copied(), PIPELINE_DEPTH)
                    .await
                    .map_err(std::io::Error::other)?;
            if matches!(source, NativeSmbReadSource::Pinned(_))
                && chunks
                    .iter()
                    .zip(&ranges)
                    .any(|(chunk, range)| chunk.len() != range.length as usize)
            {
                return Err(std::io::Error::other(
                    "SMB pinned read did not return the requested byte count",
                ));
            }
            guard.disarm();
            Ok(chunks.concat())
        }));
    }

    fn start_close(&mut self) {
        if let Some(NativeSmbReadSource::Owned(file)) = self.source.take() {
            self.close_future = Some(close_smb_file(&self.pool, &self.native, file));
        }
    }
}

impl AsyncRead for NativeSmbReadStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        read_buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let stream = self.get_mut();

        loop {
            if read_buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if stream.failed {
                return Poll::Ready(Err(std::io::Error::other("SMB read stream has failed")));
            }
            if stream.poll_buffer(read_buf) {
                return Poll::Ready(Ok(()));
            }

            if let Some(read_future) = stream.read_future.as_mut() {
                match read_future.as_mut().poll(cx) {
                    Poll::Ready(Ok(chunk)) => {
                        stream.read_future = None;
                        stream.buffer = chunk;
                        stream.buffer_offset = 0;
                        continue;
                    }
                    Poll::Ready(Err(error)) => {
                        stream.read_future = None;
                        stream.failed = true;
                        stream.source = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            if stream.remaining > 0 {
                stream.start_next_read();
                continue;
            }

            stream.start_close();
            if let Some(close_future) = stream.close_future.as_mut() {
                match close_future.as_mut().poll(cx) {
                    Poll::Ready(Ok(())) => {
                        stream.close_future = None;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(error)) => {
                        stream.close_future = None;
                        stream.failed = true;
                        return Poll::Ready(Err(std::io::Error::other(error)));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            return Poll::Ready(Ok(()));
        }
    }
}

impl Drop for NativeSmbReadStream {
    fn drop(&mut self) {
        if self.read_future.take().is_none() {
            if let Some(NativeSmbReadSource::Owned(file)) = self.source.take() {
                schedule_smb_file_close(&self.pool, &self.native, file);
            }
        }
    }
}
