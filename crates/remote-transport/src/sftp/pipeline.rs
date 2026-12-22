//! The SFTP transfer pipeline: planned entry execution, pipelined upload/download and
//! remote path preparation.

use super::*;

pub(super) async fn execute_sftp_entries(
    plan: &SftpTransferPlan,
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    progress: &mut SftpPlanProgress,
    readiness_checked: &mut bool,
) -> Result<(), SftpPlanError> {
    let mut remote_dirs = RemoteDirCreateCache::default();
    for entry in &plan.entries[progress.completed..] {
        // A pooled checkout's successful liveness probe also readies its first
        // entry; later entries still probe before side effects.
        if !std::mem::take(readiness_checked) {
            session
                .canonicalize(".")
                .await
                .map_err(SftpPlanError::Readiness)?;
        }
        progress.entry_started = true;
        match plan.direction {
            SftpTransferDirection::Upload => {
                if entry.is_dir {
                    upload_directory_tree(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.local_path,
                        &entry.remote_path,
                        &mut remote_dirs,
                    )
                    .await?;
                } else {
                    upload_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.local_path,
                        &entry.remote_path,
                        &mut remote_dirs,
                    )
                    .await?;
                }
                if plan.delete_sources {
                    remove_local_path(&entry.local_path).await?;
                }
            }
            SftpTransferDirection::Download => {
                if entry.is_dir {
                    download_directory_tree(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.remote_path,
                        &entry.local_path,
                    )
                    .await?;
                } else {
                    download_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &entry.remote_path,
                        &entry.local_path,
                    )
                    .await?;
                }
                if plan.delete_sources {
                    remove_remote_path(session, &entry.remote_path, entry.is_dir).await?;
                }
            }
        }
        progress.completed += 1;
        progress.entry_started = false;
    }
    Ok(())
}

pub(super) fn upload_directory_tree<'a>(
    session: &'a SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    local_root: &'a Path,
    remote_root: &'a str,
    remote_dirs: &'a mut RemoteDirCreateCache,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        ensure_remote_dir_all(session, remote_root, remote_dirs).await?;
        let mut stack = vec![(local_root.to_path_buf(), remote_root.to_string())];

        while let Some((local_dir, remote_dir)) = stack.pop() {
            let mut entries = tokio::fs::read_dir(&local_dir).await.map_err(|error| {
                format!("failed to read directory {}: {error}", local_dir.display())
            })?;
            while let Some(entry) = entries.next_entry().await.map_err(|error| {
                format!(
                    "failed to iterate directory {}: {error}",
                    local_dir.display()
                )
            })? {
                let child_local = entry.path();
                // Never descend through a symlink: a cycle would recurse forever.
                let metadata =
                    tokio::fs::symlink_metadata(&child_local)
                        .await
                        .map_err(|error| {
                            format!(
                                "failed to stat local path {}: {error}",
                                child_local.display()
                            )
                        })?;
                let child_name = entry.file_name();
                let child_name = child_name.to_string_lossy();
                let child_remote = join_remote_path(&remote_dir, &child_name);
                if metadata.is_dir() {
                    ensure_remote_dir_all(session, &child_remote, remote_dirs).await?;
                    stack.push((child_local, child_remote));
                } else {
                    upload_file(
                        session,
                        Arc::clone(&transfer_session),
                        pipeline_depth,
                        &child_local,
                        &child_remote,
                        remote_dirs,
                    )
                    .await?;
                }
            }
        }

        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn pipelined_download_to_dir(
    session: Arc<SftpTransferSession>,
    remote_path: &str,
    parent_dir: &cap_std::fs::Dir,
    file_name: &OsStr,
    file_size: u64,
    pipeline_depth: usize,
) -> Result<(), String> {
    // Drop the handle before the guard on cancellation or error (Windows).
    let (staging_guard, mut local_file) = LocalStagingGuard::create(parent_dir)?;
    let staging_name = staging_guard.name();
    let handle = session
        .open(
            remote_path.to_string(),
            OpenFlags::READ,
            FileAttributes::empty(),
        )
        .await
        .map_err(|error| format!("failed to open remote file {remote_path}: {error}"))?
        .handle;

    let transfer_result = async {
        local_file.set_len(file_size).await.map_err(|error| {
            format!("failed to size local staging file {staging_name:?}: {error}")
        })?;
        let mut reads = JoinSet::new();
        let mut request_offset = 0u64;
        let mut write_offset = 0u64;
        let mut completed_chunks = BTreeMap::<u64, Vec<u8>>::new();

        while request_offset < file_size || !reads.is_empty() {
            while reads.len() + completed_chunks.len() < pipeline_depth
                && request_offset < file_size
            {
                let remaining = file_size - request_offset;
                let length = remaining.min(SFTP_PIPELINE_CHUNK_BYTES as u64) as usize;
                let chunk_offset = request_offset;
                request_offset += length as u64;
                let request_session = Arc::clone(&session);
                let request_handle = handle.clone();
                reads.spawn(async move {
                    read_sftp_range(request_session, request_handle, chunk_offset, length)
                        .await
                        .map(|data| (chunk_offset, data))
                });
            }

            let Some(completed) = reads.join_next().await else {
                break;
            };
            let (chunk_offset, data) = match completed {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(error)) => {
                    reads.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    reads.abort_all();
                    return Err(format!("SFTP read task failed: {error}"));
                }
            };
            completed_chunks.insert(chunk_offset, data);

            while let Some(data) = completed_chunks.remove(&write_offset) {
                local_file.write_all(&data).await.map_err(|error| {
                    format!("failed to write local staging file {staging_name:?} at offset {write_offset}: {error}")
                })?;
                write_offset += data.len() as u64;
            }
        }

        if write_offset != file_size {
            return Err(format!(
                "SFTP download ended at {write_offset} bytes, expected {file_size}"
            ));
        }
        local_file.flush().await.map_err(|error| {
            format!("failed to flush local staging file {staging_name:?}: {error}")
        })?;
        Ok(())
    }
    .await;

    let result = close_raw_file(
        &session,
        handle,
        transfer_result,
        &format!("remote file {remote_path}"),
    )
    .await;
    // Finish Tokio's pending filesystem operations and close the local handle
    // before installation (also required on Windows).
    let local_file = cap_std::fs::File::from_std(local_file.into_std().await);
    result?;
    staging_guard.publish(local_file, file_name)
}

pub(super) fn download_directory_tree<'a>(
    session: &'a SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    remote_root: &'a str,
    local_root: &'a Path,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        let root_dir = open_local_download_root(local_root)?;
        let mut stack = vec![(remote_root.to_string(), root_dir)];

        while let Some((remote_dir, local_dir)) = stack.pop() {
            let entries = session
                .read_dir(remote_dir.clone())
                .await
                .map_err(|error| {
                    format!("failed to list remote directory {remote_dir}: {error}")
                })?;
            for entry in entries {
                let child_name = entry.file_name();
                validate_download_entry_name(&child_name).map_err(|reason| {
                    format!(
                        "refusing unsafe remote directory entry {child_name:?} in {remote_dir}: {reason}"
                    )
                })?;
                let child_remote = join_remote_path(&remote_dir, &child_name);
                if entry.metadata().is_dir() {
                    let child_dir = open_cap_child_dir(&local_dir, &child_name)?;
                    stack.push((child_remote, child_dir));
                } else {
                    let size = session
                        .metadata(child_remote.clone())
                        .await
                        .map_err(|error| {
                            format!("failed to stat remote file {child_remote}: {error}")
                        })?
                        .size
                        .ok_or_else(|| {
                            format!("remote file size is unavailable for {child_remote}")
                        })?;
                    pipelined_download_to_dir(
                        Arc::clone(&transfer_session),
                        &child_remote,
                        &local_dir,
                        OsStr::new(&child_name),
                        size,
                        pipeline_depth,
                    )
                    .await?;
                }
            }
        }

        Ok(())
    })
}

pub(super) async fn upload_file(
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    local_path: &Path,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    ensure_remote_parent(session, remote_path, remote_dirs).await?;
    pipelined_upload(transfer_session, local_path, remote_path, pipeline_depth).await
}

pub(super) async fn download_file(
    session: &SftpSession,
    transfer_session: Arc<SftpTransferSession>,
    pipeline_depth: usize,
    remote_path: &str,
    local_path: &Path,
) -> Result<(), String> {
    let size = session
        .metadata(remote_path.to_string())
        .await
        .map_err(|error| format!("failed to stat remote file {remote_path}: {error}"))?
        .size
        .ok_or_else(|| format!("remote file size is unavailable for {remote_path}"))?;
    pipelined_download(
        transfer_session,
        remote_path,
        local_path,
        size,
        pipeline_depth,
    )
    .await
}

// SFTP v3 permissions contain the POSIX type and mode. Use LSTAT: following a
// symlink would select permissions from an inode that rename does not replace.
pub(super) async fn upload_mode(
    session: &SftpTransferSession,
    path: &str,
) -> Result<Option<u32>, String> {
    match session.lstat(path).await {
        Ok(reply) => match reply.attrs.permissions {
            // These masks are defined by the SFTP v3 POSIX mode format.
            Some(mode) if mode & 0o170000 == 0o100000 => Ok(Some(mode & 0o777)),
            _ => Err(format!(
                "cannot safely replace remote file {path}: LSTAT must report a regular file and its mode; symlinks and non-regular targets are not replaced"
            )),
        },
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(error) => Err(format!("failed to lstat remote destination {path}: {error}")),
    }
}

pub(super) async fn pipelined_upload(
    session: Arc<SftpTransferSession>,
    local_path: &Path,
    remote_path: &str,
    pipeline_depth: usize,
) -> Result<(), String> {
    let mut local_file = tokio::fs::File::open(local_path).await.map_err(|error| {
        format!(
            "failed to open local file {}: {error}",
            local_path.display()
        )
    })?;
    let metadata = local_file.metadata().await.map_err(|error| {
        format!(
            "failed to stat local file {}: {error}",
            local_path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!("not a local file: {}", local_path.display()));
    }
    let mode = upload_mode(&session, remote_path).await?;
    let mut attrs = FileAttributes::empty();
    // New files need the ordinary server-created mode captured from the empty
    // stage. Existing targets can request private creation immediately. OPEN
    // attributes are not trusted: privacy is verified before any payload.
    attrs.permissions = mode.map(|_| 0o600);
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| format!("failed to name SFTP staging file: {error}"))?;
    let staging_path = join_remote_path(
        &remote_parent(remote_path).unwrap_or_default(),
        &format!(".iris-sftp-{:032x}", u128::from_ne_bytes(random)),
    );
    let handle = session
        .open(
            staging_path.clone(),
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            attrs,
        )
        .await
        .map_err(|error| {
            format!(
                "failed to exclusively create SFTP staging file {staging_path}: {error}; \
             a lost acknowledgement may leave staging data"
            )
        })?
        .handle;
    let mut staging = RemoteStagingFile {
        session: Arc::clone(&session),
        path: staging_path,
        handle: Some(handle.clone()),
        owned: true,
    };

    let transfer_result = async {
        let final_mode = match mode {
            Some(mode) => mode,
            None => staging.mode().await? & 0o777,
        };
        staging.set_mode(0o600).await?;
        let mut writes = JoinSet::new();
        let mut next_offset = 0u64;
        let mut reached_eof = false;

        loop {
            while writes.len() < pipeline_depth && !reached_eof {
                let mut data = vec![0; SFTP_PIPELINE_CHUNK_BYTES];
                let read = local_file.read(&mut data).await.map_err(|error| {
                    format!(
                        "failed to read local file {}: {error}",
                        local_path.display()
                    )
                })?;
                if read == 0 {
                    reached_eof = true;
                    break;
                }
                data.truncate(read);
                let request_offset = next_offset;
                next_offset = next_offset.saturating_add(read as u64);
                let request_session = Arc::clone(&session);
                let request_handle = handle.clone();
                writes.spawn(async move {
                    request_session
                        .write(request_handle, request_offset, data)
                        .await
                        .map(|_| ())
                        .map_err(|error| {
                            format!("SFTP write failed at offset {request_offset}: {error}")
                        })
                });
            }

            let Some(completed) = writes.join_next().await else {
                break;
            };
            match completed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    writes.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    writes.abort_all();
                    return Err(format!("SFTP write task failed: {error}"));
                }
            }
        }
        if staging.mode().await? != 0o600 {
            return Err("SFTP staging mode changed during payload writes".into());
        }
        Ok(final_mode)
    }
    .await;

    let close_result = close_raw_file(
        &session,
        handle,
        transfer_result.as_ref().map(|_| ()).map_err(Clone::clone),
        &format!("SFTP staging file {}", staging.path),
    )
    .await;
    staging.handle = None;
    let result = async {
        close_result?;
        // Only a successful CLOSE permits broadening the private stage. Restore
        // and verify the final mode on the path, then immediately publish.
        staging.set_mode(transfer_result?).await?;
        session.publish(&staging.path, remote_path).await
    }
    .await;
    match result {
        Ok(()) => {
            staging.owned = false;
            Ok(())
        }
        Err(error) => staging.cleanup(error).await,
    }
}

pub(super) async fn pipelined_download(
    session: Arc<SftpTransferSession>,
    remote_path: &str,
    local_path: &Path,
    file_size: u64,
    pipeline_depth: usize,
) -> Result<(), String> {
    let parent = local_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = local_path.file_name().ok_or_else(|| {
        format!(
            "local destination has no file name: {}",
            local_path.display()
        )
    })?;
    let parent_dir = open_local_directory(parent)?;
    pipelined_download_to_dir(
        session,
        remote_path,
        &parent_dir,
        file_name,
        file_size,
        pipeline_depth,
    )
    .await
}

pub(super) async fn read_sftp_range(
    session: Arc<SftpTransferSession>,
    handle: String,
    offset: u64,
    length: usize,
) -> Result<Vec<u8>, String> {
    let mut data = Vec::with_capacity(length);
    while data.len() < length {
        let read_offset = offset + data.len() as u64;
        let remaining = length - data.len();
        let response = session
            .read(handle.clone(), read_offset, remaining as u32)
            .await
            .map_err(|error| format!("SFTP read failed at offset {read_offset}: {error}"))?;
        if response.data.is_empty() {
            return Err(format!(
                "SFTP read returned no data at offset {read_offset}"
            ));
        }
        if response.data.len() > remaining {
            return Err(format!(
                "SFTP read returned {} bytes for a {remaining}-byte request at offset {read_offset}",
                response.data.len()
            ));
        }
        data.extend_from_slice(&response.data);
    }
    Ok(data)
}

pub(super) async fn close_raw_file(
    session: &RawSftpSession,
    handle: String,
    transfer_result: Result<(), String>,
    description: &str,
) -> Result<(), String> {
    let close_result = session
        .close(handle)
        .await
        .map(|_| ())
        .map_err(|error| format!("failed to close {description}: {error}"));
    match (transfer_result, close_result) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close_error)) => Err(format!("{error}; {close_error}")),
    }
}

pub(super) async fn ensure_remote_parent(
    session: &SftpSession,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    if let Some(parent) = remote_parent(remote_path) {
        ensure_remote_dir_all(session, &parent, remote_dirs).await?;
    }
    Ok(())
}

pub(super) async fn ensure_remote_dir_all(
    session: &SftpSession,
    remote_path: &str,
    remote_dirs: &mut RemoteDirCreateCache,
) -> Result<(), String> {
    for current in remote_dirs.pending_chain(remote_path) {
        match session.create_dir(current.clone()).await {
            Ok(()) => {}
            Err(SftpError::Status(status)) if status.status_code == StatusCode::Failure => {
                let metadata = session.metadata(current.clone()).await.map_err(|error| {
                    format!("failed to confirm remote directory {current}: {error}")
                })?;
                if !metadata.is_dir() {
                    return Err(format!(
                        "remote path exists but is not a directory: {current}"
                    ));
                }
            }
            Err(error) => {
                return Err(format!(
                    "failed to create remote directory {current}: {error}"
                ));
            }
        }
    }

    Ok(())
}

pub(super) fn remote_dir_chain(remote_path: &str) -> Vec<String> {
    let normalized = remote_path.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Vec::new();
    }

    let mut dirs = Vec::new();
    let mut current = if normalized.starts_with('/') {
        "/".to_string()
    } else {
        String::new()
    };
    for segment in normalized.split('/').filter(|segment| !segment.is_empty()) {
        current = join_remote_path(&current, segment);
        dirs.push(current.clone());
    }
    dirs
}

pub(super) fn remove_remote_path<'a>(
    session: &'a SftpSession,
    remote_path: &'a str,
    is_dir: bool,
) -> BoxFuture<'a, Result<(), String>> {
    Box::pin(async move {
        if !is_dir {
            session
                .remove_file(remote_path.to_string())
                .await
                .map_err(|error| format!("failed to remove remote file {remote_path}: {error}"))?;
            return Ok(());
        }

        let mut stack = vec![(remote_path.to_string(), false)];
        while let Some((path, visited)) = stack.pop() {
            if visited {
                session.remove_dir(path.clone()).await.map_err(|error| {
                    format!("failed to remove remote directory {path}: {error}")
                })?;
                continue;
            }

            stack.push((path.clone(), true));
            let entries = session
                .read_dir(path.clone())
                .await
                .map_err(|error| format!("failed to list remote directory {path}: {error}"))?;
            for entry in entries {
                let child_name = entry.file_name();
                if child_name == "." || child_name == ".." {
                    continue;
                }
                let child_path = join_remote_path(&path, &child_name);
                if entry.metadata().is_dir() {
                    stack.push((child_path, false));
                } else {
                    session
                        .remove_file(child_path.clone())
                        .await
                        .map_err(|error| {
                            format!("failed to remove remote file {child_path}: {error}")
                        })?;
                }
            }
        }

        Ok(())
    })
}

pub(super) async fn remove_local_path(path: &Path) -> Result<(), String> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| format!("failed to stat source path {}: {error}", path.display()))?;
    if metadata.is_dir() {
        tokio::fs::remove_dir_all(path).await.map_err(|error| {
            format!(
                "failed to remove source directory {}: {error}",
                path.display()
            )
        })
    } else {
        tokio::fs::remove_file(path)
            .await
            .map_err(|error| format!("failed to remove source file {}: {error}", path.display()))
    }
}

pub(super) fn remote_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/".into())
    } else {
        Some(trimmed[..idx].to_string())
    }
}

pub(super) fn join_remote_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        return segment.to_string();
    }
    if base == "/" {
        return format!("/{}", segment);
    }
    format!("{}/{}", base.trim_end_matches('/'), segment)
}
