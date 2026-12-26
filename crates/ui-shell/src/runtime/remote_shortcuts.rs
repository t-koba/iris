use super::*;
use crate::remote_transport::{SftpClient, SftpConnectionOptions};

pub(super) struct MappedSession {
    options: SftpConnectionOptions,
    setup: tokio::sync::OnceCell<Option<SftpClient>>,
}

struct RsyncBatchRequest<'a> {
    items: &'a [PendingFileItem],
    dest_dir: &'a Path,
    is_move: bool,
    resolution: &'a ConflictResolution,
    src_mapping: Option<&'a crate::remote_transport::RemoteTransportMapping>,
    dst_mapping: Option<&'a crate::remote_transport::RemoteTransportMapping>,
    cancellation: BatchCancellation<'a>,
}

struct SftpBatchPlan {
    transfer: crate::remote_transport::SftpTransferPlan,
}

/// The job identity a batch is admitted under, carried to each mutation boundary so a
/// cancellation after admission can still veto the write.
#[derive(Clone, Copy)]
struct BatchCancellation<'a> {
    control: Option<&'a TransferControl>,
    job_id: Option<&'a JobId>,
}

fn batch_source_requires_individual_transfer(item: &PendingFileItem) -> bool {
    !std::fs::symlink_metadata(&item.source.display_path).is_ok_and(|m| m.is_file())
}

/// rsync places every source under its own basename in the destination directory and
/// never receives the per-item requested basename. A batch whose requested name differs
/// would be recorded as installed at a path rsync did not write, which Undo and Redo
/// later treat as their own. Native SFTP receives an explicit destination per item, so
/// this restriction belongs to rsync only and must not suppress a replay batch that
/// SFTP could execute safely.
fn rsync_batch_preserves_names(items: &[PendingFileItem]) -> bool {
    items.iter().all(|item| {
        let source_name = Path::new(&item.source.display_path).file_name();
        source_name.is_some() && source_name == Path::new(&item.destination_path).file_name()
    })
}

fn canceled(control: Option<&TransferControl>) -> bool {
    control.is_some_and(|control| control.cancel_token().is_cancelled())
}

fn ensure_not_canceled(
    runtime: &AppRuntime,
    cancellation: &BatchCancellation<'_>,
) -> Result<(), String> {
    if canceled(cancellation.control)
        || cancellation
            .job_id
            .is_some_and(|job_id| runtime.job_manager.get_state(job_id) == Some(JobState::Canceled))
    {
        Err("transfer canceled".into())
    } else {
        Ok(())
    }
}

impl AppRuntime {
    pub async fn try_rsync_batch(
        &self,
        items: &[PendingFileItem],
        is_move: bool,
        resolution: &ConflictResolution,
    ) -> Result<Option<u64>, String> {
        self.try_rsync_batch_inner(None, items, is_move, resolution, None)
            .await
    }

    /// Registers the dispatch with Cancel on first poll and keeps the control for the
    /// whole batch, so a Cancel between dispatch and execution cannot write anything.
    pub(crate) async fn try_rsync_batch_admitted(
        self: &Arc<Self>,
        job_id: &JobId,
        dispatch_generation: u64,
        items: &[PendingFileItem],
        is_move: bool,
        resolution: &ConflictResolution,
    ) -> Result<Option<u64>, String> {
        let admission = self.admit_transfer_for(job_id, dispatch_generation)?;
        let control = admission.control();
        let result = self
            .try_rsync_batch_inner(Some(job_id), items, is_move, resolution, Some(control))
            .await;
        drop(admission);
        result
    }

    async fn try_rsync_batch_inner(
        &self,
        job_id: Option<&JobId>,
        items: &[PendingFileItem],
        is_move: bool,
        resolution: &ConflictResolution,
        control: Option<&TransferControl>,
    ) -> Result<Option<u64>, String> {
        use crate::remote_transport::RemoteTransportKind;

        let cancellation = BatchCancellation { control, job_id };

        if items.is_empty() {
            return Ok(None);
        }

        // An aggregate batch result cannot prove that a directory was newly created:
        // rsync/SFTP happily merge a source folder into an existing destination folder.
        // Fresh batches and Undo/Redo replay alike must leave directories to the per-item
        // path, which records creation as the condition for journaling them.
        // Batch clients can follow an existing destination link on download.
        if items.iter().any(|item| {
            batch_source_requires_individual_transfer(item)
                || match std::fs::symlink_metadata(&item.destination_path) {
                    Ok(meta) => !meta.is_file(),
                    Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                }
        }) {
            return Ok(None);
        }

        for item in items {
            if self.is_virtual_display_path(&item.source.display_path)
                || self.is_virtual_display_path(&item.destination_path)
            {
                return Ok(None);
            }
            if !Path::new(&item.source.display_path).is_absolute()
                || !Path::new(&item.destination_path).is_absolute()
            {
                return Ok(None);
            }
        }

        let mut dest_dirs = std::collections::HashSet::new();
        for item in items {
            if let Some(parent) = Path::new(&item.destination_path).parent() {
                dest_dirs.insert(parent.to_path_buf());
            }
        }
        if dest_dirs.len() != 1 {
            return Ok(None);
        }
        let Some(dest_dir) = dest_dirs.into_iter().next() else {
            return Ok(None);
        };

        let src_path0 = Path::new(&items[0].source.display_path);
        let (dst_mapping, src_mapping) = self.lookup_transport_mappings(&dest_dir, src_path0);
        let Some(primary_mapping) = dst_mapping.as_ref().or(src_mapping.as_ref()) else {
            return Ok(None);
        };
        let transport = primary_mapping.transport;
        // Only rsync discards per-item destination names. Decline a renamed batch
        // before validation for direct rsync, or before switching from native SFTP.
        if transport == RemoteTransportKind::Disabled
            || (transport == RemoteTransportKind::RsyncSsh && !rsync_batch_preserves_names(items))
        {
            return Ok(None);
        }
        self.validate_batch(items).await?;
        ensure_not_canceled(self, &cancellation)?;
        if matches!(
            transport,
            RemoteTransportKind::Sftp | RemoteTransportKind::Auto
        ) {
            if let Some(bytes) = self
                .run_sftp_batch(
                    items,
                    is_move,
                    resolution,
                    src_mapping.as_ref(),
                    dst_mapping.as_ref(),
                    cancellation,
                )
                .await?
            {
                return Ok(Some(bytes));
            }
            if transport == RemoteTransportKind::Sftp || !rsync_batch_preserves_names(items) {
                return Ok(None);
            }
            ensure_not_canceled(self, &cancellation)?;
        }
        self.run_rsync_batch(RsyncBatchRequest {
            items,
            dest_dir: &dest_dir,
            is_move,
            resolution,
            src_mapping: src_mapping.as_ref(),
            dst_mapping: dst_mapping.as_ref(),
            cancellation,
        })
        .await
    }

    /// Validate the entire batch before any external tool can mutate a destination.
    async fn validate_batch(&self, items: &[PendingFileItem]) -> Result<(), String> {
        for item in items {
            self.ensure_safe_transfer_destination(&item.source, Path::new(&item.destination_path))
                .await?;
        }
        Ok(())
    }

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

    async fn run_rsync_batch(&self, request: RsyncBatchRequest<'_>) -> Result<Option<u64>, String> {
        let RsyncBatchRequest {
            items,
            dest_dir,
            is_move,
            resolution,
            src_mapping,
            dst_mapping,
            cancellation,
        } = request;

        // A Move batch passes --remove-source-files, so source sizes must be captured
        // before rsync runs; the aggregate completion reports these bytes to job progress.
        let transferred_bytes = sum_transferred_bytes(items).await;
        #[cfg(test)]
        let simulated_effect = tests::await_batch_hook(cancellation.job_id).await;
        // Cancel may have arrived while a test barrier waited: recheck before any write.
        ensure_not_canceled(self, &cancellation)?;
        #[cfg(test)]
        if simulated_effect {
            return tests::simulate_batch_effect(items, is_move).await;
        }

        let mut cmd = tokio::process::Command::new("rsync");
        // If the task is dropped mid-execution, kill the child instead of leaving rsync
        // to finish a write or a source removal after Cancel.
        cmd.kill_on_drop(true);
        cmd.arg("-a").arg("--protect-args");

        let shell_opt = dst_mapping
            .and_then(|m| m.rsync_ssh_remote_shell())
            .or_else(|| src_mapping.and_then(|m| m.rsync_ssh_remote_shell()));
        if let Some(shell) = shell_opt {
            cmd.arg("-e").arg(shell);
        }

        if matches!(resolution, ConflictResolution::Skip) {
            cmd.arg("--ignore-existing");
        }
        if is_move {
            cmd.arg("--remove-source-files");
        }

        for item in items {
            let src_path = Path::new(&item.source.display_path);
            if let Some(map) = src_mapping {
                let Some(spec) = map.rsync_ssh_spec_for(src_path) else {
                    return Ok(None);
                };
                cmd.arg(spec);
            } else {
                cmd.arg(&item.source.display_path);
            }
        }

        if let Some(map) = dst_mapping {
            let Some(spec) = map.rsync_ssh_spec_for(dest_dir) else {
                return Ok(None);
            };
            cmd.arg(format!("{}/", spec));
        } else {
            cmd.arg(format!("{}/", dest_dir.display()));
        }

        // Both arguments and child diagnostics can contain private paths and SSH details.
        tracing::info!(entries = items.len(), "executing rsync over SSH");
        let status = match cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(status) => status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("rsync ssh launch failed: {e}")),
        };
        if !status.success() {
            tracing::warn!(%status, "rsync over SSH failed, falling back");
            return Ok(None);
        }
        Ok(Some(transferred_bytes))
    }

    async fn run_sftp_batch(
        &self,
        items: &[PendingFileItem],
        is_move: bool,
        resolution: &ConflictResolution,
        src_mapping: Option<&crate::remote_transport::RemoteTransportMapping>,
        dst_mapping: Option<&crate::remote_transport::RemoteTransportMapping>,
        cancellation: BatchCancellation<'_>,
    ) -> Result<Option<u64>, String> {
        let Some(plan) =
            build_sftp_batch_plan(items, is_move, resolution, src_mapping, dst_mapping)
        else {
            return Ok(None);
        };

        tracing::info!(
            direction = ?plan.transfer.direction,
            entries = plan.transfer.entries.len(),
            "executing native SFTP batch"
        );
        let transferred_bytes = sum_transferred_bytes(items).await;
        #[cfg(test)]
        let simulated_effect = tests::await_batch_hook(cancellation.job_id).await;
        // Cancel may have arrived while a test barrier waited: recheck before any write.
        ensure_not_canceled(self, &cancellation)?;
        #[cfg(test)]
        if simulated_effect {
            return tests::simulate_batch_effect(items, is_move).await;
        }
        let started = std::time::Instant::now();
        if crate::remote_transport::execute_sftp_plan(&plan.transfer)
            .await
            .is_err()
        {
            iris_transfer::method_selector::observe_backend_sample("sftp", started.elapsed(), 0);
            tracing::warn!("native sftp batch failed, falling back");
            return Ok(None);
        }

        iris_transfer::method_selector::observe_backend_sample(
            "sftp",
            started.elapsed(),
            transferred_bytes,
        );
        Ok(Some(transferred_bytes))
    }
}

fn build_sftp_batch_plan(
    items: &[PendingFileItem],
    is_move: bool,
    resolution: &ConflictResolution,
    src_mapping: Option<&crate::remote_transport::RemoteTransportMapping>,
    dst_mapping: Option<&crate::remote_transport::RemoteTransportMapping>,
) -> Option<SftpBatchPlan> {
    if !matches!(resolution, ConflictResolution::Overwrite) {
        return None;
    }

    let (direction, mapping) = match (src_mapping, dst_mapping) {
        (Some(src), None) => (
            crate::remote_transport::SftpTransferDirection::Download,
            src,
        ),
        (None, Some(dst)) => (crate::remote_transport::SftpTransferDirection::Upload, dst),
        _ => return None,
    };

    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let local_source = Path::new(&item.source.display_path);
        let local_destination = Path::new(&item.destination_path);
        let metadata = std::fs::metadata(local_source).ok()?;
        let is_dir = metadata.is_dir();

        let entry = match direction {
            crate::remote_transport::SftpTransferDirection::Upload => {
                let remote_destination = mapping.remote_path_for(local_destination)?;
                crate::remote_transport::SftpTransferEntry {
                    local_path: local_source.to_path_buf(),
                    remote_path: remote_destination,
                    is_dir,
                }
            }
            crate::remote_transport::SftpTransferDirection::Download => {
                let remote_source = mapping.remote_path_for(local_source)?;
                crate::remote_transport::SftpTransferEntry {
                    local_path: local_destination.to_path_buf(),
                    remote_path: remote_source,
                    is_dir,
                }
            }
        };
        entries.push(entry);
    }

    Some(SftpBatchPlan {
        transfer: crate::remote_transport::SftpTransferPlan {
            mapping: mapping.clone(),
            direction,
            delete_sources: is_move,
            pipeline_depth: iris_transfer::method_selector::recommended_workers_for_backend(
                "sftp",
                crate::remote_transport::DEFAULT_SFTP_PIPELINE_DEPTH,
            )
            .clamp(
                crate::remote_transport::DEFAULT_SFTP_PIPELINE_DEPTH,
                crate::remote_transport::MAX_SFTP_PIPELINE_DEPTH,
            ),
            entries,
        },
    })
}

#[cfg(test)]
mod tests;
