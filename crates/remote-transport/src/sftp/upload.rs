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
        let Ok(handle) = self
            .open_handle(path, Some(OpenFlags::READ | OpenFlags::WRITE))
            .await
        else {
            return Ok(false);
        };
        let handle = Arc::new(handle);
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
        let mut writes = tokio::task::JoinSet::new();
        let mut reader = reader;
        for offset in (0..length).step_by(connection::SSH_MAX_PACKET_BYTES) {
            if writes.len() == TRANSFER_WINDOW {
                writes.join_next().await.expect("full write window")??;
            }
            let count = (length - offset).min(connection::SSH_MAX_PACKET_BYTES as u64) as usize;
            let mut data = vec![0; count];
            reader.read_exact(&mut data).await?;
            let handle = Arc::clone(&handle);
            writes.spawn(async move {
                let id = handle.id.as_deref().ok_or(SftpError::UnexpectedPacket)?;
                handle.session.raw.write(id, offset, data).await.map(|_| ())
            });
        }
        if reader.read(&mut [0]).await? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upload source grew",
            ));
        }
        while let Some(result) = writes.join_next().await {
            result??;
        }
        if raw.fstat(id).await?.attrs.size != Some(length) {
            return Err(io::Error::other("SFTP stage length changed"));
        }
        if let Some(observe) = readback {
            // Verify only after every WRITE was acknowledged. A fresh path
            // open could read a different file than the challenge-bound one.
            observe.begin(stage).await?;
            let mut chunks = Arc::clone(&handle).transfer_chunks(length);
            while let Some(data) = chunks.try_next().await? {
                observe.update(&data);
            }
        }
        Arc::try_unwrap(handle)
            .map_err(|_| io::Error::other("upload handle still in use"))?
            .close()
            .await?;
        Ok(true)
    }
}
