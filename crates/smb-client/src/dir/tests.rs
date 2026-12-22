use super::*;
use crate::test_support::*;

use crate::packet::close::Smb2CloseRequest;
use crate::packet::create::Smb2FileId;

use crate::packet::create::Smb2CreateRequest;
use crate::packet::header::{Smb2Command, Smb2Header, SMB2_HEADER_BYTES};
use crate::packet::query_directory::Smb2QueryDirectoryRequest;
use crate::transport::DirectTcpTransport;
use crate::wire::{align8, encode_utf16le, put_u32, put_u64};
use tokio::io::duplex;

#[tokio::test]
async fn cancelled_enumeration_open_page_and_close_stop_generation() {
    for command in [
        Smb2Command::Create,
        Smb2Command::QueryDirectory,
        Smb2Command::Close,
    ] {
        let (client, server) = duplex(8192);
        let actor = SmbConnectionActor::spawn(client);
        let owned_actor = actor.clone();
        let task = tokio::spawn(async move {
            let mut directory = SmbDirectoryEnumeration::open(&owned_actor, "folder")
                .await
                .unwrap();
            if command == Smb2Command::Close {
                directory.close().await.unwrap();
            } else {
                directory
                    .next_page(std::num::NonZeroUsize::new(1).unwrap())
                    .await
                    .unwrap();
            }
        });
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.unwrap();
        let header = Smb2Header::decode(&request).unwrap();
        assert_eq!(header.command, Smb2Command::Create);
        if command != Smb2Command::Create {
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(Smb2Command::Create, header.message_id),
                    &create_response_body(
                        Smb2FileId {
                            persistent: 1,
                            volatile: 2,
                        },
                        Smb2FileAttributes::DIRECTORY,
                        0,
                    ),
                ))
                .await
                .unwrap();
            let request = transport.recv_packet().await.unwrap();
            assert_eq!(Smb2Header::decode(&request).unwrap().command, command);
        }
        // Leave the response outstanding, then cancel the sole state owner.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            actor.state().await.is_err(),
            "cancelled {command:?} reused its generation"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), transport.recv_packet())
                .await
                .unwrap()
                .is_err()
        );
    }
}

#[tokio::test]
async fn explicit_create_refusal_does_not_stop_the_actor_generation() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("create");
        let header = Smb2Header::decode(&request).expect("header");
        assert_eq!(header.command, Smb2Command::Create);
        let mut response = Smb2Header::new(Smb2Command::Create, header.message_id);
        response.status_or_channel_sequence = 0xc000_0022; // STATUS_ACCESS_DENIED
        transport
            .send_packet(&response_packet(response, &[]))
            .await
            .expect("refusal");
        assert!(transport.recv_packet().await.is_err());
    });

    let error = match SmbDirectoryEnumeration::open(&actor, "folder").await {
        Err(error) => error,
        Ok(_) => panic!("CREATE refusal was accepted"),
    };
    assert!(matches!(
        error,
        SmbConnectionError::UnexpectedStatus {
            command: Smb2Command::Create,
            ..
        }
    ));
    assert!(
        actor.state().await.is_ok(),
        "explicit refusal is not a lost handle"
    );
    actor.shutdown();
    server_task.await.expect("server task");
}

#[tokio::test]
async fn query_directory_refusal_preserves_numeric_request_context() {
    let (client, server) = duplex(8192);
    let actor = SmbConnectionActor::spawn(client);
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let create_packet = transport.recv_packet().await.expect("create request");
        let create_header = Smb2Header::decode(&create_packet).expect("create header");
        assert_eq!(create_header.command, Smb2Command::Create);
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Create, create_header.message_id),
                &create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0),
            ))
            .await
            .expect("create response");

        let query_packet = transport.recv_packet().await.expect("query request");
        let query_header = Smb2Header::decode(&query_packet).expect("query header");
        assert_eq!(query_header.command, Smb2Command::QueryDirectory);
        assert_eq!(query_header.credit_charge, 0);
        let query = Smb2QueryDirectoryRequest::decode(&query_packet[SMB2_HEADER_BYTES..])
            .expect("query body");
        assert_eq!(query.file_information_class.0, 0x25);
        assert_eq!(query.flags.0, 0x01);
        assert_eq!(query.file_index, 0);
        assert_eq!(query.file_id, file_id);
        assert_eq!(query.file_name, "*");
        assert_eq!(query.output_buffer_length, 65_536);

        let mut query_response =
            Smb2Header::new(Smb2Command::QueryDirectory, query_header.message_id);
        query_response.status_or_channel_sequence = 0xc000_000d;
        query_response.credit_request_response = 3;
        transport
            .send_packet(&response_packet(query_response, &[]))
            .await
            .expect("query refusal");

        let close_packet = transport.recv_packet().await.expect("close request");
        let close_header = Smb2Header::decode(&close_packet).expect("close header");
        assert_eq!(close_header.command, Smb2Command::Close);
        assert_eq!(
            Smb2CloseRequest::decode(&close_packet[SMB2_HEADER_BYTES..])
                .expect("close body")
                .file_id,
            file_id
        );
        transport
            .send_packet(&response_packet(
                Smb2Header::new(Smb2Command::Close, close_header.message_id),
                &close_response_body(Smb2FileAttributes::DIRECTORY, 0),
            ))
            .await
            .expect("close response");
    });

    let mut directory = SmbDirectoryEnumeration::open(&actor, "folder")
        .await
        .expect("open");
    let error = directory
        .next_page(std::num::NonZeroUsize::new(1).unwrap())
        .await
        .expect_err("query refusal");
    assert!(matches!(
        error,
        SmbConnectionError::UnexpectedQueryDirectoryStatus {
            status: 0xc000_000d,
            file_information_class: 0x25,
            flags: 0x01,
            file_index: 0,
            file_id_persistent: 0x0102_0304_0506_0708,
            file_id_volatile: 0x1112_1314_1516_1718,
            file_name_bytes: 2,
            output_buffer_length: 65_536,
            request_credit_charge: 0,
            response_credits_granted: 3,
            ..
        }
    ));
    assert!(directory.is_closed());
    assert!(actor.state().await.is_ok());
    server_task.await.expect("server task");
}

#[tokio::test]
async fn empty_successful_query_page_fails_closed_and_closes_handle() {
    let (client, server) = duplex(8192);
    let actor = SmbConnectionActor::spawn(client);
    let file_id = Smb2FileId {
        persistent: 3,
        volatile: 4,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        for expected in [
            Smb2Command::Create,
            Smb2Command::QueryDirectory,
            Smb2Command::Close,
        ] {
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.command, expected);
            let body = match expected {
                Smb2Command::Create => {
                    create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0)
                }
                Smb2Command::QueryDirectory => query_directory_response_body(&[]),
                Smb2Command::Close => {
                    assert_eq!(
                        Smb2CloseRequest::decode(&request[SMB2_HEADER_BYTES..])
                            .expect("close")
                            .file_id,
                        file_id
                    );
                    close_response_body(Smb2FileAttributes::DIRECTORY, 0)
                }
                _ => unreachable!(),
            };
            transport
                .send_packet(&response_packet(
                    Smb2Header::new(expected, header.message_id),
                    &body,
                ))
                .await
                .expect("response");
        }
    });

    let mut directory = SmbDirectoryEnumeration::open(&actor, "folder")
        .await
        .expect("open");
    let error = directory
        .next_page(std::num::NonZeroUsize::new(1).unwrap())
        .await
        .expect_err("empty success is malformed");
    assert!(matches!(
        error,
        SmbConnectionError::Protocol(SmbClientError::EmptyQueryDirectoryResponse)
    ));
    assert!(directory.is_closed());
    assert!(actor.state().await.is_ok());
    server_task.await.expect("server task");
}

#[tokio::test]
async fn enumeration_error_closes_and_failed_close_stops_generation() {
    for close_fails in [false, true] {
        let (client, server) = duplex(8192);
        let actor = SmbConnectionActor::spawn(client);
        let owned_actor = actor.clone();
        let task = tokio::spawn(async move {
            let mut directory = SmbDirectoryEnumeration::open(&owned_actor, "folder")
                .await
                .unwrap();
            assert!(directory
                .next_page(std::num::NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
        });
        let mut transport = DirectTcpTransport::new(server);
        for command in [
            Smb2Command::Create,
            Smb2Command::QueryDirectory,
            Smb2Command::Close,
        ] {
            let request = transport.recv_packet().await.unwrap();
            let header = Smb2Header::decode(&request).unwrap();
            assert_eq!(header.command, command);
            let mut response = Smb2Header::new(command, header.message_id);
            let body = match command {
                Smb2Command::Create => create_response_body(
                    Smb2FileId {
                        persistent: 1,
                        volatile: 2,
                    },
                    Smb2FileAttributes::DIRECTORY,
                    0,
                ),
                Smb2Command::Close if !close_fails => {
                    close_response_body(Smb2FileAttributes::DIRECTORY, 0)
                }
                _ => {
                    response.status_or_channel_sequence = 0xc000_0022;
                    Vec::new()
                }
            };
            transport
                .send_packet(&response_packet(response, &body))
                .await
                .unwrap();
        }
        task.await.unwrap();
        assert_eq!(actor.state().await.is_err(), close_fails);
    }
}

#[test]
fn decode_file_id_both_directory_entries_reads_chained_records() {
    let first = directory_entry_record(1, "alpha.txt", "ALPHA~1.TXT", 42, 0xabc);
    let second = directory_entry_record(2, "folder", "", 0, 0xdef);
    let mut buffer = Vec::new();
    let first_offset = align8(first.len());
    buffer.extend_from_slice(&with_next_offset(first, first_offset as u32));
    buffer.resize(first_offset, 0);
    buffer.extend_from_slice(&second);

    let entries = decode_file_id_both_directory_entries(&buffer).expect("decode");

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].file_index, 1);
    assert_eq!(entries[0].file_name, "alpha.txt");
    assert_eq!(entries[0].short_name.as_deref(), Some("ALPHA~1.TXT"));
    assert_eq!(entries[0].end_of_file, 42);
    assert_eq!(entries[0].file_id, 0xabc);
    assert_eq!(entries[1].file_name, "folder");
    assert_eq!(entries[1].short_name, None);
}

#[test]
fn decode_file_id_both_directory_entries_rejects_short_record_extent() {
    let mut buffer = vec![0; FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES];
    put_u32(&mut buffer, 0, 56);

    let error = decode_file_id_both_directory_entries(&buffer).expect_err("reject");

    assert_eq!(
        error,
        SmbClientError::BufferRangeOutOfBounds {
            offset: 0,
            length: FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES,
            available: 56,
        }
    );
}

#[test]
fn decode_file_id_both_directory_entries_rejects_bad_short_name_length() {
    let mut entry = directory_entry_record(1, "alpha.txt", "", 0, 1);
    entry[68] = 25;

    let error = decode_file_id_both_directory_entries(&entry).expect_err("reject");

    assert_eq!(
        error,
        SmbClientError::FieldTooLarge {
            field: "file_id_both_directory.short_name",
            length: 25,
            max: 24
        }
    );
}

#[tokio::test]
async fn actor_list_directory_once_uses_actor_tree_state() {
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    actor.set_ids(0, 0x1122_3344).await.expect("ids");
    let file_id = Smb2FileId {
        persistent: 0x0102_0304_0506_0708,
        volatile: 0x1112_1314_1516_1718,
    };
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        for (step, expected) in [
            Smb2Command::Create,
            Smb2Command::QueryDirectory,
            Smb2Command::QueryDirectory,
            Smb2Command::Close,
        ]
        .into_iter()
        .enumerate()
        {
            let request = transport.recv_packet().await.expect("request");
            let header = Smb2Header::decode(&request).expect("header");
            assert_eq!(header.command, expected);
            assert_eq!(header.tree_id, 0x1122_3344);
            let body = &request[SMB2_HEADER_BYTES..];
            let response_body = match expected {
                Smb2Command::Create => {
                    let create = Smb2CreateRequest::decode(body).expect("create");
                    assert_eq!(create.name, "share/folder");
                    assert!(create
                        .desired_access
                        .contains(Smb2DesiredAccess::FILE_READ_DATA));
                    assert!(create
                        .create_options
                        .contains(Smb2CreateOptions::DIRECTORY_FILE));
                    create_response_body(file_id, Smb2FileAttributes::DIRECTORY, 0)
                }
                Smb2Command::QueryDirectory => {
                    assert_eq!(header.credit_charge, 0);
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
                    // Repeating the pattern is compatible with servers that reject
                    // an empty continuation pattern; without RESTART_SCANS, the
                    // server continues the existing enumeration.
                    assert_eq!(query.file_name, "*");
                    assert_eq!(
                        query.output_buffer_length,
                        DEFAULT_DIRECTORY_OUTPUT_BUFFER_LENGTH
                    );
                    assert!(query.output_buffer_length <= 64 * 1024);
                    if step == 1 {
                        query_directory_response_body(&directory_entry_record(
                            7,
                            "report.pdf",
                            "",
                            512,
                            0x777,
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
                .expect("response");
        }
    });

    let entries = list_directory_once(&actor, "share/folder")
        .await
        .expect("list");

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_index, 7);
    assert_eq!(entries[0].file_name, "report.pdf");
    assert_eq!(entries[0].end_of_file, 512);
    assert_eq!(entries[0].file_id, 0x777);
    server_task.await.expect("server task");
}

fn directory_entry_record(
    file_index: u32,
    file_name: &str,
    short_name: &str,
    end_of_file: u64,
    file_id: u64,
) -> Vec<u8> {
    let file_name_bytes = encode_utf16le(file_name);
    let short_name_bytes = encode_utf16le(short_name);
    assert!(short_name_bytes.len() <= FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_BYTES);
    let mut body = vec![0; FILE_ID_BOTH_DIRECTORY_INFORMATION_FIXED_BYTES + file_name_bytes.len()];
    put_u32(&mut body, 4, file_index);
    put_u64(&mut body, 8, 100);
    put_u64(&mut body, 16, 200);
    put_u64(&mut body, 24, 300);
    put_u64(&mut body, 32, 400);
    put_u64(&mut body, 40, end_of_file);
    put_u64(&mut body, 48, align8(end_of_file as usize) as u64);
    put_u32(&mut body, 56, Smb2FileAttributes::ARCHIVE.0);
    put_u32(&mut body, 60, file_name_bytes.len() as u32);
    put_u32(&mut body, 64, 0);
    body[68] = short_name_bytes.len() as u8;
    body[FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_OFFSET
        ..FILE_ID_BOTH_DIRECTORY_INFORMATION_SHORT_NAME_OFFSET + short_name_bytes.len()]
        .copy_from_slice(&short_name_bytes);
    put_u64(
        &mut body,
        FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_ID_OFFSET,
        file_id,
    );
    body[FILE_ID_BOTH_DIRECTORY_INFORMATION_FILE_NAME_OFFSET..].copy_from_slice(&file_name_bytes);
    body
}

fn with_next_offset(mut entry: Vec<u8>, next_offset: u32) -> Vec<u8> {
    put_u32(&mut entry, 0, next_offset);
    entry
}
