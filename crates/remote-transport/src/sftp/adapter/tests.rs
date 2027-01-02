use std::time::UNIX_EPOCH;

use tokio::io::AsyncReadExt;

use super::*;
use crate::sftp::tests::read_client::{
    connect, opaque, Request, Wire, CONTENT, MTIME, REPLACEMENT_NAME, UTF8_NAME,
};
use crate::SshAuthKind;

fn new_adapter(root: &str) -> Result<SftpAdapter, BackendError> {
    SftpAdapter::new(
        BackendId("memory".into()),
        SftpConnectionOptions {
            setup_timeout: SftpConnectionOptions::DEFAULT_SETUP_TIMEOUT,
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
    let (client, mut wire) = connect(pause).await;
    let adapter = new_adapter("/alias").unwrap();
    assert!(adapter.root_ref().is_err());
    let session = adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    wire.closed(1).await;
    let root = adapter.root_ref().unwrap();
    assert_eq!(session.backend_id, root.key.backend_id);
    assert_eq!(session.display_name, "SFTP: memory.invalid:22/root");
    (adapter, root, wire)
}

async fn new_page(adapter: &SftpAdapter, root: &ObjectRef, wire: &mut Wire) -> ListPage {
    let page = adapter.list_names(root, None).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    assert_eq!(wire.next().await, Request::ReadDir); // dot-only reply
    assert_eq!(wire.next().await, Request::ReadDir);
    page
}

#[tokio::test]
async fn canonical_root_required_to_be_a_directory() {
    assert!(new_adapter("relative").is_err());
    assert!(new_adapter("/contains\0nul").is_err());
    for (path, permission_denied, opened) in [
        ("/root/a", false, false),
        ("/root/sparse/denied", true, false),
        ("/root/sparse/bad-close", false, true),
    ] {
        let (client, mut wire) = connect(None).await;
        let adapter = new_adapter(path).unwrap();
        let error = adapter
            .connect_with(async { Ok(client) })
            .await
            .unwrap_err();
        if permission_denied {
            assert!(matches!(error, BackendError::PermissionDenied { .. }));
        } else {
            assert!(matches!(error, BackendError::Internal(_)));
        }
        assert!(adapter.root_ref().is_err());
        assert_eq!(wire.next().await, Request::OpenDir(path.into()));
        if opened {
            wire.closed(1).await;
        }
        assert!(wire.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn first_listing_page_returns_before_probing_the_rest_of_a_large_unknown_page() {
    let (client, mut wire) = connect(None).await;
    let adapter = new_adapter("/root/many-unknown").unwrap();
    adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/many-unknown".into())
    );
    wire.closed(1).await;

    let root = adapter.root_ref().unwrap();
    let first = adapter.list_names(&root, None).await.unwrap();
    assert_eq!(first.entries.len(), 100);
    let first_lstats = drain_lstats(&mut wire);
    assert_eq!(first_lstats, 100);
    let cursor = first.next_cursor.expect("the directory has more entries");

    let rest = adapter.list_names(&root, Some(cursor)).await.unwrap();
    assert_eq!(rest.entries.len(), 156);
    let rest_lstats = drain_lstats(&mut wire);
    assert_eq!(rest_lstats, 156);
    let end = adapter
        .list_names(
            &root,
            Some(rest.next_cursor.expect("EOF is returned separately")),
        )
        .await
        .unwrap();
    assert!(end.entries.is_empty());
    assert!(end.next_cursor.is_none());
}

fn drain_lstats(wire: &mut Wire) -> usize {
    let mut count = 0;
    while let Ok(request) = wire.requests.try_recv() {
        if matches!(request, Request::Lstat(_)) {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn omitted_modes_are_probed_without_assuming_file_type() {
    let (client, mut wire) = connect(None).await;
    let adapter = new_adapter("/root/sparse").unwrap();
    assert!(client
        .stat("/root/sparse")
        .await
        .unwrap()
        .permissions
        .is_none());
    adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root/sparse".into()));
    wire.closed(1).await;
    let root = adapter.root_ref().unwrap();
    let metadata = adapter.stat(&root).await.unwrap();
    assert!(metadata.is_dir);
    assert!(!metadata.is_type_known, "OPENDIR cannot rule out a symlink");
    assert_eq!((metadata.size, metadata.mtime), (None, None));
    assert_eq!(wire.next().await, Request::OpenDir("/root/sparse".into()));
    wire.closed(2).await;

    let page = adapter.list_names(&root, None).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root/sparse".into()));
    assert_eq!(wire.next().await, Request::ReadDir);
    let expected = [
        ("omitted-dir", true, false, true, false),
        ("a", false, false, true, false),
        ("omitted-file", false, false, true, false),
        ("omitted-link", false, true, true, false),
        // OPENDIR proves navigability, not that the path is not a symlink.
        ("probed-link-dir", true, false, false, false),
        ("ambiguous", false, false, false, false),
        ("denied", false, false, false, false),
        ("gone", false, false, false, false),
    ];
    assert_eq!(page.entries.len(), expected.len());
    for (entry, expected) in page.entries.iter().map(ListedEntry::name).zip(expected) {
        let name = entry.name.as_str();
        assert_eq!(
            (
                name,
                entry.is_dir,
                entry.is_symlink,
                entry.is_type_known,
                entry.is_inaccessible,
            ),
            expected
        );
    }
    for name in ["ambiguous", "denied"] {
        let entry = page
            .entries
            .iter()
            .find(|entry| entry.name().name == name)
            .unwrap();
        let ListedEntry::WithMeta(entry) = entry else {
            panic!("unknown type should preserve available READDIR metadata")
        };
        assert_eq!(entry.size, Some(CONTENT.len() as u64));
        assert_eq!(
            entry.mtime,
            Some(UNIX_EPOCH + Duration::from_secs(u64::from(MTIME)))
        );
    }
    // Check the wire operations independent of reply order. Known types need
    // no probes, and only the successful OPENDIR creates a handle to close.
    let mut expected = vec![
        Request::Lstat("/root/sparse/omitted-dir".into()),
        Request::Lstat("/root/sparse/omitted-file".into()),
        Request::Lstat("/root/sparse/omitted-link".into()),
        Request::Lstat("/root/sparse/probed-link-dir".into()),
        Request::OpenDir("/root/sparse/probed-link-dir".into()),
        Request::Close(opaque(4)),
        Request::Lstat("/root/sparse/ambiguous".into()),
        Request::Lstat("/root/sparse/denied".into()),
        Request::Lstat("/root/sparse/gone".into()),
        Request::OpenDir("/root/sparse/ambiguous".into()),
    ];
    while !expected.is_empty() {
        let request = wire.next().await;
        let index = expected
            .iter()
            .position(|r| r == &request)
            .unwrap_or_else(|| panic!("unexpected probe: {request:?}"));
        expected.swap_remove(index);
    }
    let end = adapter.list_names(&root, page.next_cursor).await.unwrap();
    assert!(end.entries.is_empty() && end.next_cursor.is_none());
    assert_eq!(wire.next().await, Request::ReadDir);
    wire.closed(3).await;

    for name in ["ambiguous", "denied"] {
        let entry = adapter.object_ref_for_child(&root, name).unwrap().unwrap();
        let metadata = adapter
            .get_metadata(&entry, MetadataLevel::L1)
            .await
            .unwrap();
        assert!(!metadata.is_type_known);
        assert!(!metadata.is_dir);
        if name == "ambiguous" {
            assert_eq!(metadata.size, Some(CONTENT.len() as u64));
            assert_eq!(
                metadata.mtime,
                Some(UNIX_EPOCH + Duration::from_secs(u64::from(MTIME)))
            );
        }
        assert_eq!(wire.next().await, Request::OpenDir(entry.key.stable_id.0));
    }

    // An unknown type remains explicitly previewable through a bounded read-only
    // range; it is not promoted to a regular file or blocked as inaccessible.
    let unknown = adapter
        .object_ref_for_child(&root, "ambiguous")
        .unwrap()
        .unwrap();
    let mut preview = adapter
        .read(
            &unknown,
            Some(ByteRange {
                offset: 2,
                length: Some(4),
            }),
        )
        .await
        .unwrap();
    assert_eq!(preview.content_length, Some(4));
    let mut bytes = Vec::new();
    preview.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"2345");
    assert_eq!(wire.next().await, Request::Read(2, 4));
    assert_eq!(wire.next().await, Request::Read(5, 1));
    wire.closed(5).await;
    assert!(wire.requests.try_recv().is_err());
}

#[tokio::test]
async fn listing_propagates_network_and_protocol_failures() {
    // LSTAT connection loss must abort the page as Network, not hide the entry
    // as inaccessible.
    let (client, mut wire) = connect(None).await;
    let adapter = new_adapter("/root/offline").unwrap();
    adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root/offline".into()));
    wire.closed(1).await;
    let root = adapter.root_ref().unwrap();
    let error = adapter.list_names(&root, None).await.unwrap_err();
    assert!(
        matches!(error, BackendError::Network(_)),
        "LSTAT ConnectionLost should propagate as Network, got {error:?}"
    );
    assert_eq!(wire.next().await, Request::OpenDir("/root/offline".into()));
    assert_eq!(wire.next().await, Request::ReadDir);
    assert_eq!(
        wire.next().await,
        Request::Lstat("/root/offline/offline".into())
    );
    // The unreturned listing cursor is dropped and its handle closed.
    wire.closed(2).await;
    assert!(wire.requests.try_recv().is_err());

    // An untyped LSTAT followed by a failed OPENDIR with connection loss must
    // also abort the page as Network.
    let (client, mut wire) = connect(None).await;
    let adapter = new_adapter("/root/offline-dir").unwrap();
    adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/offline-dir".into())
    );
    wire.closed(1).await;
    let root = adapter.root_ref().unwrap();
    let error = adapter.list_names(&root, None).await.unwrap_err();
    assert!(
        matches!(error, BackendError::Network(_)),
        "OPENDIR ConnectionLost should propagate as Network, got {error:?}"
    );
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/offline-dir".into())
    );
    assert_eq!(wire.next().await, Request::ReadDir);
    assert_eq!(
        wire.next().await,
        Request::Lstat("/root/offline-dir/probed-offline".into())
    );
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/offline-dir/probed-offline".into())
    );
    wire.closed(2).await;
    assert!(wire.requests.try_recv().is_err());

    // Protocol failures other than per-object status also propagate instead of
    // becoming inaccessible entries.
    let (client, mut wire) = connect(None).await;
    let adapter = new_adapter("/root/bad-protocol").unwrap();
    adapter.connect_with(async { Ok(client) }).await.unwrap();
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/bad-protocol".into())
    );
    wire.closed(1).await;
    let root = adapter.root_ref().unwrap();
    let error = adapter.list_names(&root, None).await.unwrap_err();
    assert!(
        matches!(error, BackendError::Internal(_)),
        "LSTAT BadMessage should propagate as Internal, got {error:?}"
    );
    assert_eq!(
        wire.next().await,
        Request::OpenDir("/root/bad-protocol".into())
    );
    assert_eq!(wire.next().await, Request::ReadDir);
    assert_eq!(
        wire.next().await,
        Request::Lstat("/root/bad-protocol/badmsg".into())
    );
    wire.closed(2).await;
    assert!(wire.requests.try_recv().is_err());
}

#[tokio::test]
async fn known_listing_types_keep_server_order_without_extra_io() {
    let (adapter, root, mut wire) = adapter(None).await;
    let page = new_page(&adapter, &root, &mut wire).await;
    assert!(wire.requests.try_recv().is_err());
    // Order is preserved: the loopback page order matches server order.
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.name().name.as_str())
            .collect::<Vec<_>>(),
        ["a", "link", ".hidden", "folder"]
    );
    assert!(page
        .entries
        .iter()
        .all(|entry| !entry.name().is_inaccessible));
    let end = adapter.list_names(&root, page.next_cursor).await.unwrap();
    assert_eq!(end.entries.len(), 1);
    // The second page needed one READDIR for the remaining name, but no
    // LSTAT/OPENDIR probes for its known type.
    assert_eq!(wire.next().await, Request::ReadDir);
    assert!(wire.requests.try_recv().is_err());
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
    wire.closed(2).await;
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
    // Holding the exhausted reader must not consume another server slot.
    assert!(std::iter::from_fn(|| wire.requests.try_recv().ok())
        .any(|request| matches!(request, Request::Close(_))));
    for name in ["shrunk", "grew"] {
        let changed = adapter.object_ref_for_relative_path(name).unwrap().unwrap();
        let mut read = adapter.read(&changed, None).await.unwrap();
        assert!(read.stream.read_to_end(&mut Vec::new()).await.is_err());
    }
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
        wire.closed(index + 2).await;
    }

    let omitted = adapter
        .object_ref_for_relative_path("omitted")
        .unwrap()
        .unwrap();
    let mut handle = adapter
        .read(
            &omitted,
            Some(ByteRange {
                offset: 8,
                length: Some(10),
            }),
        )
        .await
        .unwrap();
    assert_eq!(handle.content_length, None);
    let mut bytes = Vec::new();
    handle.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"89");
    assert_eq!(wire.next().await, Request::Read(8, 10));
    assert_eq!(wire.next().await, Request::Read(10, 8));
    wire.closed(7).await;

    let mut empty = adapter
        .read(
            &omitted,
            Some(ByteRange {
                offset: 10,
                length: Some(0),
            }),
        )
        .await
        .unwrap();
    assert_eq!(empty.content_length, Some(0));
    assert_eq!(empty.stream.read_to_end(&mut Vec::new()).await.unwrap(), 0);
    wire.closed(8).await;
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
    assert_eq!(wire.next().await, Request::OpenDir("/root/folder".into()));
    assert_eq!(wire.next().await, Request::ReadDir);
    wire.closed(2).await;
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
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    let expired = adapter.cursors.insert(path, dir, Instant::now());
    wire.closed(2).await; // No other adapter call is needed to expire the cursor.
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
    wire.closed(4).await;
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
    for expected in [Request::OpenDir("/root".into()), Request::ReadDir] {
        tokio::select! {
            _ = &mut listing => panic!("listing replied while paused"),
            request = wire.next() => assert_eq!(request, expected),
        }
    }
    drop(listing);
    wire.resume.notify_one();
    wire.closed(2).await;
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
    assert_eq!(wire.next().await, Request::OpenDir("/root/mixed".into()));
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
    wire.closed(2).await;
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
