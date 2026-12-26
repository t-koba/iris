//! Only fill an already-reserved stage. The mount owns publication and cleanup.
use super::*;
use futures_util::TryStreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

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
        readback: Option<&mut dyn iris_core_domain::types::read_handle::StageReadback>,
    ) -> io::Result<bool> {
        if !matches!(self.lstat(path).await, Ok(attrs) if attrs.file_type().is_file() && attrs.size == Some(0))
        {
            return Ok(false);
        }
        let Ok(mut handle) = self
            .open_handle(path, Some(OpenFlags::READ | OpenFlags::WRITE))
            .await
        else {
            return Ok(false);
        };
        let id = handle.id.as_deref().ok_or(SftpError::UnexpectedPacket)?;
        let raw = &self.0.raw;
        if !matches!(raw.fstat(id).await, Ok(reply) if reply.attrs.file_type().is_file() && reply.attrs.size == Some(0))
        {
            return Ok(false);
        }
        let mut challenge = [0; 32];
        getrandom::fill(&mut challenge)
            .map_err(|_| std::io::Error::other("cannot bind upload stage"))?;
        stage.write_all(&challenge).await?;
        stage.flush().await?;
        stage.sync_all().await?;
        let matched =
            matches!(handle.read(0, challenge.len() as u32).await, Ok(data) if data == challenge);
        stage.set_len(0).await?;
        stage.rewind().await?;
        stage.sync_all().await?;
        if !matched {
            return Ok(false);
        }

        // Bounded parallel requests, all acknowledged before CLOSE. No retry
        // through the mount once the source has been consumed.
        stream::try_unfold((reader, 0u64), |(mut reader, offset)| async move {
            let count = (length - offset).min(connection::SSH_MAX_PACKET_BYTES as u64) as usize;
            if count == 0 {
                if reader.read(&mut [0]).await? != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "upload source grew",
                    ));
                }
                return Ok(None);
            }
            let mut data = vec![0; count];
            reader.read_exact(&mut data).await?;
            Ok(Some(((offset, data), (reader, offset + count as u64))))
        })
        .try_for_each_concurrent(TRANSFER_WINDOW, |(offset, data)| async move {
            raw.write(id, offset, data).await?;
            Ok(())
        })
        .await?;
        if raw.fstat(id).await?.attrs.size != Some(length) {
            return Err(io::Error::other("SFTP stage length changed"));
        }
        if let Some(observe) = readback {
            // Verify only after every WRITE was acknowledged. A fresh path
            // open could read a different file than the challenge-bound one.
            observe.begin(stage).await?;
            let offsets = (0..length).step_by(connection::SSH_MAX_PACKET_BYTES);
            let mut chunks = stream::iter(offsets.chain([length]))
                .map(|offset| handle.transfer_chunk(offset, length))
                .buffered(TRANSFER_WINDOW);
            while let Some(data) = chunks.try_next().await? {
                observe.update(&data);
            }
        }
        handle.close().await?;
        Ok(true)
    }
}
