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
mod fake_delete;
mod fake_file_io;

use fake_file_io::*;
mod fake_mutations;

use fake_mutations::*;
mod fake_protocol;

use fake_protocol::*;

use fake_delete::*;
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
