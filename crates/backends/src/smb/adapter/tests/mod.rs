use super::*;
use iris_smb_client::packet::header::SMB2_HEADER_BYTES;
use iris_smb_client::test_support::*;
use iris_smb_client::{
    DirectTcpTransport, Smb2CloseRequest, Smb2Command, Smb2CreateDisposition, Smb2CreateOptions,
    Smb2CreateRequest, Smb2DesiredAccess, Smb2Dialect, Smb2FileId, Smb2FileInformationClass,
    Smb2Header, Smb2IoctlFlags, Smb2IoctlRequest, Smb2NegotiateRequest, Smb2QueryDirectoryFlags,
    Smb2QueryDirectoryRequest, Smb2ReadRequest, Smb2SetInfoRequest, Smb2ShareFlags,
    Smb2TreeConnectRequest, Smb2WriteRequest, SmbNtStatus, DEFAULT_COPYCHUNK_CHUNK_BYTES,
    FSCTL_SRV_COPYCHUNK, FSCTL_SRV_REQUEST_RESUME_KEY, SMB2_RESUME_KEY_BYTES,
};
use iris_smb_client::{Smb2FileInfoClass, Smb2InfoType, Smb2ShareAccess};
use std::io::Cursor;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

mod copy_move;
mod directory_safety;
mod file_io;
mod listing;
mod paths_and_protocol;

fn object_ref(backend_id: &BackendId, display_path: &str) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id: StableId(display_path.to_string()),
        },
        parent_stable_id: None,
        display_path: display_path.to_string(),
    }
}

struct FailingReader;

impl AsyncRead for FailingReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "synthetic source failure",
        )))
    }
}

struct PendingReader(Option<tokio::sync::oneshot::Sender<()>>);

impl AsyncRead for PendingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(entered) = self.0.take() {
            entered.send(()).expect("reader polled after OPEN");
        }
        Poll::Pending
    }
}

async fn check_recursive_delete(case: RecursiveDeleteCase) -> Result<(), BackendError> {
    let (config, server_task) =
        start_fake_native_server(FakeNativeScenario::DeleteTree(case)).await;
    let backend_id = BackendId("smb:native".to_string());
    let adapter = SmbAdapter::new(config, backend_id.clone());
    let object = object_ref(&backend_id, "parent/tree");
    if matches!(case, RecursiveDeleteCase::SwappedTarget) {
        assert!(adapter.stat(&object).await.unwrap().is_dir);
    }
    let result = adapter.delete(&object, DeleteMode::Permanent).await;
    server_task.await.expect("server task");
    result.map(|_| ())
}

enum MoveSourceCase {
    Commit {
        delete_status: u32,
        close_status: u32,
    },
    Refuse {
        attributes: Option<Smb2FileAttributes>,
        close_status: u32,
    },
    Abandon {
        runtime: bool,
    },
    ReadFault {
        status: u32,
    },
}

async fn handle_move_source_pin<T>(transport: &mut DirectTcpTransport<T>, case: MoveSourceCase)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    let packet = transport.recv_packet().await.unwrap();
    let header = Smb2Header::decode(&packet).unwrap();
    assert_eq!(header.command, Smb2Command::Create);
    assert_eq!(header.next_command, 0);
    let create = Smb2CreateRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
    assert_eq!(create.name, "folder\\source.bin");
    assert_eq!(create.create_disposition, Smb2CreateDisposition::Open);
    assert_eq!(
        create.desired_access.0,
        Smb2DesiredAccess::FILE_READ_DATA.0 | Smb2DesiredAccess::DELETE.0
    );
    assert_eq!(create.share_access, Smb2ShareAccess::READ);
    assert_eq!(
        create.create_options.0,
        Smb2CreateOptions::NON_DIRECTORY_FILE.0 | Smb2CreateOptions::OPEN_REPARSE_POINT.0
    );
    let (attributes, open_status) = match case {
        MoveSourceCase::Refuse {
            attributes: None, ..
        } => (Smb2FileAttributes::ARCHIVE, 0xc000_0043), // SHARING_VIOLATION
        MoveSourceCase::Refuse {
            attributes: Some(attributes),
            ..
        } => (attributes, 0),
        _ => (Smb2FileAttributes::ARCHIVE, 0),
    };
    let reply = |header: Smb2Header, status, body: Vec<u8>| {
        let mut response = Smb2Header::new(header.command, header.message_id);
        response.status_or_channel_sequence = status;
        response_packet(response, &body)
    };
    transport
        .send_packet(&reply(
            header,
            open_status,
            create_response_body(file_id, attributes, 4),
        ))
        .await
        .unwrap();
    if open_status != 0 || matches!(case, MoveSourceCase::Abandon { runtime: false }) {
        assert!(
            transport.recv_packet().await.is_err(),
            "unexpected request on unavailable pin"
        );
        return;
    }

    let close_status = match case {
        MoveSourceCase::Refuse { close_status, .. } => close_status,
        MoveSourceCase::Abandon { .. } => 0,
        MoveSourceCase::Commit { .. } | MoveSourceCase::ReadFault { .. } => {
            let packet = transport.recv_packet().await.unwrap();
            let header = Smb2Header::decode(&packet).unwrap();
            assert_eq!(header.command, Smb2Command::Read);
            let read = Smb2ReadRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
            assert_eq!(read.file_id, file_id);
            let (read_status, data) = match case {
                MoveSourceCase::ReadFault { status } => {
                    assert_eq!((read.offset, read.length), (0, 4));
                    (
                        status,
                        if status == 0 {
                            b"abc".as_slice()
                        } else {
                            b"abcd".as_slice()
                        },
                    )
                }
                _ => {
                    assert_eq!((read.offset, read.length), (1, 2));
                    (0, b"bc".as_slice())
                }
            };
            transport
                .send_packet(&reply(header, read_status, read_response_body(data)))
                .await
                .unwrap();
            let MoveSourceCase::Commit {
                delete_status,
                close_status,
            } = case
            else {
                assert!(
                    transport.recv_packet().await.is_err(),
                    "read failure must retire the generation"
                );
                return;
            };
            let packet = transport.recv_packet().await.unwrap();
            let header = Smb2Header::decode(&packet).unwrap();
            assert_eq!(header.command, Smb2Command::SetInfo);
            let disposition = Smb2SetInfoRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
            assert_eq!(disposition.file_id, file_id);
            assert_eq!(disposition.info_type, Smb2InfoType::File);
            assert_eq!(
                disposition.file_info_class,
                Smb2FileInfoClass::FILE_DISPOSITION_INFORMATION
            );
            assert_eq!(disposition.buffer, [1]);
            transport
                .send_packet(&reply(header, delete_status, set_info_response_body()))
                .await
                .unwrap();
            close_status
        }
    };
    let packet = transport.recv_packet().await.unwrap();
    let header = Smb2Header::decode(&packet).unwrap();
    assert_eq!(header.command, Smb2Command::Close);
    let close = Smb2CloseRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
    assert_eq!(close.file_id, file_id);
    assert_eq!(close.flags.0, 0);
    transport
        .send_packet(&reply(
            header,
            close_status,
            close_response_body(attributes, 4),
        ))
        .await
        .unwrap();
    if !matches!(case, MoveSourceCase::Abandon { .. }) {
        assert!(
            transport.recv_packet().await.is_err(),
            "a released pin must not make another wire request"
        );
    }
}

#[derive(Default)]
struct ListingCounts {
    creates: AtomicU64,
    queries: AtomicU64,
    closes: AtomicU64,
    fail_close: std::sync::atomic::AtomicBool,
}

enum FakeNativeScenario {
    Incremental(Arc<ListingCounts>),
    IncrementalPausedClose {
        counts: Arc<ListingCounts>,
        close_seen: tokio::sync::oneshot::Sender<()>,
        release_close: tokio::sync::oneshot::Receiver<()>,
    },
    StatMetadata,
    ReparsePoint,
    PoolInvalidation,
    ListRoot,
    ReadFile,
    MoveSource(MoveSourceCase),
    WriteFile,
    // None cancels while the source is pending; Some controls CLOSE status.
    StreamedWrite(Option<bool>),
    StreamedPipeline {
        fail_write: bool,
        entered: tokio::sync::oneshot::Sender<()>,
    },
    Mkdir,
    MoveFile,
    MoveDirectoryReparse,
    DeleteTree(RecursiveDeleteCase),
    RemoveEmptyDirectory {
        nonempty: bool,
    },
    CopyFile,
}

async fn start_fake_native_server(
    scenario: FakeNativeScenario,
) -> (SmbConnectionConfig, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut transport = DirectTcpTransport::new(stream);
        handle_negotiate(&mut transport).await;
        handle_tree_connect(&mut transport).await;
        match scenario {
            FakeNativeScenario::PoolInvalidation => {
                // No response or owner drop releases this generation: shutdown must.
                assert!(
                    transport.recv_packet().await.is_err(),
                    "stale generation reused"
                );
                let (stream, _) = listener.accept().await.unwrap();
                let mut replacement = DirectTcpTransport::new(stream);
                handle_negotiate(&mut replacement).await;
                handle_tree_connect(&mut replacement).await;
                handle_list_root(&mut replacement).await;
            }
            FakeNativeScenario::Incremental(counts) => {
                handle_incremental_listing(&mut transport, &counts, None).await
            }
            FakeNativeScenario::IncrementalPausedClose {
                counts,
                close_seen,
                release_close,
            } => {
                handle_incremental_listing(
                    &mut transport,
                    &counts,
                    Some((close_seen, release_close)),
                )
                .await
            }
            FakeNativeScenario::ReparsePoint => handle_reparse_point(&mut transport).await,
            FakeNativeScenario::StatMetadata => {
                for (name, attributes, size) in [
                    ("folder/report.pdf", Smb2FileAttributes::ARCHIVE, 512),
                    ("folder/child", Smb2FileAttributes::DIRECTORY, 0),
                ] {
                    let (parent, name) = parent_display_path_and_name(name).unwrap();
                    handle_stat_found(
                        &mut transport,
                        &parent,
                        directory_entry_record(0, &name, size, 42, attributes),
                    )
                    .await;
                }
                handle_stat_missing(&mut transport, "folder\\missing").await;
            }
            FakeNativeScenario::ListRoot => handle_list_root(&mut transport).await,
            FakeNativeScenario::ReadFile => handle_read_file(&mut transport).await,
            FakeNativeScenario::MoveSource(case) => {
                handle_move_source_pin(&mut transport, case).await
            }
            FakeNativeScenario::WriteFile => handle_write_file(&mut transport).await,
            FakeNativeScenario::StreamedWrite(close_fails) => {
                handle_stat_missing(&mut transport, "folder\\out.bin").await;
                handle_streamed_write_open(&mut transport).await;
                if let Some(fails) = close_fails {
                    let packet = transport.recv_packet().await.expect("streamed CLOSE");
                    let header = Smb2Header::decode(&packet).unwrap();
                    assert_eq!(header.command, Smb2Command::Close);
                    let body = Smb2CloseRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
                    assert_eq!(body.file_id, fake_file_id());
                    let mut response = Smb2Header::new(Smb2Command::Close, header.message_id);
                    if fails {
                        response.status_or_channel_sequence = 0xc000_0022; // STATUS_ACCESS_DENIED
                    }
                    transport
                        .send_packet(&response_packet(
                            response,
                            &if fails {
                                vec![9, 0, 0, 0, 0, 0, 0, 0, 0] // SMB2 ERROR response
                            } else {
                                close_response_body(Smb2FileAttributes::ARCHIVE, 0)
                            },
                        ))
                        .await
                        .unwrap();
                }
                if close_fails != Some(false) {
                    // No cancellation CLOSE: invalidation tears down the generation
                    // even while callers retain actor clones.
                    assert!(transport.recv_packet().await.is_err(), "old actor reused");
                    let (stream, _) = listener.accept().await.expect("replacement connection");
                    transport = DirectTcpTransport::new(stream);
                    handle_negotiate(&mut transport).await;
                    handle_tree_connect(&mut transport).await;
                }
                handle_list_root(&mut transport).await;
            }
            FakeNativeScenario::StreamedPipeline {
                fail_write,
                entered,
            } => {
                handle_stat_missing(&mut transport, "folder\\out.bin").await;
                handle_streamed_write_open(&mut transport).await;
                let mut writes = Vec::new();
                for _ in 0..2 {
                    let packet = transport.recv_packet().await.expect("pipelined write");
                    let header = Smb2Header::decode(&packet).unwrap();
                    assert_eq!(header.command, Smb2Command::Write);
                    let body = Smb2WriteRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
                    assert_eq!(body.file_id, fake_file_id());
                    writes.push((body.offset, header.message_id, body.data.len() as u32));
                }
                writes.sort_by_key(|write| write.0);
                entered.send(()).expect("writes observed");
                if fail_write {
                    // Fail the first task but hold its sibling until the
                    // replacement generation has completed useful work.
                    transport
                        .send_packet(&response_packet(
                            Smb2Header::new(Smb2Command::Write, writes.remove(0).1),
                            &write_response_body(0),
                        ))
                        .await
                        .unwrap();
                }
                // Invalidation must not wait for the unresolved sibling WRITE.
                assert!(transport.recv_packet().await.is_err(), "old actor reused");
                let (stream, _) = listener.accept().await.expect("replacement connection");
                let mut replacement = DirectTcpTransport::new(stream);
                handle_negotiate(&mut replacement).await;
                handle_tree_connect(&mut replacement).await;
                handle_list_root(&mut replacement).await;
            }
            FakeNativeScenario::Mkdir => handle_mkdir(&mut transport).await,
            FakeNativeScenario::MoveFile => handle_move_file(&mut transport).await,
            FakeNativeScenario::MoveDirectoryReparse => {
                handle_move_directory_reparse(&mut transport).await
            }
            FakeNativeScenario::DeleteTree(case) => handle_delete_tree(&mut transport, case).await,
            FakeNativeScenario::RemoveEmptyDirectory { nonempty } => {
                handle_disposition(&mut transport, "folder", true, nonempty).await;
            }
            FakeNativeScenario::CopyFile => handle_copy_file(&mut transport).await,
        }
    });
    (
        SmbConnectionConfig {
            server: addr.ip().to_string(),
            port: addr.port(),
            share_name: "share".to_string(),
            username: None,
            domain: None,
            password: None,
            workstation: None,
            allow_guest: true,
            actor: Default::default(),
            listing: Default::default(),
        },
        server_task,
    )
}

async fn handle_negotiate<T>(transport: &mut DirectTcpTransport<T>)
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

async fn handle_tree_connect<T>(transport: &mut DirectTcpTransport<T>)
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

async fn handle_incremental_listing<T>(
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

async fn handle_reparse_point<T>(transport: &mut DirectTcpTransport<T>)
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

#[derive(Clone, Copy)]
enum RecursiveDeleteCase {
    Normal,
    SwappedTarget,
    MissingTarget,
    UnreadableTarget,
    ReparseAncestor,
    BusyAncestor,
}

async fn handle_delete_tree<T>(transport: &mut DirectTcpTransport<T>, case: RecursiveDeleteCase)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let directory = Smb2FileAttributes::DIRECTORY;
    let file = Smb2FileAttributes::ARCHIVE;
    let junction = Smb2FileAttributes(directory.0 | Smb2FileAttributes::REPARSE_POINT.0);
    let swapped = matches!(case, RecursiveDeleteCase::SwappedTarget);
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
            &[("branch", directory), (".", directory), ("sibling", file)],
        )
        .await;
        let branch = locked_create(transport, r"parent\tree\branch", true, Ok(directory)).await;
        locked_queries(transport, branch, &[("child", file)]).await;
        let child = locked_create(transport, r"parent\tree\branch\child", true, Ok(file)).await;
        locked_finish(transport, child, true).await;
        locked_finish(transport, branch, true).await;
        let sibling = locked_create(transport, r"parent\tree\sibling", true, Ok(file)).await;
        locked_finish(transport, sibling, true).await;
    }
    // For the swap, SET_INFO on the exact junction FID must follow CREATE;
    // any query or open into the link target fails the wire transcript.
    locked_finish(transport, tree, true).await;
    locked_finish(transport, parent, false).await;
    locked_finish(transport, root, false).await;
}

async fn delete_exchange<T>(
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

async fn locked_create<T>(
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

async fn locked_create_with_access<T>(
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

async fn locked_queries<T>(
    transport: &mut DirectTcpTransport<T>,
    handle: Smb2FileId,
    entries: &[(&str, Smb2FileAttributes)],
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    for index in 0..=entries.len() {
        let (status, body) = match entries.get(index) {
            Some(&(name, attributes)) => (
                0,
                query_directory_response_body(&directory_entry_record(
                    index as u32,
                    name,
                    0,
                    0,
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
    }
}

async fn locked_finish<T>(transport: &mut DirectTcpTransport<T>, handle: Smb2FileId, deleting: bool)
where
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

async fn handle_list_root<T>(transport: &mut DirectTcpTransport<T>)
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

async fn handle_read_file<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    let eof = u64::from(DEFAULT_READ_CHUNK_LENGTH) + 4;

    let create = transport.recv_packet().await.expect("create/read request");
    let create_header = Smb2Header::decode(&create).expect("create header");
    assert_eq!(create_header.command, Smb2Command::Create);
    assert_eq!(create_header.tree_id, 0x1122_3344);
    let read_offset = create_header.next_command as usize;
    let first_header = Smb2Header::decode(&create[read_offset..]).expect("first read header");
    assert_eq!(first_header.command, Smb2Command::Read);
    let create_body =
        Smb2CreateRequest::decode(&create[SMB2_HEADER_BYTES..read_offset]).expect("create");
    assert_eq!(create_body.name, "folder\\file.bin");
    let first_body =
        Smb2ReadRequest::decode(&create[read_offset + SMB2_HEADER_BYTES..]).expect("first read");
    assert_eq!(first_body.file_id.persistent, u64::MAX);
    assert_eq!(first_body.file_id.volatile, u64::MAX);
    assert_eq!(first_body.offset, 0);
    assert_eq!(first_body.length, DEFAULT_READ_CHUNK_LENGTH);
    transport
        .send_packet(&compound_response_packet(vec![
            (
                Smb2Header::new(Smb2Command::Create, create_header.message_id),
                create_response_body(file_id, Smb2FileAttributes::ARCHIVE, eof),
            ),
            (
                Smb2Header::new(Smb2Command::Read, first_header.message_id),
                read_response_body(&vec![b'A'; DEFAULT_READ_CHUNK_LENGTH as usize]),
            ),
        ]))
        .await
        .expect("create/read response");

    let second_read = transport.recv_packet().await.expect("second read");
    let second_header = Smb2Header::decode(&second_read).expect("second read header");
    assert_eq!(second_header.command, Smb2Command::Read);
    assert_eq!(second_header.tree_id, 0x1122_3344);
    let second_body =
        Smb2ReadRequest::decode(&second_read[SMB2_HEADER_BYTES..]).expect("second read");
    assert_eq!(second_body.file_id, file_id);
    assert_eq!(second_body.offset, u64::from(DEFAULT_READ_CHUNK_LENGTH));
    assert_eq!(second_body.length, 4);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Read, second_header.message_id),
            &read_response_body(b"TAIL"),
        ))
        .await
        .expect("second read response");

    let close = transport.recv_packet().await.expect("close request");
    let close_header = Smb2Header::decode(&close).expect("close header");
    assert_eq!(close_header.command, Smb2Command::Close);
    assert_eq!(close_header.tree_id, 0x1122_3344);
    let close_body = Smb2CloseRequest::decode(&close[SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id, file_id);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Close, close_header.message_id),
            &close_response_body(Smb2FileAttributes::ARCHIVE, eof),
        ))
        .await
        .expect("close response");
}

async fn handle_streamed_write_open<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let packet = transport.recv_packet().await.expect("streamed OPEN");
    let header = Smb2Header::decode(&packet).unwrap();
    assert_eq!(header.command, Smb2Command::Create);
    let body = Smb2CreateRequest::decode(&packet[SMB2_HEADER_BYTES..]).unwrap();
    assert_eq!(body.name, "folder\\out.bin");
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, header.message_id),
            &create_response_body(fake_file_id(), Smb2FileAttributes::ARCHIVE, 0),
        ))
        .await
        .unwrap();
}

async fn handle_write_file<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    handle_stat_missing(transport, "folder\\out.bin").await;

    let file_id = fake_file_id();
    let create = transport.recv_packet().await.expect("create write request");
    let create_header = Smb2Header::decode(&create).expect("create write header");
    assert_eq!(create_header.command, Smb2Command::Create);
    assert_eq!(create_header.tree_id, 0x1122_3344);
    let create_body =
        Smb2CreateRequest::decode(&create[SMB2_HEADER_BYTES..]).expect("create write");
    assert_eq!(create_body.name, "folder\\out.bin");
    assert_eq!(
        create_body.create_disposition,
        Smb2CreateDisposition::Create
    );
    assert!(create_body
        .create_options
        .contains(Smb2CreateOptions::NON_DIRECTORY_FILE));
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, create_header.message_id),
            &create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 0),
        ))
        .await
        .expect("create write response");

    let write = transport.recv_packet().await.expect("write request");
    let write_header = Smb2Header::decode(&write).expect("write header");
    assert_eq!(write_header.command, Smb2Command::Write);
    assert_eq!(write_header.tree_id, 0x1122_3344);
    let write_body = Smb2WriteRequest::decode(&write[SMB2_HEADER_BYTES..]).expect("write");
    assert_eq!(write_body.file_id, file_id);
    assert_eq!(write_body.offset, 0);
    assert_eq!(write_body.data, b"native payload");
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Write, write_header.message_id),
            &write_response_body(write_body.data.len() as u32),
        ))
        .await
        .expect("write response");

    let close = transport.recv_packet().await.expect("close write request");
    let close_header = Smb2Header::decode(&close).expect("close write header");
    assert_eq!(close_header.command, Smb2Command::Close);
    assert_eq!(close_header.tree_id, 0x1122_3344);
    let close_body = Smb2CloseRequest::decode(&close[SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id, file_id);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Close, close_header.message_id),
            &close_response_body(Smb2FileAttributes::ARCHIVE, 14),
        ))
        .await
        .expect("close write response");
}

async fn handle_mkdir<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    let create = transport.recv_packet().await.expect("mkdir create request");
    let create_header = Smb2Header::decode(&create).expect("mkdir create header");
    assert_eq!(create_header.command, Smb2Command::Create);
    assert_eq!(create_header.tree_id, 0x1122_3344);
    let create_body =
        Smb2CreateRequest::decode(&create[SMB2_HEADER_BYTES..]).expect("mkdir create");
    assert_eq!(create_body.name, "folder\\new-dir");
    assert_eq!(
        create_body.create_disposition,
        Smb2CreateDisposition::Create
    );
    assert!(create_body
        .create_options
        .contains(Smb2CreateOptions::DIRECTORY_FILE));
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, create_header.message_id),
            &create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0),
        ))
        .await
        .expect("mkdir create response");

    let close = transport.recv_packet().await.expect("mkdir close request");
    let close_header = Smb2Header::decode(&close).expect("mkdir close header");
    assert_eq!(close_header.command, Smb2Command::Close);
    assert_eq!(close_header.tree_id, 0x1122_3344);
    let close_body = Smb2CloseRequest::decode(&close[SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id, file_id);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Close, close_header.message_id),
            &close_response_body(Smb2FileAttributes::DIRECTORY, 0),
        ))
        .await
        .expect("mkdir close response");
}

async fn handle_move_file<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    handle_move(
        transport,
        "file.bin",
        "renamed.bin",
        Smb2FileAttributes::ARCHIVE,
        32,
        false,
    )
    .await;
}

async fn handle_move_directory_reparse<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    handle_move(
        transport,
        "junction",
        "renamed-junction",
        Smb2FileAttributes(Smb2FileAttributes::DIRECTORY.0 | Smb2FileAttributes::REPARSE_POINT.0),
        0,
        true,
    )
    .await;
}

async fn handle_move<T>(
    transport: &mut DirectTcpTransport<T>,
    source: &str,
    target: &str,
    attributes: Smb2FileAttributes,
    size: u64,
    is_directory: bool,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    handle_stat_found(
        transport,
        "",
        directory_entry_record(1, source, size, 0x100, attributes),
    )
    .await;
    handle_stat_missing(transport, target).await;

    let file_id = fake_file_id();
    let request = transport
        .recv_packet()
        .await
        .expect("rename compound request");
    let create_header = Smb2Header::decode(&request).expect("rename create header");
    let set_offset = create_header.next_command as usize;
    let set_info_header =
        Smb2Header::decode(&request[set_offset..]).expect("rename set info header");
    let close_offset = set_offset + set_info_header.next_command as usize;
    let close_header = Smb2Header::decode(&request[close_offset..]).expect("rename close header");
    assert_eq!(create_header.command, Smb2Command::Create);
    assert_eq!(set_info_header.command, Smb2Command::SetInfo);
    assert_eq!(close_header.command, Smb2Command::Close);
    let create_body =
        Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..set_offset]).expect("rename create");
    assert_eq!(create_body.name, source);
    assert!(create_body
        .desired_access
        .contains(Smb2DesiredAccess::DELETE));
    assert!(create_body
        .create_options
        .contains(Smb2CreateOptions::OPEN_REPARSE_POINT));
    assert_eq!(
        create_body
            .create_options
            .contains(Smb2CreateOptions::DIRECTORY_FILE),
        is_directory
    );
    assert_eq!(
        create_body
            .create_options
            .contains(Smb2CreateOptions::NON_DIRECTORY_FILE),
        !is_directory
    );
    assert_eq!(
        create_body.file_attributes,
        if is_directory {
            Smb2FileAttributes::DIRECTORY
        } else {
            Smb2FileAttributes::NORMAL
        }
    );
    let set_info_body =
        Smb2SetInfoRequest::decode(&request[set_offset + SMB2_HEADER_BYTES..close_offset])
            .expect("rename set info");
    assert_eq!(set_info_body.info_type, Smb2InfoType::File);
    assert_eq!(
        set_info_body.file_info_class,
        Smb2FileInfoClass::FILE_RENAME_INFORMATION
    );
    assert_eq!(set_info_body.file_id.persistent, u64::MAX);
    assert_eq!(set_info_body.file_id.volatile, u64::MAX);
    assert_eq!(set_info_body.buffer[0], 0);
    assert_eq!(
        u32::from_le_bytes([
            set_info_body.buffer[16],
            set_info_body.buffer[17],
            set_info_body.buffer[18],
            set_info_body.buffer[19]
        ]),
        encode_utf16le(target).len() as u32
    );
    assert_eq!(
        &set_info_body.buffer[20..],
        encode_utf16le(target).as_slice()
    );
    let close_body =
        Smb2CloseRequest::decode(&request[close_offset + SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id.persistent, u64::MAX);
    assert_eq!(close_body.file_id.volatile, u64::MAX);
    transport
        .send_packet(&compound_response_packet(vec![
            (
                Smb2Header::new(Smb2Command::Create, create_header.message_id),
                create_response_body(file_id, attributes, size),
            ),
            (
                Smb2Header::new(Smb2Command::SetInfo, set_info_header.message_id),
                set_info_response_body(),
            ),
            (
                Smb2Header::new(Smb2Command::Close, close_header.message_id),
                close_response_body(attributes, size),
            ),
        ]))
        .await
        .expect("rename compound response");
}

async fn handle_disposition<T>(
    transport: &mut DirectTcpTransport<T>,
    name: &str,
    is_directory: bool,
    nonempty: bool,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let file_id = fake_file_id();
    let request = transport
        .recv_packet()
        .await
        .expect("delete compound request");
    let create_header = Smb2Header::decode(&request).expect("delete create header");
    let set_offset = create_header.next_command as usize;
    let set_info_header =
        Smb2Header::decode(&request[set_offset..]).expect("delete set info header");
    let close_offset = set_offset + set_info_header.next_command as usize;
    let close_header = Smb2Header::decode(&request[close_offset..]).expect("delete close header");
    let create_body =
        Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..set_offset]).expect("delete create");
    assert_eq!(create_body.name, name);
    assert_eq!(create_body.create_disposition, Smb2CreateDisposition::Open);
    assert!(create_body
        .desired_access
        .contains(Smb2DesiredAccess::DELETE));
    assert!(create_body.create_options.contains(if is_directory {
        Smb2CreateOptions::DIRECTORY_FILE
    } else {
        Smb2CreateOptions::NON_DIRECTORY_FILE
    }));
    let set_info_body =
        Smb2SetInfoRequest::decode(&request[set_offset + SMB2_HEADER_BYTES..close_offset])
            .expect("delete set info");
    assert_eq!(set_info_body.info_type, Smb2InfoType::File);
    assert_eq!(
        set_info_body.file_info_class,
        Smb2FileInfoClass::FILE_DISPOSITION_INFORMATION
    );
    assert_eq!(set_info_body.file_id.persistent, u64::MAX);
    assert_eq!(set_info_body.file_id.volatile, u64::MAX);
    assert_eq!(set_info_body.buffer, vec![1]);
    let close_body =
        Smb2CloseRequest::decode(&request[close_offset + SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id.persistent, u64::MAX);
    assert_eq!(close_body.file_id.volatile, u64::MAX);
    let attributes = if is_directory {
        Smb2FileAttributes::DIRECTORY
    } else {
        Smb2FileAttributes::ARCHIVE
    };
    let mut disposition = Smb2Header::new(Smb2Command::SetInfo, set_info_header.message_id);
    if nonempty {
        disposition.status_or_channel_sequence = SmbNtStatus::DIRECTORY_NOT_EMPTY.0;
    }
    transport
        .send_packet(&compound_response_packet(vec![
            (
                Smb2Header::new(Smb2Command::Create, create_header.message_id),
                create_response_body(file_id, attributes, 32),
            ),
            (disposition, set_info_response_body()),
            (
                Smb2Header::new(Smb2Command::Close, close_header.message_id),
                close_response_body(attributes, 32),
            ),
        ]))
        .await
        .expect("delete compound response");
}

async fn handle_copy_file<T>(transport: &mut DirectTcpTransport<T>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let source_eof = u64::from(DEFAULT_COPYCHUNK_CHUNK_BYTES) + 7;
    let source_mtime = 116_444_736_020_000_000;
    handle_stat_found(
        transport,
        "",
        directory_entry_record(
            1,
            "file.bin",
            source_eof,
            0x100,
            Smb2FileAttributes::ARCHIVE,
        ),
    )
    .await;
    handle_stat_missing(transport, "copy.bin").await;

    let source_file_id = Smb2FileId {
        persistent: 0x1111_2222_3333_4444,
        volatile: 0x5555_6666_7777_8888,
    };
    let target_file_id = Smb2FileId {
        persistent: 0x9999_aaaa_bbbb_cccc,
        volatile: 0xdddd_eeee_ffff_0001,
    };
    let resume_key = [0x6b; SMB2_RESUME_KEY_BYTES];

    let source_create = transport
        .recv_packet()
        .await
        .expect("copy source create request");
    let source_create_header =
        Smb2Header::decode(&source_create).expect("copy source create header");
    assert_eq!(source_create_header.command, Smb2Command::Create);
    assert_eq!(source_create_header.tree_id, 0x1122_3344);
    let source_create_body =
        Smb2CreateRequest::decode(&source_create[SMB2_HEADER_BYTES..]).expect("copy source create");
    assert_eq!(source_create_body.name, "file.bin");
    assert!(source_create_body
        .desired_access
        .contains(Smb2DesiredAccess::GENERIC_READ));
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, source_create_header.message_id),
            &create_response_body(source_file_id, Smb2FileAttributes::ARCHIVE, source_eof),
        ))
        .await
        .expect("copy source create response");

    let target_create = transport
        .recv_packet()
        .await
        .expect("copy target create request");
    let target_create_header =
        Smb2Header::decode(&target_create).expect("copy target create header");
    assert_eq!(target_create_header.command, Smb2Command::Create);
    assert_eq!(target_create_header.tree_id, 0x1122_3344);
    let target_create_body =
        Smb2CreateRequest::decode(&target_create[SMB2_HEADER_BYTES..]).expect("copy target create");
    assert_eq!(target_create_body.name, "copy.bin");
    assert_eq!(
        target_create_body.create_disposition,
        Smb2CreateDisposition::Create
    );
    assert!(target_create_body
        .desired_access
        .contains(Smb2DesiredAccess::GENERIC_WRITE));
    assert!(target_create_body
        .desired_access
        .contains(Smb2DesiredAccess::FILE_READ_DATA));
    assert!(target_create_body
        .desired_access
        .contains(Smb2DesiredAccess::FILE_WRITE_DATA));
    assert!(target_create_body
        .create_options
        .contains(Smb2CreateOptions::NON_DIRECTORY_FILE));
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, target_create_header.message_id),
            &create_response_body(target_file_id, Smb2FileAttributes::ARCHIVE, 0),
        ))
        .await
        .expect("copy target create response");

    let resume = transport
        .recv_packet()
        .await
        .expect("resume key ioctl request");
    let resume_header = Smb2Header::decode(&resume).expect("resume key ioctl header");
    assert_eq!(resume_header.command, Smb2Command::Ioctl);
    assert_eq!(resume_header.tree_id, 0x1122_3344);
    let resume_body =
        Smb2IoctlRequest::decode(&resume[SMB2_HEADER_BYTES..]).expect("resume key ioctl");
    assert_eq!(resume_body.ctl_code, FSCTL_SRV_REQUEST_RESUME_KEY);
    assert_eq!(resume_body.file_id, source_file_id);
    assert!(resume_body.input.is_empty());
    assert_eq!(resume_body.max_output_response, 32);
    assert!(resume_body.flags.contains(Smb2IoctlFlags::IS_FSCTL));
    let mut resume_output = Vec::from(resume_key);
    resume_output.extend_from_slice(&0u32.to_le_bytes());
    resume_output.extend_from_slice(&0u32.to_le_bytes());
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Ioctl, resume_header.message_id),
            &ioctl_response_body(FSCTL_SRV_REQUEST_RESUME_KEY, source_file_id, &resume_output),
        ))
        .await
        .expect("resume key response");

    let copychunk = transport
        .recv_packet()
        .await
        .expect("copychunk ioctl request");
    let copychunk_header = Smb2Header::decode(&copychunk).expect("copychunk ioctl header");
    assert_eq!(copychunk_header.command, Smb2Command::Ioctl);
    assert_eq!(copychunk_header.tree_id, 0x1122_3344);
    let copychunk_body =
        Smb2IoctlRequest::decode(&copychunk[SMB2_HEADER_BYTES..]).expect("copychunk ioctl");
    assert_eq!(copychunk_body.ctl_code, FSCTL_SRV_COPYCHUNK);
    assert_eq!(copychunk_body.file_id, target_file_id);
    assert!(copychunk_body.flags.contains(Smb2IoctlFlags::IS_FSCTL));
    assert_eq!(&copychunk_body.input[..SMB2_RESUME_KEY_BYTES], &resume_key);
    assert_eq!(le_u32(&copychunk_body.input, 24), 2);
    assert_eq!(le_u64(&copychunk_body.input, 32), 0);
    assert_eq!(le_u64(&copychunk_body.input, 40), 0);
    assert_eq!(
        le_u32(&copychunk_body.input, 48),
        DEFAULT_COPYCHUNK_CHUNK_BYTES
    );
    assert_eq!(
        le_u64(&copychunk_body.input, 56),
        u64::from(DEFAULT_COPYCHUNK_CHUNK_BYTES)
    );
    assert_eq!(
        le_u64(&copychunk_body.input, 64),
        u64::from(DEFAULT_COPYCHUNK_CHUNK_BYTES)
    );
    assert_eq!(le_u32(&copychunk_body.input, 72), 7);
    let mut copychunk_output = vec![0; 12];
    put_u32(&mut copychunk_output, 0, 2);
    put_u32(&mut copychunk_output, 4, 7);
    put_u32(&mut copychunk_output, 8, source_eof as u32);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Ioctl, copychunk_header.message_id),
            &ioctl_response_body(FSCTL_SRV_COPYCHUNK, target_file_id, &copychunk_output),
        ))
        .await
        .expect("copychunk response");

    for (label, file_id) in [
        ("copy source close request", source_file_id),
        ("copy target close request", target_file_id),
    ] {
        let close = transport.recv_packet().await.expect(label);
        let close_header = Smb2Header::decode(&close).expect("copy close header");
        assert_eq!(close_header.command, Smb2Command::Close);
        let close_body = Smb2CloseRequest::decode(&close[SMB2_HEADER_BYTES..]).expect("close");
        assert_eq!(close_body.file_id, file_id);
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Close, close_header.message_id),
                &close_response_body(Smb2FileAttributes::ARCHIVE, source_eof),
            ))
            .await
            .expect("copy close response");
    }

    let time_create = transport
        .recv_packet()
        .await
        .expect("copy time compound request");
    let time_create_header = Smb2Header::decode(&time_create).expect("copy time create header");
    let set_offset = time_create_header.next_command as usize;
    let set_info_header =
        Smb2Header::decode(&time_create[set_offset..]).expect("copy time set info header");
    let close_offset = set_offset + set_info_header.next_command as usize;
    let close_header =
        Smb2Header::decode(&time_create[close_offset..]).expect("copy time close header");
    assert_eq!(time_create_header.command, Smb2Command::Create);
    let time_create_body = Smb2CreateRequest::decode(&time_create[SMB2_HEADER_BYTES..set_offset])
        .expect("copy time create");
    assert_eq!(time_create_body.name, "copy.bin");
    assert!(time_create_body
        .desired_access
        .contains(Smb2DesiredAccess::FILE_WRITE_ATTRIBUTES));
    assert_eq!(set_info_header.command, Smb2Command::SetInfo);
    let set_info_body =
        Smb2SetInfoRequest::decode(&time_create[set_offset + SMB2_HEADER_BYTES..close_offset])
            .expect("copy time set info");
    assert_eq!(
        set_info_body.file_info_class,
        Smb2FileInfoClass::FILE_BASIC_INFORMATION
    );
    assert_eq!(set_info_body.file_id.persistent, u64::MAX);
    assert_eq!(set_info_body.file_id.volatile, u64::MAX);
    assert_eq!(le_u64(&set_info_body.buffer, 16), source_mtime);
    assert_eq!(close_header.command, Smb2Command::Close);
    let close_body =
        Smb2CloseRequest::decode(&time_create[close_offset + SMB2_HEADER_BYTES..]).expect("close");
    assert_eq!(close_body.file_id.persistent, u64::MAX);
    assert_eq!(close_body.file_id.volatile, u64::MAX);
    transport
        .send_packet(&compound_response_packet(vec![
            (
                Smb2Header::new(Smb2Command::Create, time_create_header.message_id),
                create_response_body(target_file_id, Smb2FileAttributes::ARCHIVE, source_eof),
            ),
            (
                Smb2Header::new(Smb2Command::SetInfo, set_info_header.message_id),
                set_info_response_body(),
            ),
            (
                Smb2Header::new(Smb2Command::Close, close_header.message_id),
                close_response_body(Smb2FileAttributes::ARCHIVE, source_eof),
            ),
        ]))
        .await
        .expect("copy time compound response");
}

async fn handle_stat_found<T>(
    transport: &mut DirectTcpTransport<T>,
    parent_path: &str,
    directory_record: Vec<u8>,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let entry = iris_smb_client::decode_file_id_both_directory_entries(&directory_record)
        .unwrap()
        .remove(0);
    let path = if parent_path.is_empty() {
        entry.file_name
    } else {
        format!("{parent_path}\\{}", entry.file_name)
    };
    let request = transport.recv_packet().await.expect("stat create");
    let header = Smb2Header::decode(&request).unwrap();
    assert_eq!(header.command, Smb2Command::Create);
    let create = Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..]).unwrap();
    assert_stat_request(&create, &path);
    let mut body = create_response_body(fake_file_id(), entry.file_attributes, entry.end_of_file);
    put_u64(&mut body, 8, entry.creation_time);
    put_u64(&mut body, 24, entry.last_write_time);
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Create, header.message_id),
            &body,
        ))
        .await
        .unwrap();
    let request = transport
        .recv_packet()
        .await
        .expect("stat close (not query directory)");
    let header = Smb2Header::decode(&request).unwrap();
    assert_eq!(header.command, Smb2Command::Close);
    assert_eq!(
        Smb2CloseRequest::decode(&request[SMB2_HEADER_BYTES..])
            .unwrap()
            .file_id,
        fake_file_id()
    );
    transport
        .send_packet(&response_packet(
            Smb2Header::new(Smb2Command::Close, header.message_id),
            &close_response_body(entry.file_attributes, entry.end_of_file),
        ))
        .await
        .unwrap();
}

fn assert_stat_request(create: &Smb2CreateRequest, path: &str) {
    assert_eq!(create.name, path);
    assert_eq!(
        create.desired_access,
        Smb2DesiredAccess::FILE_READ_ATTRIBUTES
    );
    assert_eq!(create.create_disposition, Smb2CreateDisposition::Open);
    assert_eq!(create.create_options, Smb2CreateOptions::OPEN_REPARSE_POINT);
}

async fn handle_stat_missing<T>(transport: &mut DirectTcpTransport<T>, path: &str)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = transport.recv_packet().await.expect("stat missing create");
    let header = Smb2Header::decode(&request).unwrap();
    assert_eq!(header.command, Smb2Command::Create);
    let create = Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..]).unwrap();
    assert_stat_request(&create, path);
    let mut response = Smb2Header::new(Smb2Command::Create, header.message_id);
    response.status_or_channel_sequence = 0xc000_0034; // STATUS_OBJECT_NAME_NOT_FOUND
    transport
        .send_packet(&response_packet(response, &[]))
        .await
        .unwrap();
}

fn fake_file_id() -> Smb2FileId {
    Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    }
}

fn ioctl_response_body(ctl_code: u32, file_id: Smb2FileId, output: &[u8]) -> Vec<u8> {
    iris_smb_client::smb2_ioctl_response_body(ctl_code, file_id, output, Smb2IoctlFlags::IS_FSCTL)
        .expect("ioctl response body")
}

fn directory_entry_record(
    file_index: u32,
    file_name: &str,
    end_of_file: u64,
    file_id: u64,
    attributes: Smb2FileAttributes,
) -> Vec<u8> {
    let file_name_bytes = encode_utf16le(file_name);
    let mut body = vec![0; 104 + file_name_bytes.len()];
    put_u32(&mut body, 4, file_index);
    put_u64(&mut body, 8, 116_444_736_010_000_000);
    put_u64(&mut body, 24, 116_444_736_020_000_000);
    put_u64(&mut body, 40, end_of_file);
    put_u64(&mut body, 48, end_of_file);
    put_u32(&mut body, 56, attributes.0);
    put_u32(&mut body, 60, file_name_bytes.len() as u32);
    put_u64(&mut body, 96, file_id);
    body[104..].copy_from_slice(&file_name_bytes);
    body
}
