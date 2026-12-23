use reqwest::Url;
use std::{collections::HashMap, fmt::Display, future::Future, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

/// Runs a client operation and its loopback server together under one deadline,
/// naming the side that is still pending when it expires.
pub(crate) async fn bounded<A, B>(
    client: impl Future<Output = A>,
    server: impl Future<Output = B>,
) -> (A, B) {
    let deadline = Duration::from_secs(15);
    let (client, server) = tokio::join!(timeout(deadline, client), timeout(deadline, server));
    (
        client.expect("loopback fixture: the client side exceeded its deadline"),
        server.expect("loopback fixture: the server side exceeded its deadline"),
    )
}

pub(crate) async fn token_request(
    endpoint: &TcpListener,
    client_id: &str,
    fields: &[(&str, &str)],
) -> TcpStream {
    let mut socket = BufReader::new(endpoint.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /token HTTP/1.1\r\n");
    let mut headers = HashMap::new();
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        assert!(headers
            .insert(name.to_ascii_lowercase(), value.trim().to_owned())
            .is_none());
    }
    assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
    assert!(!headers.contains_key("authorization"));
    let mut body = vec![0; headers["content-length"].parse().unwrap()];
    socket.read_exact(&mut body).await.unwrap();
    let mut url = Url::parse("http://127.0.0.1/").unwrap();
    url.set_query(Some(std::str::from_utf8(&body).unwrap()));
    let actual: Vec<_> = url.query_pairs().collect();
    assert_eq!(actual.len(), fields.len() + 1, "unexpected form parameters");
    assert!(
        actual.iter().all(|(key, _)| key != "client_secret"),
        "public Desktop OAuth requests must not send a client secret"
    );
    for (key, value) in std::iter::once(("client_id", client_id)).chain(fields.iter().copied()) {
        assert_eq!(
            actual
                .iter()
                .filter(|(k, v)| k == key && v == value)
                .count(),
            1,
            "invalid {key} field"
        );
    }
    socket.into_inner()
}

pub(crate) async fn token_reply(mut socket: TcpStream, body: &str) {
    let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    socket.write_all(reply.as_bytes()).await.unwrap();
}

pub(crate) fn get(host: impl Display, target: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n")
}

pub(crate) async fn browser(address: SocketAddr, request: &str) -> String {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).await.unwrap();
    reply
}
