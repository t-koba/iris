use super::*;
use crate::remote_transport::{
    RemoteTransportMapping, SftpClient, SftpConnectionOptions, StageUpload,
};

pub(super) struct MappedSession {
    options: SftpConnectionOptions,
    setup: tokio::sync::OnceCell<Option<SftpClient>>,
}

// Only the connection crosses a per-file consent boundary. The next job
// still resolves its mapping and checks the login options in mapped_client.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) struct MoveConnection(String, Arc<MappedSession>);

#[cfg(any(windows, all(test, target_os = "linux")))]
impl AppRuntime {
    pub(crate) fn take_move_connection(&self, job: &JobId) -> Option<MoveConnection> {
        let mut jobs = self.transfer_jobs.lock().unwrap_or_else(|e| e.into_inner());
        let (id, session) = jobs.get_mut(&job.0)?.mapped_sessions.drain().next()?;
        session.setup.get()?.as_ref()?;
        Some(MoveConnection(id, session))
    }

    pub(crate) fn resume_move_connection(&self, job: &JobId, connection: MoveConnection) {
        let MoveConnection(id, session) = connection;
        let mut jobs = self.transfer_jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.entry(job.0)
            .or_default()
            .mapped_sessions
            .insert(id, session);
    }
}

pub(super) struct Upload {
    retained_move: bool,
    mapping: RemoteTransportMapping,
    client: SftpClient,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl iris_backends::localfs::adapter::StageTransport for Upload {
    #[cfg(windows)]
    async fn open_installed_link(
        &self,
        path: &Path,
        meta: &std::fs::Metadata,
    ) -> Option<iris_core_domain::types::read_handle::ReadHandle> {
        let remote = self.mapping.remote_path_for(path)?;
        self.client
            .open_mapped_read(&remote, meta.len(), meta.modified().ok()?)
            .await
    }

    async fn try_write(
        &self,
        path: &Path,
        stage: &mut tokio::fs::File,
        reader: std::pin::Pin<&mut (dyn tokio::io::AsyncRead + Send)>,
        length: u64,
        readback: Option<&mut dyn iris_core_domain::types::read_handle::StageReadback>,
    ) -> std::io::Result<bool> {
        let Some(remote) = self.mapping.remote_path_for(path) else {
            return Ok(false);
        };
        let upload = if self.retained_move || readback.is_some() {
            StageUpload::Move {
                readback,
                trace: None,
            }
        } else {
            StageUpload::Copy
        };
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(std::io::ErrorKind::Interrupted.into()),
            result = self.client.try_upload_stage(&remote, stage, reader, length, upload) => {
                #[cfg(all(test, target_os = "linux"))]
                if matches!(result, Ok(true)) {
                    let _ = tests::STAGE_READY.try_with(|hook| hook(tests::Route::Upload));
                }
                // A cancellation while the server acknowledged CLOSE still
                // precedes publication. Drop the stage rather than installing it.
                if self.cancel.is_cancelled() {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                result
            },
        }
    }
}

pub(super) struct MappedCopy {
    pub download: Option<iris_core_domain::types::read_handle::ReadHandle>,
    pub modified: SystemTime,
    pub upload: Option<Upload>,
}

impl AppRuntime {
    /// Substitute only the data path. Conflicts, installation and receipts
    /// stay with the same per-file relay and mounted filesystem policy.
    pub(super) async fn mapped_copy(
        &self,
        job: &JobId,
        cancel: &CancellationToken,
        (source, path): (&ResolvedBackend, &Path),
        #[cfg(any(target_os = "linux", target_os = "macos"))] verification: Option<
            &Arc<iris_backends::localfs::verified_move::VerifiedMove>,
        >,
        destination: &ResolvedBackend,
        dst: &Path,
    ) -> Option<MappedCopy> {
        let (upload, download) = self.lookup_transport_mappings(dst, path);
        let (mapping, uploading) = match (upload, download) {
            (Some(mapping), None) if source.kind == VolumeKind::Local => (mapping, true),
            (None, Some(mapping)) if destination.kind == VolumeKind::Local => (mapping, false),
            _ => return None,
        };
        mapping.validate().ok()?;
        // Verified Moves already hold the selected inode. A second mount
        // lookup could describe a replacement, not the file behind the alias.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let pinned = verification.map(|guard| guard.metadata());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let pinned = None;
        let meta = match pinned {
            Some(meta) => meta,
            None => &tokio::fs::symlink_metadata(path).await.ok()?,
        };
        if !meta.is_file() {
            return None;
        }
        let modified = meta.modified().ok()?;
        let client = self.mapped_client(job, cancel, &mapping).await;
        let (handle, upload) = if uploading {
            (
                None,
                Some(Upload {
                    retained_move: false,
                    mapping,
                    client: client?,
                    cancel: cancel.clone(),
                }),
            )
        } else {
            // Never retry a Move by opening the ordinary SSH path. Without
            // the alias we'd need the entire mounted payload as well. Leave
            // download empty to use the pinned mounted reader instead.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(guard) = verification {
                let download = match client {
                    Some(client) => {
                        guard
                            .mapped_read(|name| async {
                                let alias = mapping.remote_path_for(&path.with_file_name(name))?;
                                client.open_mapped_read(&alias, meta.len(), modified).await
                            })
                            .await
                    }
                    None => None,
                };
                return Some(MappedCopy {
                    download,
                    modified,
                    upload: None,
                });
            }
            let remote = mapping.remote_path_for(path)?;
            (
                Some(
                    client?
                        .open_mapped_read(&remote, meta.len(), modified)
                        .await?,
                ),
                None,
            )
        };
        Some(MappedCopy {
            download: handle,
            modified,
            upload,
        })
    }

    /// The consent dialog names the held physical parent. Only rebase the
    /// transport's stage lookup, never the destination or its reservation.
    #[cfg(windows)]
    pub(super) async fn retained_upload(
        &self,
        job: &JobId,
        cancel: CancellationToken,
        source: &Path,
        destination: &Path,
        reserved: &Path,
    ) -> Option<Upload> {
        let (Some(mut mapping), None) = self.lookup_transport_mappings(destination, source) else {
            return None;
        };
        mapping.validate().ok()?;
        let remote_parent = mapping.remote_path_for(destination.parent()?)?;
        let physical_parent = reserved.parent()?.to_str()?;
        let client = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            client = self.mapped_client(job, &cancel, &mapping) => client?,
        };
        mapping.local_mount_path = physical_parent.to_owned();
        mapping.remote_base_path = remote_parent;
        Some(Upload {
            retained_move: true,
            mapping,
            client,
            cancel,
        })
    }

    async fn mapped_client(
        &self,
        job: &JobId,
        cancel: &CancellationToken,
        mapping: &RemoteTransportMapping,
    ) -> Option<SftpClient> {
        let options = SftpConnectionOptions::from(mapping);
        let session = {
            let mut jobs = self.transfer_jobs.lock().unwrap_or_else(|e| e.into_inner());
            // Don't recreate a session after cancellation cleared the job.
            if cancel.is_cancelled() {
                return None;
            }
            let sessions = &mut jobs.entry(job.0).or_default().mapped_sessions;
            let previous = sessions.get(&mapping.id).filter(|s| s.options == options);
            let client = previous
                .and_then(|s| s.setup.get())
                .and_then(Option::as_ref);
            match previous {
                Some(session) if !client.is_some_and(SftpClient::is_retired) => session.clone(),
                _ => {
                    // Reconnect after idle disconnects. A server that accepts login
                    // but stalls on requests would cost a deadline for every file:
                    // remember that failure just like a failed login for this job.
                    let failed = client.is_some_and(SftpClient::has_timed_out);
                    let session = Arc::new(MappedSession {
                        options,
                        setup: tokio::sync::OnceCell::new_with(failed.then_some(None)),
                    });
                    sessions.insert(mapping.id.clone(), session.clone());
                    session
                }
            }
        };
        // Concurrent items share even a failed login. A file-specific mismatch
        // below falls back independently without disabling the connection.
        session
            .setup
            .get_or_init(|| async { SftpClient::connect(&session.options).await.ok() })
            .await
            .clone()
    }

    /// Require one valid mapping on the SMB side; ambiguity falls back to the mount.
    pub(super) fn has_mapped_smb_route(
        &self,
        source_kind: VolumeKind,
        source_path: &Path,
        destination_kind: VolumeKind,
        destination_path: &Path,
    ) -> bool {
        let (upload, download) = self.lookup_transport_mappings(destination_path, source_path);
        match (upload, download) {
            (Some(mapping), None) => {
                source_kind == VolumeKind::Local
                    && destination_kind == VolumeKind::Smb
                    && mapping.validate().is_ok()
            }
            (None, Some(mapping)) => {
                source_kind == VolumeKind::Smb
                    && destination_kind == VolumeKind::Local
                    && mapping.validate().is_ok()
            }
            _ => false,
        }
    }

    pub(crate) fn has_mapped_parent(&self, destination: &Path) -> bool {
        let dest_dir = destination.parent().unwrap_or(destination);
        let mappings = self
            .remote_transport_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::remote_transport::MappingTable::lookup_for_local_path(&mappings, dest_dir).is_some()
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
pub(super) mod tests;
