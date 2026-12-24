use crate::dir::query_directory_page;
use crate::file::{close, mark_for_deletion, open_guarded, HandleGuard, SmbHandle};
use crate::packet::header::{Smb2Command, SmbNtStatus};
use crate::{
    decode_file_internal_information, Smb2CreateDisposition, Smb2CreateOptions, Smb2CreateRequest,
    Smb2DesiredAccess, Smb2FileAttributes, Smb2FileInfoClass, Smb2InfoType, Smb2QueryInfoRequest,
    Smb2QueryInfoResponse, Smb2ShareAccess, SmbClientError, SmbConnectionActor, SmbConnectionError,
};

/// Recursively delete a nonempty, backslash-separated path relative to the connected share.
/// Reparse points in the subtree are deleted as links; reparse points above it are refused.
/// Each listed child is checked against its opened handle's server-reported file ID; missing
/// or ambiguous IDs are refused. This does not make directory membership an atomic snapshot;
/// a conflicting open still stops traversal, and deletions already performed are not rolled back.
pub async fn delete_tree(
    connection: &SmbConnectionActor,
    path: &str,
) -> Result<(), SmbConnectionError> {
    if !path.split('\\').all(is_component) {
        return Err(SmbClientError::InvalidDeletePath.into());
    }

    let mut guard = HandleGuard(Some(connection.clone()));
    let mut held = Vec::new();
    let result = traverse(connection, path, &mut held).await;
    // Release known handles on ordinary errors, deepest first. A failed CLOSE
    // or cancellation tears down the nondurable opens with the connection.
    while let Some(frame) = held.pop() {
        if let Err(error) = close(connection, frame.handle).await {
            return result.and(Err(error));
        }
    }
    guard.0 = None;
    result
}

struct Frame {
    handle: SmbHandle,
    path_len: usize,
    children: std::vec::IntoIter<DeleteChild>,
}

#[derive(Clone, Debug)]
struct DeleteChild {
    name: String,
    file_id: u64,
}

async fn traverse(
    connection: &SmbConnectionActor,
    target: &str,
    held: &mut Vec<Frame>,
) -> Result<(), SmbConnectionError> {
    let mut path = String::new();
    for component in target.split('\\') {
        // OPEN_REPARSE_POINT only protects the last component. Pin and check
        // every prefix before it can be used as an intermediate, starting at root.
        let ancestor = lock(connection, &path, false).await?;
        let safe = is_plain_directory(&ancestor.handle);
        held.push(ancestor);
        if !safe {
            return Err(SmbClientError::UnsafeDeleteAncestor.into());
        }
        push_component(&mut path, component);
    }

    let ancestors = held.len();
    open_subtree_node(connection, &path, None, held).await?;
    while held.len() > ancestors {
        let frame = held.last_mut().expect("open subtree node");
        path.truncate(frame.path_len);
        if let Some(child) = frame.children.next() {
            push_component(&mut path, &child.name);
            open_subtree_node(connection, &path, Some(child.file_id), held).await?;
        } else {
            mark_for_deletion(connection, &frame.handle).await?;
            let frame = held.pop().expect("open subtree node");
            if let Err(error) = close(connection, frame.handle).await {
                connection.shutdown(); // Do not retry a CLOSE with an ambiguous outcome.
                return Err(error);
            }
        }
    }
    Ok(())
}

async fn lock(
    connection: &SmbConnectionActor,
    path: &str,
    deleting: bool,
) -> Result<Frame, SmbConnectionError> {
    let access = if deleting {
        Smb2DesiredAccess::DELETE.0 | Smb2DesiredAccess::FILE_READ_DATA.0
    } else {
        // FILE_TRAVERSE engages share checks without requiring LIST_DIRECTORY
        // on ancestors. READ_ATTRIBUTES alone does not engage share checks.
        Smb2DesiredAccess::FILE_TRAVERSE.0
    };
    lock_with_access(connection, path, access).await
}

async fn lock_with_access(
    connection: &SmbConnectionActor,
    path: &str,
    access: u32,
) -> Result<Frame, SmbConnectionError> {
    let mut request = Smb2CreateRequest::new(
        path,
        access | Smb2DesiredAccess::FILE_READ_ATTRIBUTES.0,
        Smb2FileAttributes::default(),
        Smb2CreateDisposition::Open,
        Smb2CreateOptions::OPEN_REPARSE_POINT,
    );
    request.share_access = Smb2ShareAccess::READ; // No concurrent write, delete or rename.
    Ok(Frame {
        handle: open_guarded(connection, request).await?,
        path_len: path.len(),
        children: Default::default(),
    })
}

async fn open_subtree_node(
    connection: &SmbConnectionActor,
    path: &str,
    expected_file_id: Option<u64>,
    held: &mut Vec<Frame>,
) -> Result<(), SmbConnectionError> {
    if let Some(file_id) = expected_file_id {
        validate_file_id(file_id)?;
    }
    let frame = match lock(connection, path, true).await {
        Err(
            error @ SmbConnectionError::UnexpectedStatus {
                command: crate::packet::header::Smb2Command::Create,
                status: 0xc000_0022, // STATUS_ACCESS_DENIED
            },
        ) => {
            // Files can be deletable without being readable. Retry without
            // FILE_READ_DATA; if it is a directory, enumeration still requires it.
            let frame = lock_with_access(connection, path, Smb2DesiredAccess::DELETE.0).await?;
            if is_plain_directory(&frame.handle) {
                close(connection, frame.handle).await?;
                return Err(error);
            }
            frame
        }
        result => result?,
    };
    if let Some(expected) = expected_file_id {
        let identity_result: Result<(), SmbConnectionError> = async {
            let actual = query_file_id(connection, &frame.handle).await?;
            validate_file_id(actual)?;
            if actual != expected {
                return Err(SmbClientError::DeleteFileIdMismatch { expected, actual }.into());
            }
            Ok(())
        }
        .await;
        if let Err(error) = identity_result {
            if let Err(close_error) = close(connection, frame.handle).await {
                connection.shutdown();
                return Err(close_error);
            }
            return Err(error);
        }
    }
    held.push(frame);
    let node = held.last_mut().expect("open subtree node");
    if is_plain_directory(&node.handle) {
        // Finish the search before deleting children, so our own mutations don't
        // disturb the server's search cursor. EOF must not release the lock.
        let mut children = Vec::new();
        let mut first = true;
        while let Some(page) = query_directory_page(connection, &node.handle, first).await? {
            first = false;
            for entry in page {
                if matches!(entry.file_name.as_str(), "." | "..") {
                    continue;
                }
                if !is_component(&entry.file_name) {
                    return Err(SmbClientError::InvalidDeletePath.into());
                }
                validate_file_id(entry.file_id)?;
                children.push(DeleteChild {
                    name: entry.file_name,
                    file_id: entry.file_id,
                });
            }
        }
        node.children = children.into_iter();
    }
    Ok(())
}

fn is_plain_directory(handle: &SmbHandle) -> bool {
    handle
        .file_attributes
        .contains(Smb2FileAttributes::DIRECTORY)
        && !handle
            .file_attributes
            .contains(Smb2FileAttributes::REPARSE_POINT)
}

fn is_component(name: &str) -> bool {
    // Don't let a purported component inject a path or stream, or be normalized
    // differently when opened as a final component versus used as a prefix.
    !name.is_empty() && !name.contains(['\\', '/', ':', '\0']) && !name.ends_with(['.', ' '])
}

fn push_component(path: &mut String, name: &str) {
    if !path.is_empty() {
        path.push('\\');
    }
    path.push_str(name);
}

fn validate_file_id(file_id: u64) -> Result<(), SmbClientError> {
    if file_id == 0 || file_id == u64::MAX {
        return Err(SmbClientError::InvalidDeleteFileId { file_id });
    }
    Ok(())
}

async fn query_file_id(
    connection: &SmbConnectionActor,
    handle: &SmbHandle,
) -> Result<u64, SmbConnectionError> {
    let request = Smb2QueryInfoRequest {
        info_type: Smb2InfoType::File,
        file_info_class: Smb2FileInfoClass::FILE_INTERNAL_INFORMATION,
        output_buffer_length: 8,
        additional_information: 0,
        flags: 0,
        file_id: handle.file_id,
        input_buffer: Vec::new(),
    };
    let response = connection
        .request(Smb2Command::QueryInfo, request.encode()?)
        .await?;
    if response.status() != SmbNtStatus::SUCCESS {
        return Err(SmbConnectionError::UnexpectedStatus {
            command: Smb2Command::QueryInfo,
            status: response.status().0,
        });
    }
    let response = Smb2QueryInfoResponse::decode_packet(&response.to_packet())?;
    Ok(decode_file_internal_information(&response.output_buffer)?)
}
