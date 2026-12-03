use super::*;
use std::{collections::HashMap, future::Future, net::SocketAddr};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

const CLIENT_ID: &str = "123-synthetic.apps.googleusercontent.com";
const CODE: &str = "synthetic+/=&%code";
const REFRESH: &str = "1//synthetic+&=%token";
const MARKER: &str = "synthetic-do-not-disclose";

async fn fixture(limits: OAuthLimits) -> (DriveOAuth, TcpListener) {
    crate::ensure_tls_crypto_provider();
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/token", endpoint.local_addr().unwrap());
    let oauth = DriveOAuth::build(CLIENT_ID, limits, &url, Client::builder().no_proxy()).unwrap();
    (oauth, endpoint)
}

async fn bounded<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    timeout(Duration::from_secs(5), async { tokio::join!(a, b) })
        .await
        .expect("loopback fixture exceeded its deadline")
}

async fn token_request(endpoint: &TcpListener, fields: &[(&str, &str)]) -> TcpStream {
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
    for (key, value) in std::iter::once(("client_id", CLIENT_ID)).chain(fields.iter().copied()) {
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

async fn token_reply(mut socket: TcpStream, body: &str) {
    let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    socket.write_all(reply.as_bytes()).await.unwrap();
}

fn get(address: SocketAddr, target: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: {address}\r\n\r\n")
}

async fn browser(address: SocketAddr, request: &str) -> String {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).await.unwrap();
    reply
}

fn safe_error(error: OAuthError, expected: OAuthError) {
    assert_eq!(error, expected);
    assert!(!format!("{error} {error:?}").contains(MARKER));
    assert!(std::error::Error::source(&error).is_none());
}

#[tokio::test]
async fn canceling_pending_authorization_drops_the_listener_owner() {
    let (oauth, _endpoint) = fixture(OAuthLimits::default()).await;
    let mut pending = oauth.begin(DriveScope::default()).await.unwrap();
    let (start_probe, started) = oneshot::channel();
    pending.listener.start_probe = Some(start_probe);
    let (drop_probe, dropped) = oneshot::channel();
    pending.listener.drop_probe = Some(drop_probe);

    let task = tokio::spawn(pending.complete());
    timeout(Duration::from_secs(5), started)
        .await
        .expect("callback wait did not start")
        .expect("callback start probe sender was dropped");
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    timeout(Duration::from_secs(5), dropped)
        .await
        .expect("listener drop was not observed")
        .expect("listener drop probe sender was dropped");
}

#[tokio::test]
async fn authorization_url_uses_bound_loopback_port_and_s256_with_two_scopes() {
    let oauth = DriveOAuth::new(CLIENT_ID).unwrap();
    assert_eq!(
        oauth.token_url.as_str(),
        "https://oauth2.googleapis.com/token"
    );
    let default = oauth.begin(DriveScope::default()).await.unwrap();
    let full = oauth.begin(DriveScope::FullDrive).await.unwrap();
    for (pending, scope, suffix) in [
        (&default, DriveScope::File, "drive.file"),
        (&full, DriveScope::FullDrive, "drive"),
    ] {
        let url = pending.authorization_url();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("accounts.google.com"));
        assert_eq!(url.path(), "/o/oauth2/v2/auth");
        let pairs: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs.len(), 9);
        assert!(!pairs.contains_key("client_secret"));
        assert_eq!(pairs["client_id"], CLIENT_ID);
        assert_eq!(
            pairs["scope"],
            format!("https://www.googleapis.com/auth/{suffix}")
        );
        assert_eq!(DriveScope::from_uri(&pairs["scope"]), Some(scope));
        assert_eq!(pairs["access_type"], "offline");
        assert_eq!(pairs["prompt"], "consent");
        assert_eq!(pairs["response_type"], "code");
        assert_eq!(pairs["code_challenge_method"], "S256");
        let port = pending.listener.local_addr().unwrap().port();
        assert_ne!(port, 0);
        assert_eq!(pairs["redirect_uri"], format!("http://127.0.0.1:{port}/"));
        timeout(
            Duration::from_secs(5),
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(pairs["state"].as_bytes())
                .unwrap()
                .len(),
            32
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&pending.verifier).unwrap().len(), 32);
        assert!(pairs["state"] != pending.verifier);
        assert_eq!(
            pairs["code_challenge"],
            URL_SAFE_NO_PAD.encode(digest(&SHA256, pending.verifier.as_bytes()))
        );
        assert!(!url.as_str().contains(&pending.verifier));
    }
    assert!(default.state != full.state && default.verifier != full.verifier);
}

#[tokio::test]
async fn code_exchange_retains_omitted_scope_and_sends_no_client_secret() {
    let (oauth, endpoint) = fixture(OAuthLimits::default()).await;
    let pending = oauth.begin(DriveScope::FullDrive).await.unwrap();
    let addr = pending.listener.local_addr().unwrap();
    let redirect_uri = pending.redirect_uri.clone();
    let verifier = pending.verifier.clone();
    let mut callback = Url::parse(&redirect_uri).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", CODE)
        .append_pair("state", &pending.state)
        .append_pair("scope", "ignored");
    let request = get(addr, &format!("/?{}", callback.query().unwrap()));
    let (tokens, ()) = bounded(pending.complete(), async {
        let reply = browser(addr, &request).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(reply.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(!reply.contains("synthetic") && !reply.contains("state="));
        let socket = token_request(&endpoint, &[
            ("grant_type", "authorization_code"), ("code", CODE),
            ("redirect_uri", &redirect_uri), ("code_verifier", &verifier),
        ]).await;
        token_reply(socket, r#"{"access_token":"synthetic-access=","refresh_token":"synthetic-refresh","expires_in":3600,"token_type":"Bearer"}"#).await;
    }).await;
    let tokens = tokens.unwrap();
    assert_eq!(tokens.scope, DriveScope::FullDrive);
    assert!(tokens.access_token == "synthetic-access=");
    assert!(tokens.refresh_token.as_deref() == Some("synthetic-refresh"));
    let ttl = tokens
        .expires_at
        .duration_since(SystemTime::now())
        .unwrap()
        .as_secs();
    assert!((3590..=3600).contains(&ttl));
}

#[tokio::test]
async fn ignores_an_invalid_local_request_before_accepting_the_authorized_callback() {
    let (oauth, endpoint) = fixture(OAuthLimits::default()).await;
    let scope = DriveScope::File;
    let pending = oauth.begin(scope).await.unwrap();
    let addr = pending.listener.local_addr().unwrap();
    let redirect_uri = pending.redirect_uri.clone();
    let verifier = pending.verifier.clone();
    let mut invalid = Url::parse(&redirect_uri).unwrap();
    invalid
        .query_pairs_mut()
        .append_pair("code", "forged")
        .append_pair("state", "wrong-state");
    let invalid_request = get(addr, &format!("/?{}", invalid.query().unwrap()));
    let mut valid = Url::parse(&redirect_uri).unwrap();
    valid
        .query_pairs_mut()
        .append_pair("code", CODE)
        .append_pair("state", &pending.state);
    let valid_request = get(addr, &format!("/?{}", valid.query().unwrap()));

    let (tokens, ()) = bounded(pending.complete(), async {
        let reply = browser(addr, &invalid_request).await;
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(!reply.contains("wrong-state") && !reply.contains("forged"));
        let reply = browser(addr, &valid_request).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        let socket = token_request(
            &endpoint,
            &[
                ("grant_type", "authorization_code"),
                ("code", CODE),
                ("redirect_uri", &redirect_uri),
                ("code_verifier", &verifier),
            ],
        )
        .await;
        let body = serde_json::json!({
            "access_token": "accepted", "expires_in": 60, "token_type": "Bearer",
            "scope": scope.as_str(),
        });
        token_reply(socket, &body.to_string()).await;
    })
    .await;
    let tokens = tokens.unwrap();
    assert_eq!(tokens.scope, scope);
    assert!(tokens.access_token == "accepted");
}

#[tokio::test]
async fn rejects_invalid_callbacks_without_reflecting_the_query() {
    let (oauth, _endpoint) = fixture(OAuthLimits {
        callback_timeout: Duration::from_millis(20),
        max_callback_bytes: 512,
        ..OAuthLimits::default()
    })
    .await;
    for (method, target, expected) in [
        ("GET", "/?code={marker}", OAuthError::CallbackTimeout),
        (
            "GET",
            "/?state={marker}&code=abc",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&%73tate={state}&code={marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code={marker}&code=duplicate",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code={marker}&error=denied",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&error=&error_description={marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&error={marker}&error=denied",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&error=access_denied&error_description={marker}",
            OAuthError::AuthorizationRejected,
        ),
        (
            "GET",
            "/?state={marker}&error=access_denied",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code=%zz{marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code=%0A{marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code={marker}#fragment",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/not-root/../?state={state}&code={marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "POST",
            "/?state={state}&code={marker}",
            OAuthError::CallbackTimeout,
        ),
        (
            "GET",
            "/?state={state}&code={marker}{oversize}",
            OAuthError::CallbackTimeout,
        ),
    ] {
        let pending = oauth.begin(DriveScope::default()).await.unwrap();
        let addr = pending.listener.local_addr().unwrap();
        let target = target
            .replace("{state}", &pending.state)
            .replace("{marker}", MARKER)
            .replace("{oversize}", &"a".repeat(512));
        let request = get(addr, &target).replacen("GET", method, 1);
        // Send only up to the cap so the fixture doesn't depend on TCP reset behavior on close.
        let (result, reply) = bounded(
            pending.complete(),
            browser(addr, &request[..request.len().min(512)]),
        )
        .await;
        safe_error(result.err().unwrap(), expected);
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(!reply.contains(MARKER));
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_callback_times_out() {
    let (oauth, _endpoint) = fixture(OAuthLimits::default()).await;
    let pending = oauth.begin(DriveScope::default()).await.unwrap();
    let _socket = TcpStream::connect(pending.listener.local_addr().unwrap())
        .await
        .unwrap();
    let start = Instant::now();
    let error = pending.complete().await.err().unwrap();
    assert_eq!(error, OAuthError::CallbackTimeout);
    assert!(start.elapsed() >= oauth.limits.callback_timeout);
}

#[tokio::test]
async fn refresh_preserves_or_rotates_token_without_sending_client_secret() {
    let (oauth, endpoint) = fixture(OAuthLimits::default()).await;
    assert_eq!(
        oauth.refresh("bad\nrefresh", DriveScope::File).await.err(),
        Some(OAuthError::InvalidRefreshToken)
    );
    let scope = DriveScope::FullDrive;
    for (body, expected) in [
        (
            serde_json::json!({ "access_token": "a", "expires_in": 10, "token_type": "bearer" }),
            REFRESH,
        ),
        (
            serde_json::json!({
                "access_token": "a", "expires_in": 10, "token_type": "Bearer",
                "refresh_token": "rotated", "scope": scope.as_str(),
            }),
            "rotated",
        ),
    ] {
        let (tokens, ()) = bounded(oauth.refresh(REFRESH, scope), async {
            let socket = token_request(
                &endpoint,
                &[("grant_type", "refresh_token"), ("refresh_token", REFRESH)],
            )
            .await;
            token_reply(socket, &body.to_string()).await;
        })
        .await;
        let tokens = tokens.unwrap();
        assert_eq!(tokens.scope, scope);
        assert!(tokens.access_token == "a" && tokens.refresh_token.as_deref() == Some(expected));
    }
}

#[tokio::test]
async fn token_errors_redact_bodies_reject_redirects_and_bound_chunked_responses() {
    let (oauth, endpoint) = fixture(OAuthLimits {
        max_token_bytes: 128,
        ..OAuthLimits::default()
    })
    .await;
    for (response, expected) in [
        (format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: /{MARKER}\r\nContent-Length: 0\r\n\r\n"), OAuthError::TokenStatus(StatusCode::TEMPORARY_REDIRECT)),
        (format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{MARKER}", MARKER.len()), OAuthError::TokenStatus(StatusCode::UNAUTHORIZED)),
        (format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{MARKER}", MARKER.len()), OAuthError::InvalidTokenResponse),
        ("HTTP/1.1 200 OK\r\nContent-Length: 129\r\n\r\n".to_owned(), OAuthError::TokenBodyTooLarge),
        (format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n80\r\n{}\r\n1\r\nx\r\n0\r\n\r\n", "x".repeat(128)), OAuthError::TokenBodyTooLarge),
    ] {
        let (result, ()) = bounded(oauth.refresh(REFRESH, DriveScope::File), async {
            let mut socket = token_request(&endpoint, &[("grant_type", "refresh_token"), ("refresh_token", REFRESH)]).await;
            socket.write_all(response.as_bytes()).await.unwrap();
        }).await;
        safe_error(result.err().unwrap(), expected);
    }
}

#[test]
fn rejects_broader_narrower_and_additional_token_scopes_without_disclosing_them() {
    let file = DriveScope::File.as_str();
    let full = DriveScope::FullDrive.as_str();
    let extra = format!("{file} {MARKER}");
    let padded = format!(" {file}");
    for (expected, returned) in [
        (DriveScope::File, full),
        (DriveScope::FullDrive, file),
        (DriveScope::File, extra.as_str()),
        (DriveScope::File, padded.as_str()),
        (DriveScope::File, ""),
    ] {
        let body = serde_json::json!({
            "access_token": "token", "expires_in": 3600, "token_type": "Bearer",
            "scope": returned,
        });
        let result = decode_tokens(&serde_json::to_vec(&body).unwrap(), expected);
        safe_error(result.err().unwrap(), OAuthError::ScopeMismatch);
    }
}

#[test]
fn rejects_invalid_client_id_and_token_fields() {
    for id in [
        "",
        ".apps.googleusercontent.com",
        "x@.apps.googleusercontent.com",
        " x.apps.googleusercontent.com",
        "x.apps.googleusercontent.com.evil",
        "not-a-google-id",
    ] {
        assert_eq!(DriveOAuth::new(id).err(), Some(OAuthError::InvalidClientId));
    }
    for (key, value) in [
        ("access_token", serde_json::json!("")),
        ("access_token", serde_json::json!("bad=token")),
        ("access_token", serde_json::json!("bad\nheader")),
        ("refresh_token", serde_json::json!("")),
        ("refresh_token", serde_json::Value::Null),
        ("scope", serde_json::Value::Null),
        ("token_type", serde_json::json!("NotBearer")),
        ("expires_in", serde_json::json!(0)),
        ("expires_in", serde_json::json!("3600")),
        ("expires_in", serde_json::json!(u64::MAX)),
    ] {
        let mut body = serde_json::json!({ "access_token": "token", "expires_in": 3600, "token_type": "Bearer" });
        body[key] = value;
        assert_eq!(
            decode_tokens(&serde_json::to_vec(&body).unwrap(), DriveScope::File).err(),
            Some(OAuthError::InvalidTokenResponse)
        );
    }
}
