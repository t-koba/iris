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

    /// The transport may open only the supplied random sibling, never the
    /// original mapped name: size and mtime alone cannot prove identity.
    pub async fn confirm<F: Future<Output = Option<ReadHandle>>>(
        self,
        open: impl FnOnce(String) -> F,
        control: &TransferControl,
        progress: &watch::Sender<ProgressInfo>,
    ) -> Result<TransferResult, BackendError> {
        control.check_cancelled()?;
        let (mut proposal, alias) = tokio::task::spawn_blocking(move || {
            let mut proposal = self;
            proposal
                .source
                .prepare_read_alias()
                .map(|alias| (proposal, alias))
        })
        .await
        .map_err(|e| internal(io::Error::other(e)))?
        .map_err(internal)?;
        control.check_cancelled()?;
        let length = proposal.source.metadata().len();
        let modified = proposal.source.metadata().modified().map_err(internal)?;
        let cancel = control.cancel_token();
        let download = match alias {
            Some(name) => tokio::select! {
                _ = cancel.cancelled() => return transfer_canceled(),
                result = open(name) => result,
            },
            None => None,
        };
        let input = match download {
            Some(input) if input.content_length == Some(length) => input,
            Some(_) => return Err(internal(io::Error::other("mapped source length changed"))),
            None => ReadHandle {
                stream: Box::pin(tokio::fs::File::from_std(
                    proposal.source.reader().map_err(internal)?,
                )),
                content_length: Some(length),
                content_range: None,
            },
        };
        let digest = Arc::new(OnceLock::new());
        proposal.destination.set_stage_transport(CheckedDownload {
            digest: digest.clone(),
            cancel: cancel.clone(),
        });
        let (adapter, dst) = proposal.destination.relay_target();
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
        control.wait_until_running().await?;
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
            proposal
                .destination
                .hold_install(&id)
                .map(|file| (proposal, file))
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
        // Both files remain held against changes until the rename.
        control.wait_until_running().await?;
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
        _readback: Option<&mut dyn iris_core_domain::types::read_handle::StageReadback>,
    ) -> io::Result<bool> {
        let mut hash = Sha256::new();
        let mut payload = vec![0; 256 * 1024];
        let mut remaining = length;
        while remaining > 0 {
            let n = remaining.min(payload.len() as u64) as usize;
            let chunk = &mut payload[..n];
            input.read_exact(chunk).await?;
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
