use super::*;
use futures_util::FutureExt;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{collections::HashMap, future::Future, net::Ipv4Addr, sync::Arc, time::SystemTime};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

const DEADLINE: Duration = Duration::from_secs(10);
const TEST_CA: &[u8] = include_bytes!("fixtures/test-ca.pem");
const FILE_PROPS: &str = r#"<resourcetype/><getcontentlength>5</getcontentlength>
    <getlastmodified>Tue, 15 Nov 1994 08:12:31 GMT</getlastmodified><getcontenttype>text/plain</getcontenttype>
    <getetag>&quot;synthetic&quot;</getetag>"#;
const COLLECTION: &str = "<resourcetype><collection/></resourcetype>";

type Socket = BufReader<TlsStream<TcpStream>>;

struct Request {
    line: String,
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    async fn body(&self, socket: &mut Socket) -> Vec<u8> {
        if self.header("transfer-encoding") == Some("chunked") {
            let mut body = Vec::new();
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let count = usize::from_str_radix(line.trim(), 16).unwrap();
                let start = body.len();
                body.resize(start + count, 0);
                socket.read_exact(&mut body[start..]).await.unwrap();
                let mut end = [0; 2];
                socket.read_exact(&mut end).await.unwrap();
                assert_eq!(&end, b"\r\n");
                if count == 0 {
                    return body;
                }
            }
        }
        let mut body = vec![
            0;
            self.header("content-length")
                .unwrap_or("0")
                .parse()
                .unwrap()
        ];
        socket.read_exact(&mut body).await.unwrap();
        body
    }
}

#[tokio::test]
async fn lazy_credentials_retry_then_cache_success_before_sending() {
    let calls = Arc::new(AtomicU64::new(0));
    let dav = WebDavAdapter::with_credential_loader(
        BackendId("dav-test".into()),
        WebDavBaseUrl::parse("https://dav.invalid/").unwrap(),
        {
            let calls = Arc::clone(&calls);
            move || match calls.fetch_add(1, Relaxed) {
                0 => Err(BackendError::CredentialStoreUnavailable {
                    message: "synthetic store locked".into(),
                }),
                1 => WebDavCredentials::bearer("synthetic-test-token"),
                _ => panic!("reloaded cached credentials"),
            }
        },
    )
    .unwrap();
    assert_eq!(calls.load(Relaxed), 0);

    let root = DavPath::default();
    assert!(matches!(
        dav.request("PROPFIND", &root).await,
        Err(BackendError::CredentialStoreUnavailable { message }) if message == "synthetic store locked"
    ));
    for _ in 0..2 {
        let request = dav
            .request("PROPFIND", &root)
            .await
            .unwrap()
            .build()
            .unwrap();
        let authorization = &request.headers()[header::AUTHORIZATION];
        assert_eq!(authorization, "Bearer synthetic-test-token");
        assert!(authorization.is_sensitive());
    }
    assert_eq!(calls.load(Relaxed), 2);
}

struct Fixture {
    dav: WebDavAdapter,
    listener: TcpListener,
    tls: TlsAcceptor,
    origin: String,
    auth: &'static str,
}

impl Fixture {
    async fn new(limits: WebDavLimits, basic: bool) -> Self {
        Self::new_with_builder(
            limits,
            basic,
            Client::builder().tls_certs_only([reqwest::Certificate::from_pem(TEST_CA).unwrap()]),
        )
        .await
    }

    async fn new_with_builder(limits: WebDavLimits, basic: bool, builder: ClientBuilder) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let origin = format!("https://{}", listener.local_addr().unwrap());
        let base = WebDavBaseUrl::parse(&format!("{origin}/d%61v%20root")).unwrap();
        let (credentials, auth) = if basic {
            (
                WebDavCredentials::basic("synthetic", "app-pass").unwrap(),
                "Basic c3ludGhldGljOmFwcC1wYXNz",
            )
        } else {
            (
                WebDavCredentials::bearer("synthetic-test-token").unwrap(),
                "Bearer synthetic-test-token",
            )
        };
        assert!(credentials.0.is_sensitive());
        let dav = WebDavAdapter::build(
            BackendId("dav-test".into()),
            base,
            CredentialSource::Fixed(credentials),
            WebDavLimits {
                propfind_timeout: DEADLINE,
                idle_timeout: DEADLINE,
                ..limits
            },
            builder,
        )
        .unwrap();
        // Fixture-only Ed25519 key: PKCS#8 prefix followed by the public, fixed seed 0x2a × 32.
        let mut key = vec![
            0x30, 0x2e, 0x02, 0x01, 0, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
            0x20,
        ];
        key.extend([42; 32]);
        let leaf = CertificateDer::from_pem_slice(include_bytes!("fixtures/loopback.pem")).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        )
        .unwrap();
        Self {
            dav,
            listener,
            tls: TlsAcceptor::from(Arc::new(tls)),
            origin,
            auth,
        }
    }

    async fn accept(&self, expected: &str) -> (Socket, Request) {
        let (socket, addr) = self.listener.accept().await.unwrap();
        assert!(addr.ip().is_loopback());
        let mut socket = BufReader::new(self.tls.accept(socket).await.unwrap());
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        let mut request = Request {
            line,
            headers: HashMap::new(),
        };
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            assert!(request
                .headers
                .insert(name.to_ascii_lowercase(), value.trim().into())
                .is_none());
        }
        assert_eq!(request.line.trim_end(), format!("{expected} HTTP/1.1"));
        assert_eq!(request.header("authorization"), Some(self.auth));
        assert_eq!(request.header("accept-encoding"), Some("identity"));
        (socket, request)
    }

    async fn round<T>(
        &self,
        call: impl Future<Output = T>,
        expected: &str,
        status: u16,
        headers: &str,
        body: &[u8],
    ) -> (T, Request, Vec<u8>) {
        let (result, (request, payload)) = bounded(call, async {
            let (mut socket, request) = self.accept(expected).await;
            let payload = request.body(&mut socket).await;
            response(&mut socket, status, headers, body).await;
            (request, payload)
        })
        .await;
        (result, request, payload)
    }

    fn no_pending_request(&self) {
        assert!(self.listener.accept().now_or_never().is_none());
    }
}

async fn bounded<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    timeout(DEADLINE, async { tokio::join!(a, b) })
        .await
        .expect("loopback exchange timed out")
}

async fn response(socket: &mut Socket, status: u16, headers: &str, body: &[u8]) {
    let response = format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
    socket.shutdown().await.unwrap();
}

async fn chunked(socket: &mut Socket, status: u16, headers: &str, body: &[u8]) {
    let mut wire = format!("HTTP/1.1 {status} Test\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n{headers}\r\n{:X}\r\n", body.len()).into_bytes();
    wire.extend_from_slice(body);
    wire.extend_from_slice(b"\r\n0\r\n\r\n");
    socket.write_all(&wire).await.unwrap();
    socket.shutdown().await.unwrap();
}

fn resource(href: &str, props: &str) -> String {
    format!("<response><href>{href}</href><propstat><prop>{props}</prop><status>HTTP/1.1 200 OK</status></propstat></response>")
}

fn xml(responses: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><multistatus xmlns="DAV:">{responses}</multistatus>"#
    )
}

#[tokio::test]
async fn connects_lists_and_stats_with_depth_checked_metadata_and_exact_paths() {
    let f = Fixture::new(WebDavLimits::default(), true).await;
    let root = f.dav.object("").unwrap();
    let own = resource("/dav%20root/", COLLECTION);
    let (session, ()) = bounded(f.dav.connect(), async {
        let (mut socket, request) = f.accept("PROPFIND /dav%20root/").await;
        assert_eq!(request.header("depth"), Some("0"));
        assert_eq!(
            request.body(&mut socket).await,
            multistatus::PROPERTIES.as_bytes()
        );
        response(&mut socket, 207, "", xml(&own).as_bytes()).await;
        let (mut socket, _) = f.accept("OPTIONS /dav%20root/").await;
        response(
            &mut socket,
            200,
            "Allow: OPTIONS, PROPFIND, GET, COPY\r\nAllow: MOVE\r\nAccept-Ranges: Bytes\r\n",
            b"",
        )
        .await;
    })
    .await;
    assert_eq!(session.unwrap().backend_id, root.key.backend_id);
    let caps = f.dav.capabilities();
    assert!(caps.can_range_read && caps.can_rename && caps.can_server_side_copy);
    assert!(
        !caps.can_range_write && !caps.can_trash && !caps.can_etag && !caps.can_verify_by_checksum
    );

    let wire_name = "caf%C3%A9%20%25%3F%23&amp;name";
    let href = format!("{}/dav%20root/{wire_name}", f.origin);
    let optional_missing =
        "<propstat><prop><getetag/></prop><status>HTTP/1.1 404 Not Found</status></propstat>";
    let doc = xml(&format!(
        "{own}{}{}",
        resource(&href, FILE_PROPS),
        resource("/dav%20root/sub/", COLLECTION)
            .replace("</response>", &format!("{optional_missing}</response>"))
    ));
    let (page, request, _) = f
        .round(
            f.dav.list_names(&root, None),
            "PROPFIND /dav%20root/",
            207,
            "",
            doc.as_bytes(),
        )
        .await;
    assert_eq!(request.header("depth"), Some("1"));
    let page = page.unwrap();
    assert!(page.next_cursor.is_none());
    assert_eq!(page.entries.len(), 2);
    let ListedEntry::WithMeta(file) = &page.entries[0] else {
        panic!("expected listed metadata")
    };
    assert_eq!(file.name.name, "café %?#&name");
    assert_eq!(file.size, Some(5));
    assert_eq!(
        file.name.object_ref.parent_stable_id.as_ref(),
        Some(&root.key.stable_id)
    );
    assert!(page.entries[1].name().is_dir);
    let mut file_ref = file.name.object_ref.clone();
    file_ref.display_path = "not-a-request-path".into();
    let doc = xml(&resource(&href, FILE_PROPS));
    let (meta, request, _) = f
        .round(
            f.dav.stat(&file_ref),
            "PROPFIND /dav%20root/caf%C3%A9%20%25%3F%23&name",
            207,
            "",
            doc.as_bytes(),
        )
        .await;
    assert_eq!(request.header("depth"), Some("0"));
    let meta = meta.unwrap();
    assert_eq!(meta.level, MetadataLevel::L1);
    assert_eq!(meta.size, Some(5));
    assert_eq!(meta.content_type.as_deref(), Some("text/plain"));
    assert_eq!(
        meta.mtime,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(784887151))
    );
    assert_eq!(meta.etag.as_deref(), Some("\"synthetic\""));
    assert!(f.dav.capabilities().can_etag);
    assert!(matches!(
        f.dav
            .list_names(&root, Some(ListCursor("opaque".into())))
            .await,
        Err(BackendError::Unsupported { .. })
    ));
    f.no_pending_request();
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
    f.no_pending_request();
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
        .round(
            f.dav.write_from_reader(
                &dst,
                Box::pin(&b"unknown"[..]),
                None,
                ConflictResolution::Overwrite,
            ),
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
    f.no_pending_request();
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
                let (socket, _) = f.listener.accept().await.unwrap();
                let mut socket = f.tls.accept(socket).await.unwrap();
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
        Some(format!("{}/dav%20root/new%20%23", f.origin).as_str())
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
        .round(
            f.dav.move_object(
                &src,
                &dst,
                MoveOptions {
                    on_conflict: ConflictResolution::Overwrite,
                },
            ),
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
        f.round(
            f.dav.copy(
                &src,
                &dst,
                CopyOptions {
                    on_conflict: ConflictResolution::Overwrite
                }
            ),
            "COPY /dav%20root/file",
            501,
            "",
            b""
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
    f.no_pending_request();
}

#[tokio::test]
async fn rejects_malformed_ambiguous_and_out_of_scope_multistatus() {
    let f = Fixture::new(WebDavLimits::default(), true).await;
    let root = f.dav.object("").unwrap();
    let line = "PROPFIND /dav%20root/";
    let own = resource("/dav%20root/", COLLECTION);
    let bad_hrefs = [
        "/dav%20rooted/file",
        "/dav%20root/%2E%2e/outside",
        "/dav%20root/a%2Fb",
        "/dav%20root/a%5Cb",
        "/dav%20root/%00",
        "/dav%20root/%FF",
        "/dav%20root/bad%2",
        "/dav%20root/sub/file",
        "/dav%20root/a?query",
        "//127.0.0.1/dav%20root/file",
        "https://127.0.0.1:1/dav%20root/file",
        "file",
    ];
    for href in bad_hrefs {
        let doc = xml(&format!("{own}{}", resource(href, FILE_PROPS)));
        assert!(
            f.round(f.dav.list_names(&root, None), line, 207, "", doc.as_bytes())
                .await
                .0
                .is_err(),
            "accepted {href}"
        );
    }
    for doc in [
        "<multistatus xmlns=\"DAV:\">".into(),
        xml(&own).replace("DAV:", "urn:not-dav"),
        format!("<!DOCTYPE multistatus [<!ENTITY x SYSTEM 'https://127.0.0.1:1/test'>]><multistatus xmlns=\"DAV:\">{own}</multistatus>"),
        xml(&format!("{own}{own}")),
        xml(&format!("{}{}{}", own, resource("/dav%20root/a%3Bb", FILE_PROPS), resource("/dav%20root/a;b", FILE_PROPS))),
        xml(&format!("{own}{}", resource("/dav%20root/file", "<other xmlns='urn:other'><resourcetype/></other>"))),
        xml(&format!("{own}{}{}", "<x>".repeat(33), "</x>".repeat(33))),
    ] {
        assert!(f.round(f.dav.list_names(&root, None), line, 207, "", doc.as_bytes()).await.0.is_err());
    }
    let attrs: String = (0..65).map(|n| format!(" a{n}='value'")).collect();
    let doc = xml(&format!("{own}<extension{attrs}/>"));
    let error = f
        .round(f.dav.list_names(&root, None), line, 207, "", doc.as_bytes())
        .await
        .0
        .unwrap_err();
    assert!(error.to_string().contains("malformed WebDAV XML"));
    let child = resource("/dav%20root/file", FILE_PROPS);
    assert!(f
        .round(
            f.dav.stat(&root),
            line,
            207,
            "",
            xml(&format!("{own}{child}")).as_bytes()
        )
        .await
        .0
        .is_err());
    let failed = xml(
        "<response><href>/dav%20root/</href><status>HTTP/1.1 404 Not Found</status></response>",
    );
    assert!(matches!(
        f.round(f.dav.stat(&root), line, 207, "", failed.as_bytes())
            .await
            .0,
        Err(BackendError::NotFound { .. })
    ));
}

#[tokio::test]
async fn bounds_declared_and_chunked_xml_and_element_count() {
    let f = Fixture::new(
        WebDavLimits {
            max_multistatus_bytes: 256,
            max_multistatus_elements: 7,
            ..WebDavLimits::default()
        },
        true,
    )
    .await;
    let root = f.dav.object("").unwrap();
    let line = "PROPFIND /dav%20root/";
    let doc = xml(&resource("/dav%20root/", COLLECTION));
    let error = f
        .round(f.dav.stat(&root), line, 207, "", doc.as_bytes())
        .await
        .0
        .unwrap_err();
    assert!(error.to_string().contains("structural limits"));
    let huge = format!("{}{}", doc, " ".repeat(256));
    let error = f
        .round(f.dav.stat(&root), line, 207, "", huge.as_bytes())
        .await
        .0
        .unwrap_err();
    assert!(error.to_string().contains("byte limit"));
    let (result, ()) = bounded(f.dav.list_names(&root, None), async {
        let (mut socket, request) = f.accept(line).await;
        request.body(&mut socket).await;
        chunked(&mut socket, 207, "", huge.as_bytes()).await;
    })
    .await;
    assert!(result.unwrap_err().to_string().contains("byte limit"));
}

#[tokio::test]
async fn configured_https_proxy_tunnels_authenticated_requests_to_the_origin() {
    let proxy_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let proxy_address = proxy_listener.local_addr().unwrap();
    let proxy_url = format!("http://{proxy_address}");
    let builder = Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(TEST_CA).unwrap()])
        .proxy(reqwest::Proxy::https(&proxy_url).unwrap());
    let f = Fixture::new_with_builder(WebDavLimits::default(), true, builder).await;
    let origin_address = f.listener.local_addr().unwrap();
    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
    let proxy = tokio::spawn(async move {
        let (mut client, address) = proxy_listener.accept().await.unwrap();
        assert!(address.ip().is_loopback());
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            client.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
            assert!(request.len() <= 4096);
        }
        let request = String::from_utf8(request).unwrap();
        request_tx.send(request.clone()).unwrap();
        assert!(request.starts_with(&format!("CONNECT {origin_address} HTTP/1.1\r\n")));
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut origin = TcpStream::connect(origin_address).await.unwrap();
        tokio::io::copy_bidirectional(&mut client, &mut origin)
            .await
            .unwrap();
    });

    let root = f.dav.object("").unwrap();
    let document = xml(&resource("/dav%20root/", COLLECTION));
    let (result, ()) = bounded(f.dav.stat(&root), async {
        let (mut socket, request) = f.accept("PROPFIND /dav%20root/").await;
        request.body(&mut socket).await;
        response(&mut socket, 207, "", document.as_bytes()).await;
    })
    .await;
    assert!(result.is_ok());
    let proxy_request = request_rx.await.unwrap();
    assert!(!proxy_request.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    }));
    proxy.abort();
}

#[tokio::test]
async fn redirects_do_not_replay_requests_or_leak_credentials() {
    let f = Fixture::new(WebDavLimits::default(), false).await;
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let object = f.dav.object("file").unwrap();
    let root = f.dav.object("").unwrap();
    let other = target.local_addr().unwrap();
    let same_origin = f
        .round(
            f.dav.list_names(&root, None),
            "PROPFIND /dav%20root/",
            301,
            "Location: /outside\r\n",
            b"synthetic-test-token",
        )
        .await
        .0
        .unwrap_err();
    let cross_origin = f
        .round(
            f.dav
                .write_object(&object, vec![1, 2, 3], ConflictResolution::Fail),
            "PUT /dav%20root/file",
            307,
            &format!("Location: https://{other}/redirected\r\n"),
            b"",
        )
        .await
        .0
        .unwrap_err();
    let downgrade = f
        .round(
            f.dav.read(&object, None),
            "GET /dav%20root/file",
            302,
            &format!("Location: http://{other}/redirected\r\n"),
            b"",
        )
        .await
        .0
        .err()
        .unwrap();
    for error in [same_origin, cross_origin, downgrade] {
        let message = error.to_string();
        assert!(message.contains("redirects are not followed"));
        assert!(!message.contains("synthetic-test-token"));
        assert!(!message.contains("redirected"));
    }
    f.no_pending_request();
    assert!(target.accept().now_or_never().is_none());
}

#[tokio::test]
async fn rejects_invalid_input_and_maps_auth_permission_and_quota_errors() {
    for url in [
        "http://127.0.0.1/dav/",
        "https:///dav/",
        "https://@127.0.0.1/dav/",
        "https://synthetic:app-pass@127.0.0.1/",
        "https://127.0.0.1/dav?",
        "https://127.0.0.1/dav#",
        "https://127.0.0.1//dav/",
        "https://127.0.0.1/dav//",
        "https://127.0.0.1/dav/../escape",
        "https://127.0.0.1/dav/%2e./escape",
        "https://127.0.0.1/dav%2Fbad",
        "https://127.0.0.1/dav\\bad",
        "https://127.0.0.1/dav\r\nInjected",
        " https://127.0.0.1/dav/",
    ] {
        assert!(WebDavBaseUrl::parse(url).is_err());
    }
    assert!(WebDavCredentials::basic("invalid:user", "pw").is_err());
    assert!(WebDavCredentials::bearer("token\r\ninjected").is_err());
    let f = Fixture::new(WebDavLimits::default(), true).await;
    for path in [
        "/outside",
        "child//file",
        "child/../file",
        "child/./file",
        "child\\file",
        "child\nfile",
    ] {
        assert!(f.dav.object(path).is_err());
    }
    let mut forged = f.dav.object("file").unwrap();
    forged.key.stable_id = StableId("%2e%2e/outside".into());
    assert!(f.dav.read(&forged, None).await.is_err());
    forged.key.stable_id = StableId("file".into());
    forged.key.backend_id = BackendId("a-different-connection".into());
    assert!(f.dav.read(&forged, None).await.is_err());
    f.no_pending_request();

    let object = f.dav.object("file").unwrap();
    let denied = f
        .round(
            f.dav.stat(&object),
            "PROPFIND /dav%20root/file",
            401,
            "",
            b"synthetic:app-pass",
        )
        .await
        .0
        .unwrap_err();
    assert!(matches!(&denied, BackendError::Auth(detail) if !detail.is_token_expired));
    assert!(!denied.to_string().contains("app-pass"));
    assert!(matches!(
        f.round(
            f.dav.delete(&object, DeleteMode::Permanent),
            "DELETE /dav%20root/file",
            403,
            "",
            b""
        )
        .await
        .0,
        Err(BackendError::PermissionDenied {
            operation: "DELETE",
            ..
        })
    ));
    assert!(matches!(
        f.round(
            f.dav
                .write_object(&object, vec![], ConflictResolution::Overwrite),
            "PUT /dav%20root/file",
            507,
            "",
            b""
        )
        .await
        .0,
        Err(BackendError::StorageFull)
    ));
}
