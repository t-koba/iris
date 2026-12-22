use super::*;
use crate::actor::SmbConnectionActor;
use crate::test_support::*;

use crate::packet::create::Smb2FileAttributes;
use crate::packet::header::{Smb2Command, Smb2Header, SMB2_HEADER_BYTES};
use crate::transport::DirectTcpTransport;

use tokio::io::{duplex, DuplexStream};

#[tokio::test]
async fn actor_open_and_close_file_uses_actor_tree_state() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    actor.set_ids(0, 0x1122_3344).await.expect("ids");
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        for expected in [Smb2Command::Create, Smb2Command::Close] {
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.command, expected);
            assert_eq!(header.tree_id, 0x1122_3344);
            let body = &request[SMB2_HEADER_BYTES..];
            let response_body = match expected {
                Smb2Command::Create => {
                    let create = Smb2CreateRequest::decode(body).expect("create");
                    assert_eq!(create.name, "folder/file.bin");
                    create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 7)
                }
                Smb2Command::Close => {
                    let close = Smb2CloseRequest::decode(body).expect("close");
                    assert_eq!(close.file_id, file_id);
                    close_response_body(Smb2FileAttributes::ARCHIVE, 7)
                }
                _ => unreachable!("covered command list"),
            };
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(expected, header.message_id),
                    &response_body,
                ))
                .await
                .expect("response");
        }
    });

    let file = open_file_for_read(&actor, "folder/file.bin")
        .await
        .expect("open");
    assert_eq!(file.file_id, file_id);
    let close = close(&actor, file).await.expect("close");
    assert_eq!(close.end_of_file, 7);
    server_task.await.expect("server task");
}

async fn recv_move_request(
    transport: &mut DirectTcpTransport<DuplexStream>,
    command: Smb2Command,
) -> (Smb2Header, Vec<u8>) {
    let packet = tokio::time::timeout(std::time::Duration::from_secs(2), transport.recv_packet())
        .await
        .expect("request timeout")
        .expect("request");
    let header = Smb2Header::decode(&packet).expect("header");
    assert_eq!(header.command, command);
    assert_eq!(header.next_command, 0);
    (
        Smb2Header::new(command, header.message_id),
        packet[SMB2_HEADER_BYTES..].to_vec(),
    )
}

#[tokio::test]
async fn move_source_pin_opens_with_read_only_sharing_and_uses_one_file_id() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let owned_actor = actor.clone();
    let task = tokio::spawn(async move {
        let source = open_file_for_move_source(&owned_actor, "folder\\source.bin")
            .await
            .expect("open move source");
        mark_for_deletion(&owned_actor, &source)
            .await
            .expect("set disposition");
        close_guarded(&owned_actor, source).await.expect("close");
    });
    let mut transport = DirectTcpTransport::new(server);
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };

    let (header, body) = recv_move_request(&mut transport, Smb2Command::Create).await;
    let create = Smb2CreateRequest::decode(&body).expect("CREATE body");
    assert_eq!(create.name, "folder\\source.bin");
    assert_eq!(create.desired_access.0, 0x0001_0001); // DELETE | FILE_READ_DATA
    assert_eq!(create.share_access.0, 0x0000_0001); // FILE_SHARE_READ only
    assert_eq!(create.create_disposition, Smb2CreateDisposition::Open);
    assert_eq!(create.create_options.0, 0x0020_0040); // OPEN_REPARSE_POINT | NON_DIRECTORY_FILE
    assert!(create.create_contexts.is_empty()); // No durable handle request.
    transport
        .send_packet(&response_packet(
            header,
            &create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 7),
        ))
        .await
        .expect("CREATE response");

    let (header, body) = recv_move_request(&mut transport, Smb2Command::SetInfo).await;
    let disposition = Smb2SetInfoRequest::decode(&body).expect("SET_INFO body");
    assert_eq!(disposition.file_id, file_id);
    assert_eq!(disposition.info_type, Smb2InfoType::File);
    assert_eq!(
        disposition.file_info_class,
        Smb2FileInfoClass::FILE_DISPOSITION_INFORMATION
    );
    assert_eq!(disposition.buffer, [1]); // DeletePending = TRUE
    transport
        .send_packet(&response_packet(header, &set_info_response_body()))
        .await
        .expect("SET_INFO response");

    let (header, body) = recv_move_request(&mut transport, Smb2Command::Close).await;
    let close = Smb2CloseRequest::decode(&body).expect("CLOSE body");
    assert_eq!(close.file_id, file_id);
    assert_eq!(close.flags, Smb2CloseFlags::default());
    let mut response_body = [0; 60];
    put_u16(&mut response_body, 0, 60);
    transport
        .send_packet(&response_packet(header, &response_body))
        .await
        .expect("CLOSE response");
    task.await.expect("move pin task");
    assert!(actor.state().await.is_ok());
}

#[tokio::test]
async fn move_source_pin_refusal_returns_no_handle_and_keeps_actor_healthy() {
    for status in [0xc000_0043, 0xc000_0022] {
        // SHARING_VIOLATION, ACCESS_DENIED
        let (client, server) = duplex(4096);
        let actor = SmbConnectionActor::spawn(client);
        let caller = actor.clone();
        let task = tokio::spawn(async move { open_file_for_move_source(&caller, "x").await });
        let mut transport = DirectTcpTransport::new(server);
        let (mut header, _) = recv_move_request(&mut transport, Smb2Command::Create).await;
        header.status_or_channel_sequence = status;
        transport
            .send_packet(&response_packet(header, &[9, 0, 0, 0, 0, 0, 0, 0, 0]))
            .await
            .expect("CREATE refusal");

        assert!(matches!(
            task.await.expect("open task").expect_err("refusal returned a handle"),
            SmbConnectionError::UnexpectedStatus { command: Smb2Command::Create, status: actual }
                if status == actual
        ));
        assert!(
            actor.state().await.is_ok(),
            "explicit CREATE refusal lost the actor"
        );
    }
}

#[tokio::test]
async fn move_source_pin_invalidates_actor_on_cancellation_or_malformed_response() {
    for command in [Smb2Command::Create, Smb2Command::Close] {
        for cancel in [true, false] {
            let (client, server) = duplex(4096);
            let actor = SmbConnectionActor::spawn(client);
            let owned_actor = actor.clone();
            let task = tokio::spawn(async move {
                let handle = open_file_for_move_source(&owned_actor, "source.bin").await?;
                close_guarded(&owned_actor, handle).await
            });
            let mut transport = DirectTcpTransport::new(server);
            let (mut header, _) = recv_move_request(&mut transport, Smb2Command::Create).await;
            if command == Smb2Command::Close {
                let file_id = Smb2FileId {
                    persistent: 1,
                    volatile: 2,
                };
                transport
                    .send_packet(&response_packet(
                        header,
                        &create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 7),
                    ))
                    .await
                    .expect("CREATE response");
                (header, _) = recv_move_request(&mut transport, command).await;
            }
            if cancel {
                task.abort();
                assert!(task.await.expect_err("cancelled task").is_cancelled());
            } else {
                transport
                    .send_packet(&response_packet(header, &[]))
                    .await
                    .expect("malformed success response");
                assert!(matches!(
                    task.await.expect("pin task"),
                    Err(SmbConnectionError::Protocol(_))
                ));
            }
            assert!(
                actor.state().await.is_err(),
                "ambiguous {command:?} reused the actor"
            );
            assert!(tokio::time::timeout(
                std::time::Duration::from_secs(2),
                transport.recv_packet()
            )
            .await
            .expect("actor did not close the transport")
            .is_err());
        }
    }
}

#[tokio::test]
async fn stat_opens_the_reparse_point_instead_of_its_target() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    actor.set_ids(0, 0x1122_3344).await.expect("ids");
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("create request");
        let header = Smb2Header::decode(&request).expect("create header");
        assert_eq!(header.command, Smb2Command::Create);
        let create =
            Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..]).expect("create request body");
        assert_eq!(create.name, "folder/junction");
        assert!(create
            .create_options
            .contains(Smb2CreateOptions::OPEN_REPARSE_POINT));
        let attributes = Smb2FileAttributes(
            Smb2FileAttributes::DIRECTORY.0 | Smb2FileAttributes::REPARSE_POINT.0,
        );
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Create, header.message_id),
                &create_response_body(file_id, attributes, 0),
            ))
            .await
            .expect("create response");

        let request = transport.recv_packet().await.expect("close request");
        let header = Smb2Header::decode(&request).expect("close header");
        assert_eq!(header.command, Smb2Command::Close);
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Close, header.message_id),
                &close_response_body(attributes, 0),
            ))
            .await
            .expect("close response");
    });

    let metadata = stat_path(&actor, "folder/junction")
        .await
        .expect("stat link itself");
    assert!(metadata
        .file_attributes
        .contains(Smb2FileAttributes::REPARSE_POINT));
    server_task.await.expect("server task");
}

#[test]
fn delete_opens_the_requested_kind_without_following_reparse_points() {
    for (is_directory, kind_option) in [
        (false, Smb2CreateOptions::NON_DIRECTORY_FILE),
        (true, Smb2CreateOptions::DIRECTORY_FILE),
    ] {
        let create = delete_access_request("link", is_directory);
        assert!(create.create_options.contains(kind_option));
        assert!(create
            .create_options
            .contains(Smb2CreateOptions::OPEN_REPARSE_POINT));
    }
}

#[tokio::test]
async fn copychunk_target_open_requests_read_and_write_data_access() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    actor.set_ids(0, 0x1122_3344).await.expect("ids");
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("create request");
        let header = Smb2Header::decode(&request).expect("header");
        assert_eq!(header.command, Smb2Command::Create);
        assert_eq!(header.tree_id, 0x1122_3344);
        let create = Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..]).expect("create");
        assert_eq!(create.name, "folder/copy-target.bin");
        assert!(create
            .desired_access
            .contains(Smb2DesiredAccess::FILE_READ_DATA));
        assert!(create
            .desired_access
            .contains(Smb2DesiredAccess::FILE_WRITE_DATA));
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Create, header.message_id),
                &create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 0),
            ))
            .await
            .expect("response");
    });

    let target = open_file_for_copychunk_target(
        &actor,
        "folder/copy-target.bin",
        Smb2CreateDisposition::Create,
    )
    .await
    .expect("open COPYCHUNK target");
    assert_eq!(target.file_id, file_id);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn actor_set_file_basic_info_uses_write_attributes_set_info_and_close() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 3);
    actor.set_ids(0, 0x1122_3344).await.expect("ids");
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let info = Smb2FileBasicInformation {
        creation_time: 0,
        last_access_time: 0,
        last_write_time: 0x0102_0304_0506_0708,
        change_time: 0,
        file_attributes: Smb2FileAttributes(0),
    };
    let expected_buffer = smb2_file_basic_information(info);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("compound request");
        let create_header = Smb2Header::decode(&request).expect("create header");
        let set_offset = create_header.next_command as usize;
        let set_header = Smb2Header::decode(&request[set_offset..]).expect("set header");
        let close_offset = set_offset + set_header.next_command as usize;
        let close_header = Smb2Header::decode(&request[close_offset..]).expect("close header");
        assert_eq!(create_header.command, Smb2Command::Create);
        assert_eq!(set_header.command, Smb2Command::SetInfo);
        assert_eq!(close_header.command, Smb2Command::Close);
        assert_eq!(create_header.tree_id, 0x1122_3344);

        let create =
            Smb2CreateRequest::decode(&request[SMB2_HEADER_BYTES..set_offset]).expect("create");
        assert_eq!(create.name, "folder/file.bin");
        assert!(create
            .desired_access
            .contains(Smb2DesiredAccess::FILE_WRITE_ATTRIBUTES));
        assert!(!create
            .create_options
            .contains(Smb2CreateOptions::NON_DIRECTORY_FILE));
        assert!(!create
            .create_options
            .contains(Smb2CreateOptions::DIRECTORY_FILE));
        let set_info =
            Smb2SetInfoRequest::decode(&request[set_offset + SMB2_HEADER_BYTES..close_offset])
                .expect("set info");
        assert_eq!(set_info.info_type, Smb2InfoType::File);
        assert_eq!(
            set_info.file_info_class,
            Smb2FileInfoClass::FILE_BASIC_INFORMATION
        );
        assert_eq!(set_info.file_id.persistent, u64::MAX);
        assert_eq!(set_info.file_id.volatile, u64::MAX);
        assert_eq!(set_info.buffer, expected_buffer);
        let close =
            Smb2CloseRequest::decode(&request[close_offset + SMB2_HEADER_BYTES..]).expect("close");
        assert_eq!(close.file_id.persistent, u64::MAX);
        assert_eq!(close.file_id.volatile, u64::MAX);

        transport
            .send_packet(&compound_response_packet(vec![
                (
                    Smb2Header::new(Smb2Command::Create, create_header.message_id),
                    create_response_body(file_id, Smb2FileAttributes::ARCHIVE, 7),
                ),
                (
                    Smb2Header::new(Smb2Command::SetInfo, set_header.message_id),
                    set_info_response_body(),
                ),
                (
                    Smb2Header::new(Smb2Command::Close, close_header.message_id),
                    close_response_body(Smb2FileAttributes::ARCHIVE, 7),
                ),
            ]))
            .await
            .expect("compound response");
    });

    set_basic_info(&actor, "folder/file.bin", info)
        .await
        .expect("set basic info");
    server_task.await.expect("server task");
}

#[tokio::test]
async fn pipelined_read_ranges_preserve_requested_order_for_out_of_order_responses() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 2);
    let file = SmbHandle {
        file_id: Smb2FileId {
            persistent: 0x0102_0304_0506_0708,
            volatile: 0x1112_1314_1516_1718,
        },
        end_of_file: 8,
        allocation_size: 4096,
        file_attributes: Smb2FileAttributes::ARCHIVE,
    };
    let server_file_id = file.file_id;
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let first = transport.recv_packet().await.expect("first read");
        let second = transport.recv_packet().await.expect("second read");
        let first_header = Smb2Header::decode(&first).expect("first header");
        let second_header = Smb2Header::decode(&second).expect("second header");
        let first_read = Smb2ReadRequest::decode(&first[SMB2_HEADER_BYTES..]).expect("first body");
        let second_read =
            Smb2ReadRequest::decode(&second[SMB2_HEADER_BYTES..]).expect("second body");
        assert_eq!(first_header.credit_charge, 1);
        assert_eq!(second_header.credit_charge, 1);
        assert_eq!(first_read.file_id, server_file_id);
        assert_eq!(second_read.file_id, server_file_id);
        assert_eq!(first_read.offset, 0);
        assert_eq!(second_read.offset, 4);

        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Read, second_header.message_id),
                &read_response_body(b"BBBB"),
            ))
            .await
            .expect("second response");
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Read, first_header.message_id),
                &read_response_body(b"AAAA"),
            ))
            .await
            .expect("first response");
    });

    let chunks = read_file_ranges_pipelined(
        &actor,
        &file,
        [
            SmbReadRange {
                offset: 0,
                length: 4,
            },
            SmbReadRange {
                offset: 4,
                length: 4,
            },
        ],
        DEFAULT_READ_PIPELINE_DEPTH,
    )
    .await
    .expect("pipeline read");

    assert_eq!(chunks, vec![b"AAAA".to_vec(), b"BBBB".to_vec()]);
    server_task.await.expect("server task");
}

#[tokio::test]
async fn pipelined_read_ranges_charge_large_reads_by_64k_units() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn_with_initial_credits(client, 16);
    let file = SmbHandle {
        file_id: Smb2FileId {
            persistent: 0x0102_0304_0506_0708,
            volatile: 0x1112_1314_1516_1718,
        },
        end_of_file: u64::from(DEFAULT_READ_CHUNK_LENGTH),
        allocation_size: u64::from(DEFAULT_READ_CHUNK_LENGTH),
        file_attributes: Smb2FileAttributes::ARCHIVE,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("read");
        let header = Smb2Header::decode(&request).expect("header");
        let read = Smb2ReadRequest::decode(&request[SMB2_HEADER_BYTES..]).expect("body");
        assert_eq!(header.credit_charge, 16);
        assert_eq!(read.length, DEFAULT_READ_CHUNK_LENGTH);

        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Read, header.message_id),
                &read_response_body(b"chunk"),
            ))
            .await
            .expect("response");
    });

    let chunks = read_file_ranges_pipelined(
        &actor,
        &file,
        [SmbReadRange {
            offset: 0,
            length: DEFAULT_READ_CHUNK_LENGTH,
        }],
        DEFAULT_READ_PIPELINE_DEPTH,
    )
    .await
    .expect("pipeline read");

    assert_eq!(chunks, vec![b"chunk".to_vec()]);
    assert_eq!(
        actor.state().await.expect("actor state").next_message_id,
        16
    );
    server_task.await.expect("server task");
}
