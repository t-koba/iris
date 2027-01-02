use super::*;

#[tokio::test]
async fn empty_strong_etag_from_stat_pins_chunked_conditional_read() {
    let f = Fixture::new(WebDavLimits::default(), false).await;
    let object = f.dav.object("photo.bin").unwrap();
    let properties = FILE_PROPS.replace("&quot;synthetic&quot;", "&quot;&quot;");
    let document = xml(&resource("/dav%20root/photo.bin", &properties));
    let (metadata, _, _) = f
        .round(
            f.dav.stat(&object),
            "PROPFIND /dav%20root/photo.bin",
            207,
            "",
            document.as_bytes(),
        )
        .await;
    let metadata = metadata.unwrap();
    assert_eq!(metadata.size, Some(5));
    assert_eq!(metadata.etag.as_deref(), Some("\"\""));

    let (result, request) = bounded(
        f.dav
            .read_with_etag(&object, metadata.etag.as_deref().unwrap()),
        async {
            let (mut socket, request) = f.accept("GET /dav%20root/photo.bin").await;
            response(
                &mut socket,
                200,
                "Transfer-Encoding: chunked\r\nETag: \"\"\r\n",
                b"hello",
            )
            .await;
            request
        },
    )
    .await;
    assert_eq!(request.header("if-match"), Some("\"\""));
    let mut handle = result.expect("an empty opaque tag is a valid strong ETag");
    assert_eq!(handle.content_length, None);
    let mut body = Vec::new();
    handle.stream.read_to_end(&mut body).await.unwrap();
    assert_eq!(body, b"hello");

    for invalid in ["W/\"weak\"", "unquoted", "\"unterminated"] {
        assert!(f.dav.read_with_etag(&object, invalid).await.is_err());
    }
    f.server.assert_idle().await;
}

#[tokio::test]
async fn conditional_full_read_pins_strong_etag_and_accepts_chunked_body() {
    let f = Fixture::new(WebDavLimits::default(), false).await;
    let object = f.dav.object("photo.bin").unwrap();
    let (result, request) = bounded(f.dav.read_with_etag(&object, "\"synthetic\""), async {
        let (mut socket, request) = f.accept("GET /dav%20root/photo.bin").await;
        response(
            &mut socket,
            200,
            "Transfer-Encoding: chunked\r\nETag: \"synthetic\"\r\n",
            b"photo bytes",
        )
        .await;
        request
    })
    .await;
    assert_eq!(request.header("if-match"), Some("\"synthetic\""));
    let mut handle = result.unwrap();
    assert_eq!(handle.content_length, None);
    let mut bytes = Vec::new();
    handle.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"photo bytes");

    let (stale, request) = bounded(f.dav.read_with_etag(&object, "\"stale\""), async {
        let (mut socket, request) = f.accept("GET /dav%20root/photo.bin").await;
        assert_eq!(request.header("if-match"), Some("\"stale\""));
        response(&mut socket, 412, "", b"").await;
        request
    })
    .await;
    assert!(stale.is_err());
    assert_eq!(request.header("if-match"), Some("\"stale\""));

    let (mismatch, _) = bounded(f.dav.read_with_etag(&object, "\"synthetic\""), async {
        let (mut socket, _) = f.accept("GET /dav%20root/photo.bin").await;
        response(
            &mut socket,
            200,
            "Transfer-Encoding: chunked\r\nETag: \"replacement\"\r\n",
            b"other bytes",
        )
        .await;
    })
    .await;
    assert!(
        mismatch.is_err(),
        "a mismatching response ETag must fail closed"
    );
    f.server.assert_idle().await;
}

#[tokio::test]
async fn reads_full_and_partial_content_without_falling_back_or_accepting_wrong_bytes() {
    let f = Fixture::new(WebDavLimits::default(), false).await;
    assert!(!f.dav.capabilities().can_range_read);
    let object = f.dav.object("movie %2F?.mp4").unwrap();
    let request_line = "GET /dav%20root/movie%20%252F%3F.mp4";
    let (full, request, _) = f
        .round(f.dav.read(&object, None), request_line, 200, "", b"01234")
        .await;
    assert_eq!(request.header("range"), None);
    let mut full = full.unwrap();
    let mut bytes = Vec::new();
    full.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(full.content_length, Some(5));
    assert!(full.content_range.is_none());
    assert_eq!(bytes, b"01234");

    for (length, wire, range) in [
        (Some(9), "bytes=2-10", "Content-Range: bytes 2-4/5\r\n"),
        (None, "bytes=2-", "Content-Range: bytes 2-4/5\r\n"),
        (Some(3), "bytes=2-4", "Content-Range: bytes 2-4/*\r\n"),
    ] {
        let (partial, request, _) = f
            .round(
                f.dav.read(&object, Some(ByteRange { offset: 2, length })),
                request_line,
                206,
                range,
                b"234",
            )
            .await;
        assert_eq!(request.header("range"), Some(wire));
        let mut partial = partial.unwrap();
        let range = partial.content_range.unwrap();
        assert_eq!(
            (range.offset, range.length, partial.content_length),
            (2, Some(3), Some(3))
        );
        let mut bytes = Vec::new();
        partial.stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"234");
    }
    assert!(f.dav.capabilities().can_range_read);
    let read = || {
        f.dav.read(
            &object,
            Some(ByteRange {
                offset: 2,
                length: Some(3),
            }),
        )
    };
    for (headers, body) in [
        ("Content-Range: bytes 0-2/5\r\n", b"012".as_slice()),
        ("Content-Range: bytes 2-4/5\r\n", b"23".as_slice()),
        (
            "Content-Range: bytes 2-4/5\r\nContent-Range: bytes 2-4/5\r\n",
            b"234".as_slice(),
        ),
        (
            "Content-Range: bytes 2-4/5\r\nContent-Encoding: gzip\r\n",
            b"234".as_slice(),
        ),
    ] {
        assert!(f
            .round(read(), request_line, 206, headers, body)
            .await
            .0
            .is_err());
    }
    for bad_length in [b"23".as_slice(), b"2345".as_slice()] {
        let (read, ()) = bounded(read(), async {
            let (mut socket, _) = f.accept(request_line).await;
            chunked(
                &mut socket,
                206,
                "Content-Range: bytes 2-4/5\r\n",
                bad_length,
            )
            .await;
        })
        .await;
        assert!(read
            .unwrap()
            .stream
            .read_to_end(&mut Vec::new())
            .await
            .is_err());
    }
    assert!(matches!(
        f.round(read(), request_line, 200, "", b"01234").await.0,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(!f.dav.capabilities().can_range_read);
    assert!(f
        .round(
            read(),
            request_line,
            416,
            "Content-Range: bytes */2\r\n",
            b""
        )
        .await
        .0
        .is_err());
    for range in [
        ByteRange {
            offset: 0,
            length: Some(0),
        },
        ByteRange {
            offset: u64::MAX,
            length: Some(2),
        },
    ] {
        assert!(f.dav.read(&object, Some(range)).await.is_err());
    }
    f.server.assert_idle().await;
}

#[tokio::test]
async fn put_streams_before_eof_and_handles_unknown_and_incorrect_lengths() {
    let f = Fixture::new(WebDavLimits::default(), true).await;
    let dst = f.dav.object("upload.bin").unwrap();
    let line = "PUT /dav%20root/upload.bin";
    let first = b"first";
    let second = b"second";
    let (mut writer, reader) = tokio::io::duplex(16);
    writer.write_all(first).await.unwrap();
    let (put, ()) = bounded(
        f.dav
            .write_from_reader(&dst, Box::pin(reader), Some(11), ConflictResolution::Fail),
        async {
            let (mut socket, request) = f.accept(line).await;
            assert_eq!(request.header("content-length"), Some("11"));
            assert_eq!(request.header("if-none-match"), Some("*"));
            let mut buf = [0; 5];
            socket.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, first);
            // The producer supplies the rest only after bytes have crossed the socket.
            writer.write_all(second).await.unwrap();
            writer.shutdown().await.unwrap();
            let mut buf = [0; 6];
            socket.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, second);
            response(&mut socket, 201, "", b"").await;
        },
    )
    .await;
    assert!(put.is_ok());
    let (put, req, payload) = f
        .round_overwrite_existing_file(
            f.dav.write_from_reader(
                &dst,
                Box::pin(&b"unknown"[..]),
                None,
                ConflictResolution::Overwrite,
            ),
            "/dav%20root/upload.bin",
            line,
            204,
            "",
            b"",
        )
        .await;
    assert!(put.is_ok());
    assert_eq!(req.header("transfer-encoding"), Some("chunked"));
    assert_eq!(req.header("if-none-match"), None);
    assert_eq!(payload, b"unknown");

    let (put, req, payload) = f
        .round(
            f.dav.write_from_reader(
                &dst,
                Box::pin(tokio::io::empty()),
                Some(0),
                ConflictResolution::Fail,
            ),
            line,
            201,
            "",
            b"",
        )
        .await;
    assert!(put.is_ok());
    assert_eq!(req.header("content-length"), Some("0"));
    assert!(payload.is_empty());
    assert!(f
        .dav
        .write_from_reader(&dst, Box::pin(&b"x"[..]), Some(0), ConflictResolution::Fail)
        .await
        .is_err());
    f.server.assert_idle().await;
    // A success response is not proof that the streaming source reached EOF.
    let (_writer, reader) = tokio::io::duplex(16);
    let (put, ()) = bounded(
        f.dav
            .write_from_reader(&dst, Box::pin(reader), None, ConflictResolution::Fail),
        async {
            let (mut socket, _) = f.accept(line).await;
            response(&mut socket, 201, "", b"").await;
        },
    )
    .await;
    assert!(put.is_err());
    for len in [2, 4] {
        // A local stream error may happen before HTTP headers have been flushed, or
        // interrupt a partially sent request. The server must never give a success here.
        let (put, ()) = bounded(
            f.dav.write_from_reader(
                &dst,
                Box::pin(&b"abc"[..]),
                Some(len),
                ConflictResolution::Fail,
            ),
            async {
                let (socket, _) = f.server.listener.accept().await.unwrap();
                let mut socket = f.server.tls.accept(socket).await.unwrap();
                let _ = socket.read_to_end(&mut Vec::new()).await;
            },
        )
        .await;
        assert!(put.is_err());
    }
}

#[tokio::test]
async fn mutations_bind_conflict_policy_to_the_request_and_report_method_errors() {
    let f = Fixture::new(WebDavLimits::default(), true).await;
    let root = f.dav.object("").unwrap();
    let src = f.dav.object("file").unwrap();
    let dst = f.dav.object("new #").unwrap();
    let (dir, _, _) = f
        .round(
            f.dav.mkdir(&root, "folder &"),
            "MKCOL /dav%20root/folder%20%26/",
            201,
            "",
            b"",
        )
        .await;
    let dir = dir.unwrap();
    assert_eq!(dir.display_path, "folder &");
    assert_eq!(dir.parent_stable_id, Some(root.key.stable_id.clone()));
    assert!(matches!(
        f.round(
            f.dav.mkdir(&root, "folder &"),
            "MKCOL /dav%20root/folder%20%26/",
            405,
            "",
            b""
        )
        .await
        .0,
        Err(BackendError::Conflict { .. })
    ));
    assert!(f
        .round(
            f.dav.delete(&dir, DeleteMode::Permanent),
            "DELETE /dav%20root/folder%20%26/",
            204,
            "",
            b""
        )
        .await
        .0
        .is_ok());
    let partial = f
        .round(
            f.dav.delete(&dir, DeleteMode::Permanent),
            "DELETE /dav%20root/folder%20%26/",
            207,
            "",
            b"<partial/>",
        )
        .await
        .0;
    assert!(partial
        .unwrap_err()
        .to_string()
        .contains("partially completed"));

    let (put, req, payload) = f
        .round(
            f.dav
                .write_object(&dst, b"data".to_vec(), ConflictResolution::Fail),
            "PUT /dav%20root/new%20%23",
            412,
            "",
            b"",
        )
        .await;
    assert_eq!(req.header("if-none-match"), Some("*"));
    assert_eq!(payload, b"data");
    assert!(matches!(put, Err(BackendError::Conflict { object }) if object.key == dst.key));
    assert!(f
        .round(
            f.dav.write_object(&dst, vec![], ConflictResolution::Fail),
            "PUT /dav%20root/new%20%23",
            204,
            "",
            b""
        )
        .await
        .0
        .is_err());

    let (copied, req, _) = f
        .round(
            f.dav.copy(
                &src,
                &dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            ),
            "COPY /dav%20root/file",
            201,
            "",
            b"",
        )
        .await;
    assert!(matches!(copied.unwrap().kind, OperationKind::Copy));
    assert_eq!(
        req.header("destination"),
        Some(format!("{}/dav%20root/new%20%23", f.server.origin).as_str())
    );
    assert_eq!(req.header("overwrite"), Some("F"));
    assert!(f.dav.capabilities().can_server_side_copy);
    let (moved, req, _) = f
        .round(
            f.dav.move_object(
                &src,
                &dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Fail,
                },
            ),
            "MOVE /dav%20root/file",
            412,
            "",
            b"",
        )
        .await;
    assert!(matches!(moved, Err(BackendError::Conflict { object }) if object.key == dst.key));
    assert_eq!(req.header("overwrite"), Some("F"));
    let (moved, req, _) = f
        .round_overwrite_existing_file(
            f.dav.move_object(
                &src,
                &dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Overwrite,
                },
            ),
            "/dav%20root/new%20%23",
            "MOVE /dav%20root/file",
            204,
            "",
            b"",
        )
        .await;
    assert!(matches!(moved.unwrap().kind, OperationKind::Move));
    assert_eq!(req.header("overwrite"), Some("T"));
    assert!(f.dav.capabilities().can_rename);
    assert!(matches!(
        f.round_overwrite_existing_file(
            f.dav.copy(
                &src,
                &dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Overwrite
                }
            ),
            "/dav%20root/new%20%23",
            "COPY /dav%20root/file",
            501,
            "",
            b"",
        )
        .await
        .0,
        Err(BackendError::Unsupported { .. })
    ));
    assert!(!f.dav.capabilities().can_server_side_copy);

    for mode in [ConflictResolution::Skip, ConflictResolution::Rename] {
        assert!(matches!(
            f.dav.write_object(&dst, vec![], mode.clone()).await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            f.dav
                .move_object(
                    &src,
                    &dst,
                    MoveOptions {
                        on_conflict: mode.clone()
                    }
                )
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            f.dav
                .copy(&src, &dst, CopyOptions { on_conflict: mode })
                .await,
            Err(BackendError::Unsupported { .. })
        ));
    }
    assert!(f.dav.delete(&dst, DeleteMode::Trash).await.is_err());
    assert!(f.dav.delete(&root, DeleteMode::Permanent).await.is_err());
    assert!(f
        .dav
        .copy(
            &src,
            &root,
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite
            }
        )
        .await
        .is_err());
    assert!(f
        .dav
        .move_object(
            &dir,
            &f.dav.child(&dir, "child").unwrap(),
            MoveOptions {
                on_conflict: ConflictResolution::Overwrite
            }
        )
        .await
        .is_err());
    assert!(f.dav.mkdir(&root, "../other").await.is_err());
    f.server.assert_idle().await;
}

async fn reject_after_probes<T>(
    f: &Fixture,
    operation: impl std::future::Future<Output = Result<T, BackendError>>,
    probes: Vec<(&str, u16, Vec<u8>)>,
    mutation_line: &str,
) {
    let (probes_finished, after_probes) = tokio::sync::oneshot::channel();
    let (result, ()) = bounded(
        async {
            tokio::pin!(operation);
            tokio::select! {
                result = &mut operation => result,
                _ = after_probes => tokio::select! {
                    result = &mut operation => result,
                    _ = f.accept(mutation_line) => panic!("type-mismatched mutation was sent"),
                },
            }
        },
        async {
            for (line, status, body) in probes {
                f.respond_propfind(line, status, &body).await;
            }
            let _ = probes_finished.send(());
        },
    )
    .await;
    assert!(result.is_err(), "type-mismatched mutation was accepted");
}

async fn allow_new_destination<T>(
    f: &Fixture,
    operation: impl std::future::Future<Output = Result<T, BackendError>>,
    target_wire: &str,
    first_probe_status: u16,
    destination_url: &str,
    mutation_line: &str,
) -> T {
    let alternate = format!("{target_wire}/");
    let (result, ()) = bounded(operation, async {
        f.respond_propfind(&format!("PROPFIND {target_wire}"), first_probe_status, b"")
            .await;
        f.respond_propfind(&format!("PROPFIND {alternate}"), 404, b"")
            .await;
        let (mut socket, request) = f.accept(mutation_line).await;
        assert_eq!(request.header("overwrite"), Some("F"));
        assert_eq!(request.header("destination"), Some(destination_url));
        request.body(&mut socket).await;
        response(&mut socket, 201, "", b"").await;
    })
    .await;
    result.expect("new destination should be created without overwriting a raced-in resource")
}

#[tokio::test]
async fn relocation_checks_actual_destination_types_and_allows_new_targets() {
    let f = Fixture::new(WebDavLimits::default(), false).await;
    let file = f.dav.object("file").unwrap();
    let collection = f.dav.object("folder/").unwrap();
    let root = f.dav.object("").unwrap();
    let synthetic_collection = f.dav.child(&root, "folder").unwrap();
    let collection_body = xml(&resource("/dav%20root/folder/", COLLECTION));
    let existing_collection = || {
        vec![
            ("PROPFIND /dav%20root/folder", 404, Vec::new()),
            (
                "PROPFIND /dav%20root/folder/",
                207,
                collection_body.clone().into_bytes(),
            ),
        ]
    };

    reject_after_probes(
        &f,
        f.dav.copy(
            &file,
            &synthetic_collection,
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        existing_collection(),
        "COPY /dav%20root/file",
    )
    .await;
    reject_after_probes(
        &f,
        f.dav.move_object(
            &file,
            &synthetic_collection,
            MoveOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        existing_collection(),
        "MOVE /dav%20root/file",
    )
    .await;

    let target_file = f.dav.child(&root, "target").unwrap();
    let file_body = xml(&resource("/dav%20root/target", FILE_PROPS));
    let existing_file = || {
        vec![(
            "PROPFIND /dav%20root/target",
            207,
            file_body.clone().into_bytes(),
        )]
    };
    reject_after_probes(
        &f,
        f.dav.copy(
            &collection,
            &target_file,
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        existing_file(),
        "COPY /dav%20root/folder/",
    )
    .await;
    reject_after_probes(
        &f,
        f.dav.move_object(
            &collection,
            &target_file,
            MoveOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        existing_file(),
        "MOVE /dav%20root/folder/",
    )
    .await;
    reject_after_probes(
        &f,
        f.dav.write_from_reader(
            &synthetic_collection,
            Box::pin(&b"x"[..]),
            Some(1),
            ConflictResolution::Overwrite,
        ),
        existing_collection(),
        "PUT /dav%20root/folder",
    )
    .await;

    let existing_collection_target = f.dav.child(&root, "existing-folder").unwrap();
    let existing_collection_url = format!("{}/dav%20root/existing-folder/", f.server.origin);
    let existing_collection_body = xml(&resource("/dav%20root/existing-folder/", COLLECTION));
    let (copied, ()) = bounded(
        f.dav.copy(
            &collection,
            &existing_collection_target,
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        async {
            f.respond_propfind("PROPFIND /dav%20root/existing-folder", 404, b"")
                .await;
            f.respond_propfind(
                "PROPFIND /dav%20root/existing-folder/",
                207,
                existing_collection_body.as_bytes(),
            )
            .await;
            let (mut socket, request) = f.accept("COPY /dav%20root/folder/").await;
            assert_eq!(request.header("overwrite"), Some("T"));
            assert_eq!(
                request.header("destination"),
                Some(existing_collection_url.as_str())
            );
            request.body(&mut socket).await;
            response(&mut socket, 204, "", b"").await;
        },
    )
    .await;
    assert!(copied.is_ok());

    let new_file = f.dav.child(&root, "new-file").unwrap();
    allow_new_destination(
        &f,
        f.dav.copy(
            &file,
            &new_file,
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        "/dav%20root/new-file",
        404,
        &format!("{}/dav%20root/new-file", f.server.origin),
        "COPY /dav%20root/file",
    )
    .await;
    let new_collection = f.dav.child(&root, "new-folder").unwrap();
    allow_new_destination(
        &f,
        f.dav.move_object(
            &collection,
            &new_collection,
            MoveOptions {
                on_conflict: ConflictResolution::Overwrite,
            },
        ),
        "/dav%20root/new-folder",
        301,
        &format!("{}/dav%20root/new-folder/", f.server.origin),
        "MOVE /dav%20root/folder/",
    )
    .await;

    let new_upload = f.dav.child(&root, "new-upload").unwrap();
    let payload = b"new upload";
    let (put, ()) = bounded(
        f.dav.write_from_reader(
            &new_upload,
            Box::pin(&payload[..]),
            Some(payload.len() as u64),
            ConflictResolution::Overwrite,
        ),
        async {
            f.respond_propfind("PROPFIND /dav%20root/new-upload", 404, b"")
                .await;
            f.respond_propfind("PROPFIND /dav%20root/new-upload/", 404, b"")
                .await;
            let (mut socket, request) = f.accept("PUT /dav%20root/new-upload").await;
            assert_eq!(request.header("if-none-match"), Some("*"));
            assert_eq!(request.body(&mut socket).await, payload);
            response(&mut socket, 201, "", b"").await;
        },
    )
    .await;
    assert!(put.is_ok());

    assert!(f
        .dav
        .write_object(&collection, vec![1], ConflictResolution::Overwrite)
        .await
        .is_err());
    assert!(f
        .dav
        .write_from_reader(
            &collection,
            Box::pin(&b"x"[..]),
            Some(1),
            ConflictResolution::Overwrite,
        )
        .await
        .is_err());
    f.server.assert_idle().await;
}
