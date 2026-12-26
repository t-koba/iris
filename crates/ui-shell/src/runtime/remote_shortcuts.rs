use super::*;
use crate::remote_transport::{SftpClient, SftpConnectionOptions};

pub(super) struct MappedSession {
    options: SftpConnectionOptions,
    setup: tokio::sync::OnceCell<Option<SftpClient>>,
}

impl AppRuntime {
    /// Only replace the read side. The normal relay still owns cancellation,
    /// destination conflicts, staged installation, and the receipt used for Undo.
    pub(super) async fn mapped_download(
        &self,
        job: &JobId,
        cancel: &CancellationToken,
        src: &Path,
        dst: &Path,
    ) -> Option<(iris_core_domain::types::read_handle::ReadHandle, SystemTime)> {
        use crate::remote_transport::RemoteTransportKind;
        let (None, Some(mapping)) = self.lookup_transport_mappings(dst, src) else {
            return None;
        };
        if !matches!(
            mapping.transport,
            RemoteTransportKind::Sftp | RemoteTransportKind::Auto
        ) {
            return None;
        }
        mapping.validate().ok()?;
        let remote = mapping.remote_path_for(src)?;
        let meta = tokio::fs::symlink_metadata(src).await.ok()?;
        if !meta.is_file() {
            return None;
        }
        let modified = meta.modified().ok()?;
        let options = SftpConnectionOptions::from(&mapping);
        let session = {
            let mut jobs = self.transfer_jobs.lock().unwrap_or_else(|e| e.into_inner());
            // Don't recreate a session after cancellation cleared the job.
            if cancel.is_cancelled() {
                return None;
            }
            let downloads = &mut jobs.entry(job.0).or_default().downloads;
            match downloads.get(&mapping.id) {
                Some(session) if session.options == options => session.clone(),
                _ => {
                    let session = Arc::new(MappedSession {
                        options,
                        setup: Default::default(),
                    });
                    downloads.insert(mapping.id, session.clone());
                    session
                }
            }
        };
        // Concurrent items share even a failed login. A file-specific mismatch
        // below falls back independently without disabling the connection.
        let client = session
            .setup
            .get_or_init(|| async { SftpClient::connect(&session.options).await.ok() })
            .await
            .as_ref()?;
        let handle = client
            .open_mapped_read(&remote, meta.len(), modified)
            .await?;
        Some((handle, modified))
    }

    pub(crate) fn has_remote_destination_transport_mapping(&self, destination: &Path) -> bool {
        let dest_dir = destination.parent().unwrap_or(destination);
        self.lookup_transport_mappings(dest_dir, destination)
            .0
            .is_some()
    }

    fn lookup_transport_mappings(
        &self,
        dest_dir: &Path,
        src_path: &Path,
    ) -> (
        Option<crate::remote_transport::RemoteTransportMapping>,
        Option<crate::remote_transport::RemoteTransportMapping>,
    ) {
        use crate::remote_transport::MappingTable;
        let guard = self
            .remote_transport_mappings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (
            MappingTable::lookup_for_local_path(&guard, dest_dir).cloned(),
            MappingTable::lookup_for_local_path(&guard, src_path).cloned(),
        )
    }
}

#[cfg(test)]
mod tests;
