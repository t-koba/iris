use super::*;

pub(super) async fn handle_read_file<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_streamed_write_open<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_write_file<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_mkdir<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_stat_found<T>(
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

pub(super) async fn handle_stat_missing<T>(transport: &mut DirectTcpTransport<T>, path: &str)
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
