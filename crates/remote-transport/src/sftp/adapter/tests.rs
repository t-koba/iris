use std::time::UNIX_EPOCH;

use tokio::io::AsyncReadExt;

use super::*;
use crate::sftp::tests::read_client::{
    connect, Request, Wire, CONTENT, MTIME, REPLACEMENT_NAME, UTF8_NAME,
};
use crate::SshAuthKind;

fn new_adapter(root: &str) -> Result<SftpAdapter, BackendError> {
    SftpAdapter::new(
        BackendId("memory".into()),
        SftpConnectionOptions {
            host: "memory.invalid".into(),
            port: 22,
            username: String::new(),
            auth: SshAuthKind::Agent,
            identity_file: String::new(),
            password: String::new(),
        },
        root,
    )
}

async fn adapter(pause: Option<Request>) -> (SftpAdapter, ObjectRef, Wire) {
    let (client, wire) = connect(pause).await;
    let adapter = new_adapter("/alias").unwrap();
    assert!(adapter.root_ref().is_err());
    let session = adapter.connect_with(async { Ok(client) }).await.unwrap();
    let root = adapter.root_ref().unwrap();
    assert_eq!(session.backend_id, root.key.backend_id);
    assert_eq!(session.display_name, "SFTP: memory.invalid:22/root");
    (adapter, root, wire)
}

async fn new_page(adapter: &SftpAdapter, root: &ObjectRef, wire: &mut Wire) -> ListPage {
    let page = adapter.list_names(root, None).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir);
    assert_eq!(wire.next().await, Request::ReadDir); // dot-only reply
    assert_eq!(wire.next().await, Request::ReadDir);
    page
}

#[tokio::test]
async fn canonical_root_required_to_be_a_directory() {
    assert!(new_adapter("relative").is_err());
    assert!(new_adapter("/contains\0nul").is_err());
    let (client, _wire) = connect(None).await;
    let adapter = new_adapter("/root/a").unwrap();
    assert!(adapter.connect_with(async { Ok(client) }).await.is_err());
    assert!(adapter.root_ref().is_err());
}

#[tokio::test]
async fn paged_listing_round_trips_names_and_refs_to_stat_and_read() {
    let (adapter, root, mut wire) = adapter(None).await;
    assert_eq!(
        adapter.connect().await.unwrap().backend_id,
        root.key.backend_id
    );
    assert_eq!(root.key.stable_id.0, "/root");
    assert_eq!(root.display_path, "");
    assert!(root.parent_stable_id.is_none());
    let root_meta = adapter.stat(&root).await.unwrap();
    assert!(root_meta.is_dir);
    assert_eq!(root_meta.size, None);

    let first = new_page(&adapter, &root, &mut wire).await;
    let entries: Vec<_> = first.entries.iter().map(ListedEntry::name).collect();
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["a", "link", ".hidden", "folder"]
    );
    assert!(!entries[0].is_dir && !entries[0].is_symlink);
    assert!(!entries[1].is_dir && entries[1].is_symlink);
    assert!(entries[3].is_dir && !entries[3].is_symlink);
    let token = first.next_cursor.unwrap();
    assert!(adapter
        .list_names(&entries[3].object_ref, Some(token.clone()))
        .await
        .is_err());
    let second = adapter
        .list_names(&root, Some(token.clone()))
        .await
        .unwrap();
    assert_eq!(wire.next().await, Request::ReadDir);
    assert!(adapter.list_names(&root, Some(token)).await.is_err());
    let [entry] = second.entries.as_slice() else {
        panic!("expected one entry")
    };
    let file = &entry.name().object_ref;
    assert_eq!(entry.name().name, UTF8_NAME);
    assert_eq!(file.display_path, UTF8_NAME);
    assert_eq!(file.parent_stable_id.as_ref(), Some(&root.key.stable_id));
    assert_eq!(
        file.key,
        adapter
            .object_ref_for_child(&root, UTF8_NAME)
            .unwrap()
            .unwrap()
            .key
    );
    assert_eq!(
        file.key,
        adapter
            .object_ref_for_relative_path(UTF8_NAME)
            .unwrap()
            .unwrap()
            .key
    );
    assert_eq!(file.key.stable_id.0, format!("/root/{UTF8_NAME}"));

    let end = adapter.list_names(&root, second.next_cursor).await.unwrap();
    assert!(end.entries.is_empty() && end.next_cursor.is_none());
    assert_eq!(wire.next().await, Request::ReadDir);
    wire.closed(1).await;
    let attrs = adapter.get_metadata(file, MetadataLevel::L3).await.unwrap();
    assert_eq!(attrs.level, MetadataLevel::L1);
    assert!(!attrs.is_dir);
    assert_eq!(attrs.size, Some(CONTENT.len() as u64));
    assert_eq!(
        attrs.mtime,
        Some(UNIX_EPOCH + Duration::from_secs(u64::from(MTIME)))
    );
    assert_eq!(attrs.ctime, None);
    assert_eq!(attrs.etag, None);
    let omitted = adapter
        .object_ref_for_child(&root, "omitted")
        .unwrap()
        .unwrap();
    let attrs = adapter.stat(&omitted).await.unwrap();
    assert_eq!((attrs.size, attrs.mtime), (None, None));
    let missing = adapter
        .object_ref_for_child(&root, "missing")
        .unwrap()
        .unwrap();
    assert!(matches!(
        adapter.stat(&missing).await,
        Err(BackendError::NotFound { .. })
    ));

    let mut stream = adapter.read(file, None).await.unwrap();
    assert_eq!(stream.content_length, Some(CONTENT.len() as u64));
    assert!(stream.content_range.is_none());
    assert!(wire.requests.try_recv().is_err()); // OPEN must not pull any file bytes.
    let mut bytes = Vec::new();
    stream.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, CONTENT);
}

#[tokio::test]
async fn ranges_are_streamed_at_the_requested_offset_and_stop_at_eof() {
    let (adapter, root, mut wire) = adapter(None).await;
    let file = adapter.object_ref_for_relative_path("a").unwrap().unwrap();
    assert!(adapter.read(&root, None).await.is_err());
    assert!(adapter.capabilities().can_range_read);
    for (index, (offset, length, expected)) in [
        (2, Some(4), &CONTENT[2..6]),
        (7, None, &CONTENT[7..]),
        (8, Some(10), &CONTENT[8..]),
        (11, Some(10), &CONTENT[10..]),
        (1, Some(0), &CONTENT[..0]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut handle = adapter
            .read(&file, Some(ByteRange { offset, length }))
            .await
            .unwrap();
        assert_eq!(handle.content_length, Some(expected.len() as u64));
        let range = handle.content_range.unwrap();
        assert_eq!((range.offset, range.length), (offset, length));
        let mut bytes = Vec::new();
        handle.stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, expected);
        if index == 0 {
            assert_eq!(wire.next().await, Request::Read(2, 4));
            assert_eq!(wire.next().await, Request::Read(5, 1));
        } else if length != Some(0) {
            assert!(matches!(wire.next().await, Request::Read(start, _) if start == offset));
            if !expected.is_empty() {
                assert!(matches!(wire.next().await, Request::Read(10, _)));
            }
        }
        wire.closed(index + 1).await;
    }

    let omitted = adapter
        .object_ref_for_relative_path("omitted")
        .unwrap()
        .unwrap();
    let mut handle = adapter
        .read(
            &omitted,
            Some(ByteRange {
                offset: 2,
                length: Some(4),
            }),
        )
        .await
        .unwrap();
    assert_eq!(handle.content_length, Some(4));
    let mut bytes = Vec::new();
    handle.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"2345");
    assert_eq!(wire.next().await, Request::Read(2, 4));
    assert_eq!(wire.next().await, Request::Read(5, 1));
    wire.closed(6).await;
}

#[tokio::test]
async fn invalid_refs_and_server_names_fail_before_they_can_escape() {
    let (adapter, root, mut wire) = adapter(None).await;
    let mut foreign = root.clone();
    foreign.key.backend_id = BackendId("different".into());
    for forged in std::iter::once(foreign).chain(
        [
            "/",
            "/rooted",
            "/root/../outside",
            "root/a",
            "/root//a",
            "/root/\0x",
        ]
        .into_iter()
        .map(|path| {
            let mut forged = root.clone();
            forged.key.stable_id = StableId(path.into());
            forged
        }),
    ) {
        let Err(BackendError::Internal(error)) = adapter.stat(&forged).await else {
            panic!("forged reference reached STAT")
        };
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(adapter.read(&forged, None).await.is_err());
        assert!(adapter.list_names(&forged, None).await.is_err());
        assert!(adapter.object_ref_for_child(&forged, "a").is_err());
    }
    let mut lossy = root.clone();
    lossy.local_path_is_lossy = true;
    assert!(matches!(
        adapter.stat(&lossy).await,
        Err(BackendError::Unsupported { .. })
    ));
    for segment in ["", ".", "..", "/a", "a/b", "a\0b"] {
        assert!(adapter.object_ref_for_child(&root, segment).is_err());
    }
    assert!(adapter.object_ref_for_relative_path("foo/../a").is_err());
    assert!(wire.requests.try_recv().is_err());
    let bad_listing = adapter
        .object_ref_for_relative_path("folder")
        .unwrap()
        .unwrap();
    assert!(adapter.list_names(&bad_listing, None).await.is_err());
    assert_eq!(wire.next().await, Request::OpenDir);
    assert_eq!(wire.next().await, Request::ReadDir);
    wire.closed(1).await;
}

#[tokio::test]
async fn idle_cursors_expire_evict_lru_and_close_on_drop() {
    let (adapter, root, mut wire) = adapter(None).await;
    let path = &root.key.stable_id.0;
    let dir = adapter
        .connected()
        .unwrap()
        .client
        .open_dir(path)
        .await
        .unwrap();
    assert_eq!(wire.next().await, Request::OpenDir);
    let expired = adapter.cursors.insert(path, dir, Instant::now());
    wire.closed(1).await; // No other adapter call is needed to expire the cursor.
    assert!(adapter.list_names(&root, Some(expired)).await.is_err());

    let mut tokens = VecDeque::new();
    for _ in 0..MAX_IDLE_CURSORS {
        tokens.push_back(
            new_page(&adapter, &root, &mut wire)
                .await
                .next_cursor
                .unwrap(),
        );
    }
    // Refresh the oldest cursor, making the second cursor the least recently used.
    let refreshed = adapter.list_names(&root, tokens.pop_front()).await.unwrap();
    assert!(refreshed.next_cursor.is_some());
    assert_eq!(wire.next().await, Request::ReadDir);
    new_page(&adapter, &root, &mut wire).await;
    wire.closed(3).await;
    assert!(adapter.list_names(&root, tokens.pop_front()).await.is_err());
    drop(adapter);
    let mut handles = std::collections::HashSet::new();
    for _ in 0..MAX_IDLE_CURSORS {
        let Request::Close(handle) = wire.next().await else {
            panic!("expected CLOSE")
        };
        assert!(handles.insert(handle));
    }
}

#[tokio::test]
async fn canceled_listing_closes_unreturned_handle() {
    let (adapter, root, mut wire) = adapter(Some(Request::ReadDir)).await;
    let mut listing = adapter.list_names(&root, None);
    for expected in [Request::OpenDir, Request::ReadDir] {
        tokio::select! {
            _ = &mut listing => panic!("listing replied while paused"),
            request = wire.next() => assert_eq!(request, expected),
        }
    }
    drop(listing);
    wire.resume.notify_one();
    wire.closed(1).await;
    assert!(adapter.cursors.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mutations_and_revision_reads_fail_closed() {
    let (adapter, root, mut wire) = adapter(None).await;
    let caps = adapter.capabilities();
    assert!(!caps.can_rename && !caps.can_server_side_copy && !caps.can_range_write);
    assert!(!caps.can_etag && !caps.can_verify_by_checksum && !caps.can_pin_move_source);
    assert!(!caps.can_trash && !caps.can_permanently_delete && !caps.can_conditional_trash);
    assert!(matches!(
        adapter
            .write_from_reader(
                &root,
                Box::pin(tokio::io::empty()),
                None,
                ConflictResolution::Fail
            )
            .await,
        Err(BackendError::Unsupported {
            operation: "write_from_reader"
        })
    ));
    assert!(matches!(
        adapter
            .copy(
                &root,
                &root,
                CopyOptions {
                    on_conflict: ConflictResolution::Fail
                }
            )
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        adapter
            .move_object(
                &root,
                &root,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail
                }
            )
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        adapter.delete(&root, DeleteMode::Trash).await,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        adapter.pin_move_source(&root).await,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(matches!(
        adapter.read_with_etag(&root, "\"tag\"").await,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(wire.requests.try_recv().is_err());
}

#[tokio::test]
async fn replacement_character_entries_are_inaccessible_and_fail_closed() {
    let (adapter, root, mut wire) = adapter(None).await;
    assert!(!UTF8_NAME.contains('\u{FFFD}'));
    assert!(REPLACEMENT_NAME.contains('\u{FFFD}'));

    let mixed = adapter
        .object_ref_for_relative_path("mixed")
        .unwrap()
        .unwrap();
    assert_eq!(mixed.key.stable_id.0, "/root/mixed");
    let page = adapter.list_names(&mixed, None).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir);
    assert_eq!(wire.next().await, Request::ReadDir);
    assert_eq!(page.entries.len(), 2);
    let valid = page.entries[0].name();
    let replacement = page.entries[1].name();
    assert_eq!(valid.name, "ok");
    assert!(!valid.is_inaccessible);
    assert!(!valid.object_ref.local_path_is_lossy);
    assert_eq!(replacement.name, REPLACEMENT_NAME);
    assert!(replacement.is_inaccessible);
    assert!(!replacement.object_ref.local_path_is_lossy);

    for result in [
        adapter.stat(&replacement.object_ref).await.map(|_| ()),
        adapter
            .read(&replacement.object_ref, None)
            .await
            .map(|_| ()),
        adapter
            .list_names(&replacement.object_ref, None)
            .await
            .map(|_| ()),
        adapter
            .get_metadata(&replacement.object_ref, MetadataLevel::L1)
            .await
            .map(|_| ()),
        adapter
            .get_stable_id(&replacement.object_ref)
            .await
            .map(|_| ()),
    ] {
        let Err(BackendError::Internal(error)) = result else {
            panic!("replacement path reached the server");
        };
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(adapter
        .object_ref_for_child(&replacement.object_ref, "a")
        .is_err());
    assert!(adapter
        .object_ref_for_child(&root, REPLACEMENT_NAME)
        .is_err());
    assert!(adapter
        .object_ref_for_relative_path(&format!("mixed/{REPLACEMENT_NAME}"))
        .is_err());
    assert!(adapter
        .object_ref_for_relative_path(REPLACEMENT_NAME)
        .is_err());
    assert!(wire.requests.try_recv().is_err());

    let mut forged = root.clone();
    forged.key.stable_id = StableId(format!("/root/mixed/{REPLACEMENT_NAME}"));
    let Err(BackendError::Internal(error)) = adapter.stat(&forged).await else {
        panic!("forged replacement path reached STAT");
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(wire.requests.try_recv().is_err());

    let attrs = adapter.stat(&valid.object_ref).await.unwrap();
    assert!(!attrs.is_dir);
    let end = adapter.list_names(&mixed, page.next_cursor).await.unwrap();
    assert!(end.entries.is_empty() && end.next_cursor.is_none());
    assert_eq!(wire.next().await, Request::ReadDir);
    wire.closed(1).await;
}

#[tokio::test]
async fn replacement_character_root_is_rejected() {
    assert!(new_adapter("/\u{FFFD}").is_err());
    assert!(new_adapter("/root/\u{FFFD}bad").is_err());
    assert!(new_adapter(&format!("/root/{REPLACEMENT_NAME}")).is_err());

    let (client, _wire) = connect(None).await;
    let adapter = new_adapter("/alias-replacement").unwrap();
    let Err(BackendError::Internal(error)) = adapter.connect_with(async { Ok(client) }).await
    else {
        panic!("replacement root was accepted");
    };
    assert!(error.to_string().contains("U+FFFD"));
    assert!(adapter.root_ref().is_err());
}
