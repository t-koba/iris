use super::*;

pub(super) async fn handle_negotiate<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = transport.recv_packet().await.expect("negotiate");
    let header = Smb2Header::decode(&request).expect("negotiate header");
    assert_eq!(header.command, Smb2Command::Negotiate);
    let body =
        Smb2NegotiateRequest::decode(&request[SMB2_HEADER_BYTES..]).expect("negotiate request");
    assert_eq!(
        body.dialects,
        vec![
            Smb2Dialect::Smb311,
            Smb2Dialect::Smb302,
            Smb2Dialect::Smb300,
            Smb2Dialect::Smb210,
        ]
    );
    assert_eq!(body.contexts.len(), 2);

    assert_eq!(header.credit_request_response, 256);
    let mut response_header = Smb2Header::new(Smb2Command::Negotiate, header.message_id);
    response_header.credit_request_response = 256;
    transport
        .send_packet(&response_packet(
            response_header,
            &negotiate_response_body(),
        ))
        .await
        .expect("negotiate response");
}

pub(super) async fn handle_tree_connect<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut request = transport
        .recv_packet()
        .await
        .expect("session or tree connect");
    let mut header = Smb2Header::decode(&request).expect("session or tree header");
    if header.command == Smb2Command::SessionSetup {
        let mut response_header = Smb2Header::new(Smb2Command::SessionSetup, header.message_id);
        response_header.session_id = 0x5566_7788_99aa_bbcc;
        transport
            .send_packet(&response_packet(
                response_header,
                &[9, 0, 1, 0, 72, 0, 0, 0],
            ))
            .await
            .expect("guest session response");
        request = transport.recv_packet().await.expect("tree connect");
        header = Smb2Header::decode(&request).expect("tree header");
        assert_eq!(header.session_id, 0x5566_7788_99aa_bbcc);
    }
    assert_eq!(header.command, Smb2Command::TreeConnect);
    let tree = Smb2TreeConnectRequest::decode(&request[SMB2_HEADER_BYTES..]).expect("tree request");
    assert_eq!(tree.path, "\\\\127.0.0.1\\share");

    let mut response_header = Smb2Header::new(Smb2Command::TreeConnect, header.message_id);
    response_header.tree_id = 0x1122_3344;
    transport
        .send_packet(&response_packet(
            response_header,
            &tree_connect_response_body(Smb2ShareFlags::DFS),
        ))
        .await
        .expect("tree response");
}

pub(super) async fn handle_incremental_listing<T>(
    transport: &mut DirectTcpTransport<T>,
    counts: &ListingCounts,
    mut paused_close: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut handles = HashMap::new();
    while let Ok(request) = transport.recv_packet().await {
        let header = Smb2Header::decode(&request).unwrap();
        let mut response = Smb2Header::new(header.command, header.message_id);
        let body = &request[SMB2_HEADER_BYTES..];
        let body = match header.command {
            Smb2Command::Create => {
                let create = Smb2CreateRequest::decode(body).unwrap();
                assert!(create
                    .create_options
                    .contains(Smb2CreateOptions::DIRECTORY_FILE));
                let id = counts.creates.fetch_add(1, Ordering::SeqCst) + 1;
                handles.insert(id, 0);
                create_response_body(
                    Smb2FileId {
                        persistent: id,
                        volatile: id,
                    },
                    Smb2FileAttributes::DIRECTORY,
                    0,
                )
            }
            Smb2Command::QueryDirectory => {
                counts.queries.fetch_add(1, Ordering::SeqCst);
                let query = Smb2QueryDirectoryRequest::decode(body).unwrap();
                assert_eq!(query.file_index, 0); // Never an index-based resume.
                let page = handles
                    .get_mut(&query.file_id.persistent)
                    .expect("same open handle");
                assert_eq!(
                    query.flags.contains(Smb2QueryDirectoryFlags::RESTART_SCANS),
                    *page == 0
                );
                let names: &[&str] = match *page {
                    0 => &[".", "..", "alpha", "beta", "gamma"],
                    1 => &["delta", "epsilon"],
                    _ => &[],
                };
                *page += 1;
                if names.is_empty() {
                    response.status_or_channel_sequence = SmbNtStatus::NO_MORE_FILES.0;
                    Vec::new()
                } else {
                    let mut buffer = Vec::new();
                    for (index, name) in names.iter().enumerate() {
                        // Deliberately identical file_index values across all records.
                        let mut record = directory_entry_record(
                            7,
                            name,
                            42,
                            42,
                            if *name == "gamma" {
                                Smb2FileAttributes::DIRECTORY
                            } else {
                                Smb2FileAttributes::ARCHIVE
                            },
                        );
                        if index + 1 < names.len() {
                            let len = record.len() as u32;
                            put_u32(&mut record, 0, len);
                        }
                        buffer.extend(record);
                    }
                    query_directory_response_body(&buffer)
                }
            }
            Smb2Command::Close => {
                counts.closes.fetch_add(1, Ordering::SeqCst);
                let close = Smb2CloseRequest::decode(body).unwrap();
                assert!(
                    handles.remove(&close.file_id.persistent).is_some(),
                    "closed exactly once"
                );
                if counts.fail_close.load(Ordering::SeqCst) {
                    response.status_or_channel_sequence = 0xc000_0022;
                    vec![9, 0, 0, 0, 0, 0, 0, 0, 0]
                } else {
                    close_response_body(Smb2FileAttributes::DIRECTORY, 0)
                }
            }
            command => panic!("unexpected listing command {command:?}"),
        };
        let response_packet = response_packet(response, &body);
        if header.command == Smb2Command::Close {
            if let Some((seen, release)) = paused_close.take() {
                seen.send(()).expect("test is waiting for paused CLOSE");
                release.await.expect("test releases paused CLOSE");
                if transport.send_packet(&response_packet).await.is_err() {
                    return;
                }
                continue;
            }
        }
        transport.send_packet(&response_packet).await.unwrap();
    }
}

pub(super) async fn handle_reparse_point<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    let attributes =
        Smb2FileAttributes(Smb2FileAttributes::DIRECTORY.0 | Smb2FileAttributes::REPARSE_POINT.0);
    let record = directory_entry_record(1, "junction", 0, 0x777, attributes);
    for (step, expected) in [
        Smb2Command::Create,
        Smb2Command::QueryDirectory,
        Smb2Command::QueryDirectory,
        Smb2Command::Close,
    ]
    .into_iter()
    .enumerate()
    {
        let request = transport.recv_packet().await.expect("list reparse point");
        let header = Smb2Header::decode(&request).expect("list header");
        assert_eq!(header.command, expected);
        let body = &request[SMB2_HEADER_BYTES..];
        let response_body = match expected {
            Smb2Command::Create => {
                let create = Smb2CreateRequest::decode(body).expect("open root");
                assert_eq!(create.name, "");
                create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0)
            }
            Smb2Command::QueryDirectory if step == 1 => query_directory_response_body(&record),
            Smb2Command::QueryDirectory => Vec::new(),
            Smb2Command::Close => {
                assert_eq!(
                    Smb2CloseRequest::decode(body).expect("close root").file_id,
                    file_id
                );
                close_response_body(Smb2FileAttributes::DIRECTORY, 0)
            }
            _ => unreachable!("covered command list"),
        };
        let mut response_header = Smb2Header::new(expected, header.message_id);
        if step == 2 {
            response_header.status_or_channel_sequence = SmbNtStatus::NO_MORE_FILES.0;
        }
        transport
            .send_packet(&response_packet(response_header, &response_body))
            .await
            .expect("list response");
    }

    handle_stat_found(transport, "", record).await;
    let root = locked_create(transport, "", false, Ok(Smb2FileAttributes::DIRECTORY)).await;
    let link = locked_create(transport, "junction", true, Ok(attributes)).await;
    locked_finish(transport, link, true).await;
    locked_finish(transport, root, false).await;
}

pub(super) async fn handle_list_root<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    for (step, expected) in [
        Smb2Command::Create,
        Smb2Command::QueryDirectory,
        Smb2Command::QueryDirectory,
        Smb2Command::Close,
    ]
    .into_iter()
    .enumerate()
    {
        let request = transport.recv_packet().await.expect("list request");
        let header = Smb2Header::decode(&request).expect("list header");
        assert_eq!(header.command, expected);
        assert_eq!(header.tree_id, 0x1122_3344);
        let body = &request[SMB2_HEADER_BYTES..];
        let response_body = match expected {
            Smb2Command::Create => {
                let create = Smb2CreateRequest::decode(body).expect("create");
                assert_eq!(create.name, "");
                assert!(create
                    .create_options
                    .contains(Smb2CreateOptions::DIRECTORY_FILE));
                create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0)
            }
            Smb2Command::QueryDirectory => {
                let query = Smb2QueryDirectoryRequest::decode(body).expect("query");
                assert_eq!(
                    query.file_information_class,
                    Smb2FileInformationClass::FILE_ID_BOTH_DIRECTORY_INFORMATION
                );
                assert_eq!(
                    query.flags.contains(Smb2QueryDirectoryFlags::RESTART_SCANS),
                    step == 1
                );
                assert_eq!(query.file_id, file_id);
                if step == 1 {
                    query_directory_response_body(&directory_entry_record(
                        7,
                        "report.pdf",
                        512,
                        0x777,
                        Smb2FileAttributes::ARCHIVE,
                    ))
                } else {
                    Vec::new()
                }
            }
            Smb2Command::Close => {
                let close = Smb2CloseRequest::decode(body).expect("close");
                assert_eq!(close.file_id, file_id);
                close_response_body(Smb2FileAttributes::DIRECTORY, 0)
            }
            _ => unreachable!("covered command list"),
        };
        let mut response_header = Smb2Header::new(expected, header.message_id);
        if step == 2 {
            response_header.status_or_channel_sequence = SmbNtStatus::NO_MORE_FILES.0;
        }
        transport
            .send_packet(&response_packet(response_header, &response_body))
            .await
            .expect("list response");
    }
}
