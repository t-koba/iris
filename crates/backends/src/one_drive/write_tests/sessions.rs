use super::*;

#[tokio::test]
async fn session_uploads_aligned_sequential_fragments_and_checks_final_file() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(PENDING, PARENT, NAME);
    let total = F * 2 + 3;
    let server = graph.serve(vec![session(&host)]);
    let uploads = host.serve(vec![
        ack(&format!("{F}-")),
        ack(&format!("{}-{}", 2 * F, total - 1)),
        created(&file("new", PARENT, NAME, total)),
    ]);
    let mut data = vec![b'A'; F];
    data.extend(vec![b'B'; F]);
    data.extend(b"END");
    assert_eq!(
        write(&adapter, &dst, data, ConflictResolution::Fail)
            .await
            .unwrap()
            .stable_id,
        Some(StableId("new".into()))
    );
    let request = &server.await.unwrap()[0];
    assert_eq!(
        method_target(request),
        "POST /v1.0/me/drive/items/disk!parent:/my%20file.bin:/createUploadSession"
    );
    assert_eq!(
        json_body(request),
        value!({"item":{"@microsoft.graph.conflictBehavior":"fail", "name": NAME}})
    );
    bearer(request);
    for (i, request) in uploads.await.unwrap().iter().enumerate() {
        let start = i * F;
        let end = (start + F).min(total);
        preauthenticated(request);
        assert_eq!(method_target(request), format!("PUT {SESSION_PATH}"));
        assert_eq!(
            header_value(request, "content-range"),
            Some(format!("bytes {start}-{}/{total}", end - 1).as_str())
        );
        assert_eq!(
            header_value(request, "content-length"),
            Some((end - start).to_string().as_str())
        );
        let bytes = body(request).as_bytes();
        assert_eq!(bytes.len(), end - start);
        match i {
            0 => assert!(bytes.iter().all(|&b| b == b'A')),
            1 => assert!(bytes.iter().all(|&b| b == b'B')),
            _ => assert_eq!(bytes, b"END"),
        }
    }
    assert_eq!(tokens.calls(), 1);
}

fn assert_canceled(request: &str) {
    preauthenticated(request);
    assert_eq!(method_target(request), format!("DELETE {SESSION_PATH}"));
}

#[tokio::test]
async fn session_rejects_inconsistent_acks_and_final_metadata_then_cancels() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(PENDING, PARENT, NAME);
    let total = F + 1;
    let good_ack = ack(&format!("{F}-"));
    let mut wrong_size = file("new", PARENT, NAME, total);
    wrong_size["size"] = value!(total - 1);
    let scenarios = [
        (vec![ack("0-")], GraphError::InvalidUploadResponse),
        (
            vec![ack(&format!("{F}-{}", total + 1))],
            GraphError::InvalidUploadResponse,
        ),
        (
            vec![created(&file("new", PARENT, NAME, total))],
            GraphError::Status(StatusCode::CREATED),
        ),
        (
            vec![good_ack.clone(), good_ack.clone()],
            GraphError::Status(StatusCode::ACCEPTED),
        ),
        (
            vec![good_ack.clone(), created(&wrong_size)],
            GraphError::InvalidItem,
        ),
        (
            vec![
                good_ack.clone(),
                created(&file("new", "not-parent", NAME, total)),
            ],
            GraphError::InvalidItem,
        ),
        (
            vec![good_ack, created(&file("new", PARENT, "other name", total))],
            GraphError::InvalidItem,
        ),
    ];
    let server = graph.serve(vec![session(&host); scenarios.len()]);
    let uploads = host.serve(
        scenarios
            .iter()
            .flat_map(|(responses, _)| responses.iter().cloned().chain([no_content()]))
            .collect(),
    );
    for (_, expected) in &scenarios {
        graph_error(
            write(&adapter, &dst, vec![b'A'; total], ConflictResolution::Fail).await,
            *expected,
        );
    }
    let requests = uploads.await.unwrap();
    let mut offset = 0;
    for (responses, _) in scenarios {
        for request in &requests[offset..offset + responses.len()] {
            preauthenticated(request);
            assert_eq!(method_target(request), format!("PUT {SESSION_PATH}"));
        }
        offset += responses.len();
        assert_canceled(&requests[offset]);
        offset += 1;
    }
    assert_eq!(server.await.unwrap().len(), tokens.calls());
}

struct ReaderError(io::ErrorKind);
impl AsyncRead for ReaderError {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(
            self.0,
            "synthetic private source details",
        )))
    }
}

#[tokio::test]
async fn failed_or_canceled_source_never_sends_the_final_fragment() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let dst = child(PENDING, PARENT, NAME);
    let bytes = || Cursor::new(vec![b'A'; F]);
    let readers: [(Pin<Box<dyn AsyncRead + Send>>, GraphError); 4] = [
        (Box::pin(bytes()), GraphError::UploadLength),
        (
            Box::pin(bytes().chain(Cursor::new(b"too much"))),
            GraphError::UploadLength,
        ),
        (
            Box::pin(bytes().chain(ReaderError(io::ErrorKind::Other))),
            GraphError::UploadSource,
        ),
        (
            Box::pin(
                bytes()
                    .chain(Cursor::new(b"x"))
                    .chain(ReaderError(io::ErrorKind::Interrupted)),
            ),
            GraphError::UploadSource,
        ),
    ];
    let server = graph.serve(vec![session(&host); readers.len()]);
    let uploads = host.serve(
        (0..readers.len())
            .flat_map(|_| [ack(&format!("{F}-")), no_content()])
            .collect(),
    );
    for (reader, expected) in readers {
        let result = adapter
            .write_from_reader(&dst, reader, Some((F + 1) as u64), ConflictResolution::Fail)
            .await;
        let error = result.as_ref().unwrap_err();
        assert!(!format!("{error:?} {error}").contains("synthetic private"));
        graph_error(result, expected);
    }
    server.await.unwrap();
    for pair in uploads.await.unwrap().as_chunks::<2>().0 {
        assert_eq!(method_target(&pair[0]), format!("PUT {SESSION_PATH}"));
        assert_eq!(body(&pair[0]).len(), F);
        assert_canceled(&pair[1]);
    }
}

struct PendingReader(Option<oneshot::Sender<()>>);
impl AsyncRead for PendingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(entered) = self.0.take() {
            let _ = entered.send(());
        }
        Poll::Pending
    }
}

#[tokio::test]
async fn dropped_upload_future_cancels_an_open_session() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let server = graph.serve(vec![session(&host)]);
    let uploads = host.serve(vec![no_content()]);
    let (entered, reading) = oneshot::channel();
    let task = tokio::spawn(async move {
        adapter
            .write_from_reader(
                &child(PENDING, PARENT, NAME),
                Box::pin(PendingReader(Some(entered))),
                Some((F + 1) as u64),
                ConflictResolution::Fail,
            )
            .await
    });
    timeout(DEADLINE, reading).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_canceled(&uploads.await.unwrap()[0]);
    server.await.unwrap();
    assert_eq!(tokens.calls(), 1);
}

#[tokio::test]
async fn rejects_unsafe_session_urls_limits_json_and_never_follows_upload_redirects() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 1024);
    let dst = child(PENDING, PARENT, NAME);
    let mut replies: Vec<_> = [
        "https:/invalid.example/path?private=x",
        "http://outside.invalid/path?private=x",
        "https://synthetic-auth@invalid.example/path",
        "https://invalid.example/path#private-fragment",
        "https://invalid.example/path?invalid=%zz",
        "//invalid.example/path",
    ]
    .into_iter()
    .map(session_location)
    .collect();
    let invalid_urls = replies.len();
    replies.extend([json(&"x".repeat(1025)), session(&host), session(&host)]);
    let server = graph.serve(replies);
    let uploads = host.serve(vec![
        reply(
            "307 Temporary Redirect",
            "Location: http://127.0.0.1:1/private-redirect\r\n",
            "private body",
        ),
        no_content(),
        reply(
            "507 Insufficient Storage",
            "X-Details: private details\r\n",
            "private body",
        ),
        no_content(),
    ]);
    for _ in 0..invalid_urls {
        let result = write(&adapter, &dst, vec![b'A'; F + 1], ConflictResolution::Fail).await;
        assert!(!format!("{:?}", result.as_ref().unwrap_err()).contains("invalid.example"));
        graph_error(result, GraphError::InvalidUploadLocation);
    }
    graph_error(
        write(&adapter, &dst, vec![b'A'; F + 1], ConflictResolution::Fail).await,
        GraphError::JsonTooLarge,
    );
    let redirect = write(&adapter, &dst, vec![b'A'; F + 1], ConflictResolution::Fail).await;
    let error = redirect.as_ref().unwrap_err();
    for private in ["private", "127.0.0.1", "capability", TOKEN] {
        assert!(!format!("{error:?} {error}").contains(private));
    }
    graph_error(redirect, GraphError::Status(StatusCode::TEMPORARY_REDIRECT));
    assert!(matches!(
        write(&adapter, &dst, vec![b'A'; F + 1], ConflictResolution::Fail).await,
        Err(BackendError::StorageFull)
    ));
    for pair in uploads.await.unwrap().as_chunks::<2>().0 {
        preauthenticated(&pair[0]);
        assert_canceled(&pair[1]);
    }
    assert_eq!(server.await.unwrap().len(), tokens.calls());
}

#[tokio::test]
async fn session_put_and_cleanup_both_obey_revocation() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let admissions = Arc::new(AtomicUsize::new(0));
    let client = GraphClient::build(
        RevokedAfterGraphRequest(admissions.clone()),
        GraphLimits {
            upload_chunk_bytes: F,
            ..GraphLimits::default()
        },
        Url::parse(&format!("{}/v1.0/", graph.origin())).unwrap(),
    )
    .unwrap();
    let adapter = OneDriveAdapter::new(client, BackendId("test-drive".into()));
    let graph_reply = session(&host);
    // No listener remains on the upload authority. Ungated dispatch would fail with Transport.
    drop(host);
    let server = graph.serve(vec![graph_reply]);
    let result = write(
        &adapter,
        &child(PENDING, PARENT, NAME),
        vec![b'A'; F + 1],
        ConflictResolution::Fail,
    )
    .await;
    assert!(matches!(result, Err(BackendError::Auth(_))));
    server.await.unwrap();
    assert_eq!(admissions.load(Relaxed), 3);
}
