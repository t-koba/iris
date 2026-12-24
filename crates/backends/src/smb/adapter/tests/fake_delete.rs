use super::*;

#[derive(Clone, Copy)]
pub(super) enum RecursiveDeleteCase {
    Normal,
    SwappedTarget,
    ReplacedChild,
    MissingChildId,
    MissingTarget,
    UnreadableTarget,
    ReparseAncestor,
    BusyAncestor,
}

pub(super) async fn handle_delete_tree<T>(
    transport: &mut DirectTcpTransport<T>,
    case: RecursiveDeleteCase,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let directory = Smb2FileAttributes::DIRECTORY;
    let file = Smb2FileAttributes::ARCHIVE;
    let junction = Smb2FileAttributes(directory.0 | Smb2FileAttributes::REPARSE_POINT.0);
    let swapped = matches!(case, RecursiveDeleteCase::SwappedTarget);
    let replaced_child = matches!(case, RecursiveDeleteCase::ReplacedChild);
    if swapped {
        // The old split stat/list path saw an ordinary directory. As soon
        // as the stat handle closes, the fixture swaps that name to a junction.
        handle_stat_found(
            transport,
            "parent",
            directory_entry_record(0, "tree", 0, 0, directory),
        )
        .await;
    }
    let root = locked_create(transport, "", false, Ok(directory)).await;
    let parent = locked_create(
        transport,
        "parent",
        false,
        match case {
            RecursiveDeleteCase::BusyAncestor => Err(0xc000_0043), // STATUS_SHARING_VIOLATION
            RecursiveDeleteCase::ReparseAncestor => Ok(junction),
            _ => Ok(directory),
        },
    )
    .await;
    match case {
        RecursiveDeleteCase::BusyAncestor => {
            locked_finish(transport, root, false).await;
            return;
        }
        RecursiveDeleteCase::ReparseAncestor => {
            locked_finish(transport, parent, false).await;
            locked_finish(transport, root, false).await;
            return;
        }
        _ => {}
    }

    let tree = if matches!(case, RecursiveDeleteCase::UnreadableTarget) {
        locked_create(
            transport,
            r"parent\tree",
            true,
            Err(0xc000_0022), // STATUS_ACCESS_DENIED when requesting FILE_READ_DATA
        )
        .await;
        locked_create_with_access(
            transport,
            r"parent\tree",
            Smb2DesiredAccess::DELETE.0,
            Ok(file),
        )
        .await
    } else {
        locked_create(
            transport,
            r"parent\tree",
            true,
            if matches!(case, RecursiveDeleteCase::MissingTarget) {
                Err(0xc000_0034) // STATUS_OBJECT_NAME_NOT_FOUND
            } else {
                Ok(if swapped { junction } else { directory })
            },
        )
        .await
    };
    if matches!(case, RecursiveDeleteCase::MissingTarget) {
        locked_finish(transport, parent, false).await;
        locked_finish(transport, root, false).await;
        return;
    }
    if matches!(case, RecursiveDeleteCase::UnreadableTarget) {
        locked_finish(transport, tree, true).await;
        locked_finish(transport, parent, false).await;
        locked_finish(transport, root, false).await;
        return;
    }
    if !swapped {
        // The first query must use the same open that returned the ordinary
        // directory attributes, with no intervening close or by-path reopen.
        locked_queries(
            transport,
            tree,
            &[
                ("branch", directory, file_id_for_name("branch")),
                (".", directory, file_id_for_name(".")),
                (
                    "sibling",
                    file,
                    if matches!(case, RecursiveDeleteCase::MissingChildId) {
                        0
                    } else {
                        file_id_for_name("sibling")
                    },
                ),
            ],
        )
        .await;
        if matches!(case, RecursiveDeleteCase::MissingChildId) {
            // An unavailable ID is rejected during enumeration, before any child opens.
            locked_finish(transport, tree, false).await;
            locked_finish(transport, parent, false).await;
            locked_finish(transport, root, false).await;
            return;
        }
        let branch = locked_create(transport, r"parent\tree\branch", true, Ok(directory)).await;
        locked_file_id_query(
            transport,
            branch,
            if replaced_child {
                file_id_for_name("replacement")
            } else {
                file_id_for_name("branch")
            },
        )
        .await;
        if replaced_child {
            // A rebound directory is closed without enumeration or disposition;
            // traversal then releases its still-held parent handles.
            locked_finish(transport, branch, false).await;
            locked_finish(transport, tree, false).await;
            locked_finish(transport, parent, false).await;
            locked_finish(transport, root, false).await;
            return;
        }
        locked_queries(
            transport,
            branch,
            &[("child", file, file_id_for_name("child"))],
        )
        .await;
        let child = locked_create(transport, r"parent\tree\branch\child", true, Ok(file)).await;
        locked_file_id_query(transport, child, file_id_for_name("child")).await;
        locked_finish(transport, child, true).await;
        locked_finish(transport, branch, true).await;
        let sibling = locked_create(transport, r"parent\tree\sibling", true, Ok(file)).await;
        locked_file_id_query(transport, sibling, file_id_for_name("sibling")).await;
        locked_finish(transport, sibling, true).await;
    }
    // For the swap, SET_INFO on the exact junction FID must follow CREATE;
    // any query or open into the link target fails the wire transcript.
    locked_finish(transport, tree, true).await;
    locked_finish(transport, parent, false).await;
    locked_finish(transport, root, false).await;
}

pub(super) async fn delete_exchange<T>(
    transport: &mut DirectTcpTransport<T>,
    command: Smb2Command,
    status: u32,
    response_body: &[u8],
    check: impl FnOnce(&[u8]),
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = transport
        .recv_packet()
        .await
        .expect("recursive delete request");
    let header = Smb2Header::decode(&request).unwrap();
    assert_eq!(header.command, command);
    assert_eq!(header.next_command, 0);
    check(&request[SMB2_HEADER_BYTES..]);
    let mut response = Smb2Header::new(command, header.message_id);
    response.status_or_channel_sequence = status;
    transport
        .send_packet(&response_packet(response, response_body))
        .await
        .unwrap();
}

pub(super) async fn locked_create<T>(
    transport: &mut DirectTcpTransport<T>,
    path: &str,
    deleting: bool,
    result: Result<Smb2FileAttributes, u32>,
) -> Smb2FileId
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let access = if deleting {
        Smb2DesiredAccess::DELETE.0 | Smb2DesiredAccess::FILE_READ_DATA.0
    } else {
        Smb2DesiredAccess::FILE_TRAVERSE.0
    };
    locked_create_with_access(transport, path, access, result).await
}

pub(super) async fn locked_create_with_access<T>(
    transport: &mut DirectTcpTransport<T>,
    path: &str,
    access: u32,
    result: Result<Smb2FileAttributes, u32>,
) -> Smb2FileId
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // Distinct FIDs for each path catch queries/deletions on the wrong open.
    let file_id = Smb2FileId {
        persistent: path.bytes().fold(0_u64, |id, byte| {
            id.wrapping_mul(31).wrapping_add(byte.into())
        }),
        volatile: 1,
    };
    let (status, body) = match result {
        Ok(attributes) => (0, create_response_body(file_id, attributes, 0)),
        Err(status) => (status, vec![9, 0, 0, 0, 0, 0, 0, 0, 0]),
    };
    delete_exchange(transport, Smb2Command::Create, status, &body, |body| {
        let create = Smb2CreateRequest::decode(body).unwrap();
        assert_eq!(create.name, path);
        assert_eq!(create.create_disposition, Smb2CreateDisposition::Open);
        assert_eq!(create.share_access, Smb2ShareAccess::READ);
        assert_eq!(create.create_options, Smb2CreateOptions::OPEN_REPARSE_POINT);
        assert_eq!(
            create.desired_access.0,
            Smb2DesiredAccess::FILE_READ_ATTRIBUTES.0 | access
        );
    })
    .await;
    file_id
}

pub(super) async fn locked_queries<T>(
    transport: &mut DirectTcpTransport<T>,
    handle: Smb2FileId,
    entries: &[(&str, Smb2FileAttributes, u64)],
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    for index in 0..=entries.len() {
        let (status, body) = match entries.get(index) {
            Some(&(name, attributes, file_id)) => (
                0,
                query_directory_response_body(&directory_entry_record(
                    index as u32,
                    name,
                    0,
                    file_id,
                    attributes,
                )),
            ),
            None => (SmbNtStatus::NO_MORE_FILES.0, Vec::new()),
        };
        delete_exchange(
            transport,
            Smb2Command::QueryDirectory,
            status,
            &body,
            |body| {
                let query = Smb2QueryDirectoryRequest::decode(body).unwrap();
                assert_eq!(query.file_id, handle);
                assert_eq!(
                    query.flags.contains(Smb2QueryDirectoryFlags::RESTART_SCANS),
                    index == 0
                );
            },
        )
        .await;
        if entries
            .get(index)
            .is_some_and(|(_, _, file_id)| *file_id == 0)
        {
            // The client rejects the unsupported ID without requesting another page.
            return;
        }
    }
}

pub(super) async fn locked_finish<T>(
    transport: &mut DirectTcpTransport<T>,
    handle: Smb2FileId,
    deleting: bool,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if deleting {
        delete_exchange(
            transport,
            Smb2Command::SetInfo,
            0,
            &set_info_response_body(),
            |body| {
                let set_info = Smb2SetInfoRequest::decode(body).unwrap();
                assert_eq!(set_info.file_id, handle);
                assert_eq!(set_info.info_type, Smb2InfoType::File);
                assert_eq!(
                    set_info.file_info_class,
                    Smb2FileInfoClass::FILE_DISPOSITION_INFORMATION
                );
                assert_eq!(set_info.buffer, [1]);
            },
        )
        .await;
    }
    delete_exchange(
        transport,
        Smb2Command::Close,
        0,
        &close_response_body(Smb2FileAttributes::default(), 0),
        |body| {
            assert_eq!(Smb2CloseRequest::decode(body).unwrap().file_id, handle);
        },
    )
    .await;
}

pub(super) async fn locked_file_id_query<T>(
    transport: &mut DirectTcpTransport<T>,
    handle: Smb2FileId,
    file_id: u64,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut body = vec![9, 0, (SMB2_HEADER_BYTES + 8) as u8, 0, 8, 0, 0, 0];
    body.extend_from_slice(&file_id.to_le_bytes());
    delete_exchange(transport, Smb2Command::QueryInfo, 0, &body, |body| {
        let query = Smb2QueryInfoRequest::decode(body).unwrap();
        assert_eq!(query.info_type, Smb2InfoType::File);
        assert_eq!(
            query.file_info_class,
            Smb2FileInfoClass::FILE_INTERNAL_INFORMATION
        );
        assert_eq!(query.output_buffer_length, 8);
        assert_eq!(query.additional_information, 0);
        assert_eq!(query.flags, 0);
        assert_eq!(query.file_id, handle);
        assert!(query.input_buffer.is_empty());
    })
    .await;
}

fn file_id_for_name(name: &str) -> u64 {
    name.bytes()
        .fold(0_u64, |id, byte| {
            id.wrapping_mul(31).wrapping_add(u64::from(byte))
        })
        .max(1)
}
