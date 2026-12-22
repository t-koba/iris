use super::*;

pub(super) async fn handle_move_file<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_move_directory_reparse<T>(transport: &mut DirectTcpTransport<T>)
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

pub(super) async fn handle_move<T>(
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

pub(super) async fn handle_disposition<T>(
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

pub(super) async fn handle_copy_file<T>(transport: &mut DirectTcpTransport<T>)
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
