//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub enum StageUpload<'a> {
    Copy,
    /// Windows verifies the held installation instead of the private stage.
    Move {
        readback: Option<&'a mut dyn iris_core_domain::types::read_handle::StageReadback>,
    },
}

impl SftpClient {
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
        // Flushing the mounted descriptor need not commit another server's
        // writes. Fall back before touching the input if we cannot sync them.
        if matches!(upload, StageUpload::Move { .. }) && !self.0.fsync {
            return Ok(false);
        }
        if !matches!(self.lstat(path).await, Ok(attrs) if attrs.file_type().is_file() && attrs.size == Some(0))
        {
            return Ok(false);
        }
        let Ok(handle) = self
            .open_handle(path, Some(OpenFlags::READ | OpenFlags::WRITE))
            .await
        else {
            return Ok(false);
        };
        let handle = Arc::new(handle);
        let id = handle.id.as_ref().ok_or(SftpError::UnexpectedPacket)?;
        let raw = &self.0.raw;
        if !matches!(raw.fstat(id).await, Ok(reply) if reply.attrs.file_type().is_file() && reply.attrs.size == Some(0))
        {
            return Ok(false);
        }
        let mut challenge = [0; 32];
        let limits = self.0.limits;
        let header = DATA_HEADER + 4 + id.as_bytes().len() as u64 + 8;
        let Some(write_size) = payload_size(limits.packet_len, limits.write_len, header) else {
            return Ok(false);
        };
        if self.0.read_size < challenge.len() {
            return Ok(false);
        }
        getrandom::fill(&mut challenge)
            .map_err(|_| std::io::Error::other("cannot bind upload stage"))?;
        stage.write_all(&challenge).await?;
        stage.flush().await?;
        stage.sync_all().await?;
        let matched =
            matches!(handle.read(0, challenge.len() as u32).await, Ok(data) if data == challenge);
        // Truncate through the mount to discard cached challenge bytes.
        // We need the server to see the reset, not a durable empty file.
        stage.set_len(0).await?;
        if !matched {
            stage.rewind().await?;
            return Ok(false);
        }
        if raw.fstat(id).await?.attrs.size != Some(0) {
            return Err(io::Error::other("SFTP stage reset not visible"));
        }

        // Bounded parallel requests, all acknowledged before CLOSE. No retry
        // through the mount once the source has been consumed.
        let window = transfer_window(write_size);
        let mut writes = stream::FuturesUnordered::new();
        let mut data = vec![0; length.min(write_size as u64) as usize];
        let mut reader = reader;
        for offset in (0..length).step_by(write_size) {
            if writes.len() == window {
                writes.next().await.expect("full write window")?;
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
                        Some(reply) = writes.next(), if !writes.is_empty() => { reply?; }
                        result = &mut read => { result?; break; }
                    }
                }
            }
            // The session frames the borrowed bytes immediately. Only the
            // acknowledgements remain in flight, not a task per packet.
            writes.push(raw.write_nowait(id, offset, &data[..count])?);
        }
        while let Some(result) = writes.next().await {
            result?;
        }
        if reader.read(&mut [0]).await? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upload source grew",
            ));
        }
        if raw.fstat(id).await?.attrs.size != Some(length) {
            return Err(io::Error::other("SFTP stage length changed"));
        }
        if matches!(upload, StageUpload::Move { .. }) {
            raw.fsync(id).await?;
        }
        if let StageUpload::Move {
            readback: Some(observe),
        } = upload
        {
            // Verify only after every WRITE was acknowledged. A fresh path
            // open could read a different file than the challenge-bound one.
            let chunks = Arc::clone(&handle)
                .transfer_chunks(length)
                .map(|chunk| chunk.map(Cursor::new));
            observe
                .verify(stage, &mut StreamReader::new(chunks))
                .await?;
        }
        Arc::try_unwrap(handle)
            .map_err(|_| io::Error::other("upload handle still in use"))?
            .close()
            .await?;
        Ok(true)
    }
}
