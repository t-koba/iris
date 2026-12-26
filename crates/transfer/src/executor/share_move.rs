//! A mapped share cannot be reopened safely from a local recovery journal.
//! Hold the source through confirmation and keep it under the reviewed name.
use super::*;
use iris_backends::localfs::adapter::StageTransport;
use iris_backends::localfs::move_pin::windows::{MoveDestinationReservation, ShareSource};
use sha2::{Digest, Sha256};
use std::{io, path::Path, sync::OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct ShareMove {
    source: ShareSource,
    destination: MoveDestinationReservation,
}

impl ShareMove {
    pub fn new(source: ShareSource, destination: MoveDestinationReservation) -> Self {
        Self {
            source,
            destination,
        }
    }

    pub fn review(&self) -> (&Path, &Path, &Path) {
        let (source, recovery) = self.source.paths();
        (source, self.destination.physical_path(), recovery)
    }

    pub async fn confirm(
        mut self,
        download: Option<ReadHandle>,
        control: &TransferControl,
        progress: &watch::Sender<ProgressInfo>,
    ) -> Result<TransferResult, BackendError> {
        control.check_cancelled()?;
        let length = self.source.metadata().len();
        let modified = self.source.metadata().modified().map_err(internal)?;
        let mounted = self.source.reader().map_err(internal)?;
        let (input, comparison) = match download {
            Some(input) if input.content_length == Some(length) => (input, Some(mounted)),
            Some(_) => return Err(internal(io::Error::other("mapped source length changed"))),
            None => (
                ReadHandle {
                    stream: Box::pin(tokio::fs::File::from_std(mounted)),
                    content_length: Some(length),
                    content_range: None,
                },
                None,
            ),
        };
        let digest = Arc::new(OnceLock::new());
        let cancel = control.cancel_token();
        self.destination.set_stage_transport(CheckedDownload {
            comparison,
            digest: digest.clone(),
            cancel: cancel.clone(),
        });
        let (adapter, dst) = self.destination.relay_target();
        let mut result = client_relay_copy_from_handle(
            input,
            Some(modified),
            adapter,
            dst,
            progress,
            ConflictResolution::Fail,
            Some(control),
        )
        .await?;
        control.check_cancelled()?;
        let id = result
            .destination
            .as_ref()
            .ok_or_else(|| internal(io::Error::other("missing installation receipt")))?
            .key
            .stable_id
            .clone();
        let expected = digest
            .get()
            .ok_or_else(|| internal(io::Error::other("missing source checksum")))?;
        let (proposal, installed) = tokio::task::spawn_blocking(move || {
            self.destination.hold_install(&id).map(|file| (self, file))
        })
        .await
        .map_err(|e| internal(io::Error::other(e)))?
        .map_err(internal)?;
        let mut installed = tokio::fs::File::from_std(installed);
        let actual = tokio::select! {
            _ = cancel.cancelled() => return transfer_canceled(),
            hash = read_sha256(&mut installed) => hash.map_err(internal)?,
        };
        if &actual != expected {
            return Err(internal(io::Error::other("installed file changed")));
        }
        tokio::task::spawn_blocking(move || {
            let kept = proposal.source.retain(&cancel);
            drop((installed, proposal.destination));
            kept
        })
        .await
        .map_err(|e| internal(io::Error::other(e)))?
        .map_err(internal)?;
        result.removed_pinned_source = true;
        Ok(result)
    }
}

fn internal(error: io::Error) -> BackendError {
    BackendError::Internal(Box::new(error))
}

struct CheckedDownload {
    comparison: Option<std::fs::File>,
    digest: Arc<OnceLock<[u8; 32]>>,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl StageTransport for CheckedDownload {
    async fn try_write(
        &self,
        _: &Path,
        stage: &mut tokio::fs::File,
        mut input: Pin<&mut (dyn AsyncRead + Send)>,
        length: u64,
    ) -> io::Result<bool> {
        let mut mounted = self
            .comparison
            .as_ref()
            .map(std::fs::File::try_clone)
            .transpose()?
            .map(tokio::fs::File::from_std);
        let mut hash = Sha256::new();
        let mut payload = vec![0; 256 * 1024];
        let mut check = vec![0; payload.len()];
        let mut remaining = length;
        while remaining > 0 {
            let n = remaining.min(payload.len() as u64) as usize;
            let chunk = &mut payload[..n];
            if let Some(file) = &mut mounted {
                tokio::try_join!(input.read_exact(chunk), file.read_exact(&mut check[..n]))?;
                if chunk != &check[..n] {
                    return Err(io::Error::other("mapped source differs from selected file"));
                }
            } else {
                input.read_exact(chunk).await?;
            }
            hash.update(&*chunk);
            stage.write_all(chunk).await?;
            remaining -= n as u64;
        }
        if input.read(&mut payload[..1]).await? != 0 {
            return Err(io::Error::other("move source grew"));
        }
        stage.flush().await?;
        stage.sync_all().await?;
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.digest
            .set(hash.finalize().into())
            .map_err(|_| io::Error::other("duplicate move"))?;
        Ok(true)
    }
}
