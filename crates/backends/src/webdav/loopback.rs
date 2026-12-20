//! Shared HTTPS test fixture; trusts only the fixture CA and binds only to loopback.

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{collections::HashMap, future::Future, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

pub(crate) const DEADLINE: Duration = Duration::from_secs(10);
pub(crate) const TEST_CA: &[u8] = include_bytes!("fixtures/test-ca.pem");
pub(crate) const COLLECTION: &str = "<resourcetype><collection/></resourcetype>";

pub(crate) type Socket = BufReader<TlsStream<TcpStream>>;

pub(crate) struct Request {
    pub(crate) target: String,
    headers: HashMap<String, String>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    pub(crate) async fn body(&self, socket: &mut Socket) -> Vec<u8> {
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

pub(crate) struct Loopback {
    pub(crate) listener: TcpListener,
    pub(crate) origin: String,
    pub(crate) tls: TlsAcceptor,
}

impl Loopback {
    pub(crate) async fn new() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let origin = format!("https://{}", listener.local_addr().unwrap());
        // Fixture-only Ed25519 key: PKCS#8 prefix followed by the public, fixed seed 0x2a × 32.
        let mut key = vec![
            0x30, 0x2e, 0x02, 0x01, 0, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
            0x20,
        ];
        key.extend([42; 32]);
        let leaf = CertificateDer::from_pem_slice(include_bytes!("fixtures/loopback.pem")).unwrap();
        // Same reason as `ensure_tls_crypto_provider`: ring is the only linked provider, and
        // rustls 0.23 cannot build it explicitly without private pieces. The deprecation is
        // about post-quantum key exchange, which the fixture's Ed25519 certificate does not use.
        #[allow(deprecated)]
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
            listener,
            origin,
            tls: TlsAcceptor::from(Arc::new(tls)),
        }
    }

    pub(crate) async fn assert_idle(&self) {
        tokio::select! {
            biased;
            _ = self.listener.accept() => panic!("unexpected loopback connection"),
            _ = std::future::ready(()) => {},
        }
    }

    pub(crate) async fn accept(&self, expected: &str) -> (Socket, Request) {
        let (socket, addr) = self.listener.accept().await.unwrap();
        assert!(addr.ip().is_loopback());
        let mut socket = BufReader::new(self.tls.accept(socket).await.unwrap());
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        let target = line
            .split_whitespace()
            .nth(1)
            .expect("HTTP request target")
            .to_owned();
        let mut request = Request {
            target,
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
        assert_eq!(line.trim_end(), format!("{expected} HTTP/1.1"));
        assert_eq!(
            request.target,
            expected
                .split_whitespace()
                .nth(1)
                .expect("expected request target")
        );
        (socket, request)
    }
}

pub(crate) async fn bounded<A, B>(
    a: impl Future<Output = A>,
    b: impl Future<Output = B>,
) -> (A, B) {
    timeout(DEADLINE, async { tokio::join!(a, b) })
        .await
        .expect("loopback exchange timed out")
}

pub(crate) async fn response(socket: &mut Socket, status: u16, headers: &str, body: &[u8]) {
    if headers
        .lines()
        .any(|header| header.eq_ignore_ascii_case("Transfer-Encoding: chunked"))
    {
        let response = format!("HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}\r\n");
        socket.write_all(response.as_bytes()).await.unwrap();
        for chunk in body.chunks(4) {
            let size = format!("{:X}\r\n", chunk.len());
            socket.write_all(size.as_bytes()).await.unwrap();
            socket.write_all(chunk).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
        }
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    } else {
        let response = format!(
            "HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
    }
    socket.shutdown().await.unwrap();
}

pub(crate) fn resource(href: &str, props: &str) -> String {
    format!("<response><href>{href}</href><propstat><prop>{props}</prop><status>HTTP/1.1 200 OK</status></propstat></response>")
}

pub(crate) fn xml(responses: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><multistatus xmlns="DAV:">{responses}</multistatus>"#
    )
}
