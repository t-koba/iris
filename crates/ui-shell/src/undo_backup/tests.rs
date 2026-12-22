use super::*;
use std::future::Future;
use tokio::sync::oneshot;

async fn read_all(mut reader: SnapshotReader) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await?;
    Ok(out)
}

#[tokio::test]
async fn streams_multiple_chunks_and_empty_payloads() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let payload: Vec<_> = (0..=250u8).cycle().take(CHUNK * 2 + 15).collect();
    // Chain uneven input segments and read back in small pieces across frame boundaries.
    let (first, rest) = payload.split_at(CHUNK - 7);
    let combined: Vec<u8> = first.iter().chain(rest.iter()).copied().collect();
    let lease = store.capture(&combined[..]).await.unwrap();
    assert_eq!(lease.len(), (CHUNK * 2 + 15) as u64);
    let mut reader = lease.reader().await.unwrap();
    for expected in payload.chunks(333) {
        let mut out = vec![0u8; expected.len()];
        reader.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, expected);
    }
    let mut eof = [0u8; 1];
    assert_eq!(reader.read(&mut eof).await.unwrap(), 0);
    let empty = store.capture(tokio::io::empty()).await.unwrap();
    // Empty payload through the async API.
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    let mut empty_reader = empty.reader().await.unwrap();
    assert_eq!(empty_reader.read(&mut eof).await.unwrap(), 0);
    // Empty replay through the transfer handle carries zero length.
    let handle = empty.read_handle().await.unwrap();
    assert_eq!(handle.content_length, Some(0));
    assert!(handle.content_range.is_none());
}

// `std::io::empty` is sync; provide an async empty for capture tests.
struct EmptyAsync;
impl AsyncRead for EmptyAsync {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn async_empty_capture_has_zero_length() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let lease = store.capture(EmptyAsync).await.unwrap();
    assert_eq!(lease.len(), 0);
}

#[tokio::test]
async fn canceling_capture_unlinks_partial_ciphertext() {
    struct StallAfterChunk {
        sent: bool,
        started: Option<oneshot::Sender<()>>,
        release: oneshot::Receiver<()>,
    }

    impl AsyncRead for StallAfterChunk {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.sent {
                let bytes = vec![0x5a; buffer.remaining()];
                buffer.put_slice(&bytes);
                self.sent = true;
                return Poll::Ready(Ok(()));
            }
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }
            match Pin::new(&mut self.release).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(_) => Poll::Ready(Ok(())),
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let dir = store.0.dir.clone();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let capture_store = store.clone();
    let task = tokio::spawn(async move {
        capture_store
            .capture(StallAfterChunk {
                sent: false,
                started: Some(started_tx),
                release: release_rx,
            })
            .await
    });
    started_rx.await.unwrap();
    assert_eq!(
        fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".snap-"))
            .count(),
        1,
        "the capture should have written an encrypted frame before stalling"
    );

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".snap-"))
            .count(),
        0,
        "canceling a capture must not leave a ciphertext file behind"
    );
    drop(release_tx);
}

#[tokio::test]
async fn same_plaintext_is_stored_as_distinct_ciphertext() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let marker = b"synthetic overwrite payload, not for disk";
    let payload = marker.repeat(100);
    let first = store.capture(&payload[..]).await.unwrap();
    let second = store.capture(&payload[..]).await.unwrap();
    assert_eq!(first.len(), payload.len() as u64);
    assert_eq!(second.len(), payload.len() as u64);
    let a = fs::read(&first.0.path).unwrap();
    let b = fs::read(&second.0.path).unwrap();
    assert!(!a.windows(marker.len()).any(|window| window == marker));
    assert!(!b.windows(marker.len()).any(|window| window == marker));
    assert_ne!(a, b);
    // Replay through the transfer handle preserves bytes and length.
    let handle = first.read_handle().await.unwrap();
    assert_eq!(handle.content_length, Some(payload.len() as u64));
    assert!(handle.content_range.is_none());
    let mut stream = handle.stream;
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, payload);
}

#[tokio::test]
async fn rejects_tampered_truncated_reordered_and_extended_streams() {
    use tokio::io::AsyncReadExt as _;
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let source: Vec<u8> = std::iter::repeat_n(7u8, 2 * CHUNK).collect();
    let lease = store.capture(&source[..]).await.unwrap();
    assert_eq!(lease.len(), (2 * CHUNK) as u64);
    let raw = fs::read(&lease.0.path).unwrap();
    let mut flipped = raw.clone();
    flipped[4] ^= 1;
    let mut bad_header = raw.clone();
    bad_header[0] = 1; // CHUNK + 1, must be rejected before reading its body.
    let mut extended = raw.clone();
    extended.push(0);
    let frame = 4 + CHUNK + TAG;
    let reordered = [&raw[frame..2 * frame], &raw[..frame], &raw[2 * frame..]].concat();
    for (bytes, kind) in [
        (&flipped[..], io::ErrorKind::InvalidData),
        (&bad_header[..], io::ErrorKind::InvalidData),
        (&reordered[..], io::ErrorKind::InvalidData),
        (&raw[..raw.len() - 1], io::ErrorKind::UnexpectedEof),
        (&raw[..2 * frame], io::ErrorKind::UnexpectedEof),
        (&extended[..], io::ErrorKind::InvalidData),
    ] {
        fs::write(&lease.0.path, bytes).unwrap();
        let mut reader = lease.reader().await.unwrap();
        let mut sink = tokio::io::sink();
        assert_eq!(
            tokio::io::copy(&mut reader, &mut sink)
                .await
                .unwrap_err()
                .kind(),
            kind
        );
        let mut probe = [0u8; 1];
        assert_eq!(
            reader.read(&mut probe).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[tokio::test]
async fn last_lease_unlinks_ciphertext_and_reader_pins_lease() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let lease = store.capture(&b"data"[..]).await.unwrap();
    assert_eq!(lease.len(), 4);
    let path = lease.0.path.to_path_buf();
    let copy = lease.clone();
    drop(lease);
    assert!(path.is_file());
    let mut reader = copy.reader().await.unwrap();
    drop(copy);
    assert!(path.is_file());
    assert_eq!(
        tokio::io::copy(&mut reader, &mut tokio::io::sink())
            .await
            .unwrap(),
        4
    );
    drop(reader);
    assert!(!path.exists());
    let dir = store.0.dir.clone();
    drop(store);
    assert!(!dir.exists());
}

#[tokio::test]
async fn explicit_shutdown_removes_directory_and_invalidates_leases() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let lease = store.capture(&b"data"[..]).await.unwrap();
    let reader = lease.reader().await.unwrap();
    assert_eq!(
        store.shutdown().await.unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(reader);
    store.shutdown().await.unwrap();
    assert!(!store.0.dir.exists());
    assert!(lease.reader().await.is_err());
    assert!(store.capture(&b"data"[..]).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn unix_storage_permissions_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let lease = store.capture(&b"data"[..]).await.unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(store.0.dir.parent().unwrap()), 0o700);
    assert_eq!(mode(&store.0.dir), 0o700);
    assert_eq!(mode(&lease.0.path), 0o600);
}

struct GateReader {
    entered: Option<oneshot::Sender<()>>,
    release: oneshot::Receiver<()>,
    payload: Vec<u8>,
    pos: usize,
    released: bool,
}

impl AsyncRead for GateReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.released {
            match Pin::new(&mut this.release).poll(cx) {
                Poll::Pending => {
                    if let Some(tx) = this.entered.take() {
                        let _ = tx.send(());
                    }
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => this.released = true,
                Poll::Ready(Err(_)) => this.released = true,
            }
        }
        if this.pos >= this.payload.len() {
            return Poll::Ready(Ok(()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let n = buf.remaining().min(this.payload.len() - this.pos);
        buf.put_slice(&this.payload[this.pos..this.pos + n]);
        this.pos += n;
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn shutdown_returns_would_block_while_capture_in_flight_and_concurrent_captures_proceed() {
    let temp = tempfile::tempdir().unwrap();
    let store = SnapshotStore::new_in(temp.path()).unwrap();
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let gate = GateReader {
        entered: Some(entered_tx),
        release: release_rx,
        payload: b"hello race".to_vec(),
        pos: 0,
        released: false,
    };
    let gated_store = store.clone();
    let gated = tokio::spawn(async move { gated_store.capture(gate).await });
    // The gated capture signals once it is inside its first read, which happens
    // only after it holds the operation read guard.
    entered_rx.await.unwrap();
    // A second capture shares the read guard and must still proceed.
    let concurrent = store.capture(&b"concurrent"[..]).await.unwrap();
    assert_eq!(concurrent.len(), 10);
    assert_eq!(
        read_all(concurrent.reader().await.unwrap()).await.unwrap(),
        b"concurrent"
    );
    // Shutdown must not race the in-flight capture: it reports WouldBlock.
    assert_eq!(
        store.shutdown().await.unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    // Releasing the gate lets the first capture finish with its exact length.
    release_tx.send(()).unwrap();
    let first = gated.await.unwrap().unwrap();
    assert_eq!(first.len(), 10);
    assert_eq!(
        read_all(first.reader().await.unwrap()).await.unwrap(),
        b"hello race"
    );
    let handle = first.read_handle().await.unwrap();
    assert_eq!(handle.content_length, Some(10));
    let mut stream = handle.stream;
    let mut out = Vec::new();
    use tokio::io::AsyncReadExt as _;
    stream.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, b"hello race");
    // Once captures and replays drain, shutdown succeeds and the session closes.
    drop(stream);
    drop(first);
    drop(concurrent);
    store.shutdown().await.unwrap();
    assert!(store.capture(&b"late"[..]).await.is_err());
}

#[tokio::test]
async fn startup_reaps_crashed_sessions_but_leaves_live_and_unrelated_paths() {
    const CRASH_FIXTURE: &str = "IRIS_UNDO_BACKUP_TEST_CRASH_BASE";
    if let Some(base) = std::env::var_os(CRASH_FIXTURE) {
        let store = SnapshotStore::new_in(Path::new(&base)).unwrap();
        let payload: Vec<u8> = b"crash fixture".to_vec();
        let _lease = store.capture(&payload[..]).await.unwrap();
        std::process::exit(0); // Simulate process loss without any destructors.
    }

    let temp = tempfile::tempdir().unwrap();
    let live = SnapshotStore::new_in(temp.path()).unwrap();
    let live_payload: Vec<u8> = b"keep".to_vec();
    let live_lease = live.capture(&live_payload[..]).await.unwrap();
    let root = live.0.dir.parent().unwrap().to_owned();
    let interrupted = root.join(format!("{PREFIX}{}", "0".repeat(NAME_SUFFIX)));
    fs::create_dir(&interrupted).unwrap(); // No owner file yet.
    let unrelated = root.join(format!("{PREFIX}notes"));
    fs::create_dir(&unrelated).unwrap();
    let external = temp
        .path()
        .join(format!("{PREFIX}{}", "1".repeat(NAME_SUFFIX)));
    fs::create_dir(&external).unwrap();
    #[cfg(unix)]
    let link = {
        let link = root.join(external.file_name().unwrap());
        std::os::unix::fs::symlink(&external, &link).unwrap();
        link
    };
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "undo_backup::tests::startup_reaps_crashed_sessions_but_leaves_live_and_unrelated_paths"])
        .env(CRASH_FIXTURE, temp.path())
        .output()
        .unwrap();
    assert!(child.status.success());
    assert!(!interrupted.exists());
    let stale = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| *path != live.0.dir && *path != unrelated && path.join(OWNER).is_file())
        .unwrap();
    assert!(stale.is_dir());
    let _next = SnapshotStore::new_in(temp.path()).unwrap();
    assert!(!stale.exists());
    assert_eq!(
        read_all(live_lease.reader().await.unwrap()).await.unwrap(),
        b"keep"
    );
    assert!(unrelated.is_dir());
    assert!(external.is_dir());
    #[cfg(unix)]
    assert!(link.is_symlink());
}
