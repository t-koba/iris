//! Path, name and time conversions shared by the SMB adapter.

use super::*;

pub(super) fn native_write_disposition(resolution: &ConflictResolution) -> Smb2CreateDisposition {
    match resolution {
        ConflictResolution::Overwrite => Smb2CreateDisposition::OverwriteIf,
        ConflictResolution::Fail | ConflictResolution::Skip | ConflictResolution::Rename => {
            Smb2CreateDisposition::Create
        }
    }
}

pub(super) async fn close_directory_after_create(
    actor: &SmbConnectionActor,
    directory: SmbHandle,
) -> Result<(), BackendError> {
    close(actor, directory)
        .await
        .map(|_| ())
        .map_err(|error| smb_network_error("close created directory", error))
}

pub(super) fn smb_relative_path(display_path: &str) -> Result<String, BackendError> {
    let components = checked_relative_components(display_path)?;
    Ok(components.join("\\"))
}

pub(super) fn parent_display_path_and_name(
    display_path: &str,
) -> Result<(String, String), BackendError> {
    let components = checked_relative_components(display_path)?;
    let Some((name, parent)) = components.split_last() else {
        return Err(BackendError::Unsupported {
            operation: "stat SMB share root by parent lookup",
        });
    };
    Ok((parent.join("/"), name.clone()))
}

pub(super) fn checked_relative_components(display_path: &str) -> Result<Vec<String>, BackendError> {
    let normalized = display_path.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(invalid_smb_path(
            display_path,
            "absolute paths are not valid SMB object paths",
        ));
    }

    let mut components = Vec::new();
    for component in normalized.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(invalid_smb_path(
                display_path,
                "parent traversal is not valid in SMB object paths",
            ));
        }
        components.push(component.to_string());
    }
    Ok(components)
}

pub(super) fn child_display_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

pub(super) fn parent_stable_id_for_display_path(display_path: &str) -> Option<StableId> {
    parent_display_path_and_name(display_path)
        .ok()
        .map(|(parent, _)| StableId(parent))
}

pub(super) fn native_conflict_name(
    display_path: &str,
    attempt: u32,
) -> Result<String, BackendError> {
    let (parent, name) = parent_display_path_and_name(display_path)?;
    let (stem, extension) = split_extension(&name);
    Ok(child_display_path(
        &parent,
        &format!("{stem} ({attempt}){extension}"),
    ))
}

pub(super) fn split_extension(name: &str) -> (&str, &str) {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return (name, "");
    };
    if stem.is_empty() {
        (name, "")
    } else {
        (stem, extension_with_dot(name, extension))
    }
}

pub(super) fn extension_with_dot<'a>(name: &'a str, extension: &str) -> &'a str {
    &name[name.len() - extension.len() - 1..]
}

pub(super) fn filetime_to_system_time(filetime: u64) -> Option<SystemTime> {
    const FILETIME_UNIX_EPOCH_OFFSET_TICKS: u64 = 116_444_736_000_000_000;
    const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;

    if filetime == 0 {
        return None;
    }
    let unix_ticks = filetime.checked_sub(FILETIME_UNIX_EPOCH_OFFSET_TICKS)?;
    let seconds = unix_ticks / FILETIME_TICKS_PER_SECOND;
    let nanos = ((unix_ticks % FILETIME_TICKS_PER_SECOND) * 100) as u32;
    UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
}

pub(super) fn system_time_to_filetime(time: SystemTime) -> Result<u64, BackendError> {
    const FILETIME_UNIX_EPOCH_OFFSET_TICKS: u64 = 116_444_736_000_000_000;
    const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;

    let duration = time.duration_since(UNIX_EPOCH).map_err(|error| {
        BackendError::Internal(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("SMB FILETIME cannot represent time before UNIX epoch: {error}"),
        )))
    })?;
    let ticks_from_seconds = duration
        .as_secs()
        .checked_mul(FILETIME_TICKS_PER_SECOND)
        .ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SMB FILETIME seconds overflowed",
            )))
        })?;
    ticks_from_seconds
        .checked_add(u64::from(duration.subsec_nanos() / 100))
        .and_then(|ticks| ticks.checked_add(FILETIME_UNIX_EPOCH_OFFSET_TICKS))
        .ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SMB FILETIME overflowed",
            )))
        })
}

pub(super) fn invalid_smb_path(display_path: &str, reason: &'static str) -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("invalid SMB object path '{display_path}': {reason}"),
    )))
}

pub(super) fn ambiguous_handle_result<T>(result: &Result<T, SmbConnectionError>) -> bool {
    !matches!(
        result,
        Ok(_) | Err(SmbConnectionError::UnexpectedStatus { .. })
    )
}

pub(super) fn smb_network_error(
    operation: &'static str,
    error: SmbConnectionError,
) -> BackendError {
    if matches!(
        &error,
        SmbConnectionError::UnexpectedStatus { .. }
            | SmbConnectionError::UnexpectedQueryDirectoryStatus { .. }
            | SmbConnectionError::UnexpectedFsctlStatus { .. }
            | SmbConnectionError::ShortWrite { .. }
            | SmbConnectionError::Protocol(
                SmbClientError::InvalidDeletePath | SmbClientError::UnsafeDeleteAncestor
            )
    ) {
        return BackendError::Internal(Box::new(std::io::Error::other(format!(
            "SMB native {operation} failed: {error}"
        ))));
    }
    // The shell selects a timeout-specific message from this flag, so a
    // request deadline or a socket timeout must not read as a generic failure.
    let is_timeout = match &error {
        SmbConnectionError::RequestTimedOut { .. } => true,
        SmbConnectionError::Transport(SmbTransportError::Io(error)) => {
            error.kind() == std::io::ErrorKind::TimedOut
        }
        _ => false,
    };
    BackendError::Network(NetworkErrorDetail {
        message: format!("SMB native {operation} failed: {error}"),
        is_timeout,
    })
}

pub(super) fn smb_list_directory_error(
    error: SmbConnectionError,
    dialect: iris_smb_client::Smb2Dialect,
    max_transact_size: u32,
) -> BackendError {
    match error {
        SmbConnectionError::UnexpectedQueryDirectoryStatus {
            status,
            message_id,
            file_information_class,
            flags,
            file_index,
            file_id_persistent,
            file_id_volatile,
            file_name_bytes,
            output_buffer_length,
            request_credit_charge,
            response_credits_granted,
        } => BackendError::Internal(Box::new(std::io::Error::other(format!(
            "SMB native list directory failed: SMB QueryDirectory returned status \
             0x{status:08x} (dialect={dialect:?}, max_transact_size={max_transact_size}, \
             message_id={message_id}, class=0x{file_information_class:02x}, flags=0x{flags:02x}, \
             file_index={file_index}, file_id_persistent=0x{file_id_persistent:016x}, \
             file_id_volatile=0x{file_id_volatile:016x}, file_name_bytes={file_name_bytes}, \
             output_buffer_length={output_buffer_length}, request_credit_charge={request_credit_charge}, \
             response_credits_granted={response_credits_granted})"
        )))),
        error => smb_network_error("list directory", error),
    }
}
