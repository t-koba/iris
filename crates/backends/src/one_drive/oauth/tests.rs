use super::*;
use crate::desktop_oauth::test_support::{bounded, browser, get, token_reply, token_request};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::StatusCode;
use ring::digest::{digest, SHA256};
use std::{collections::HashMap, net::Ipv4Addr, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const CLIENT_ID: &str = "01234567-89ab-4cde-8123-456789abcdef";
const EXPECTED_SCOPE: &str = "Files.ReadWrite offline_access";
const SHAREPOINT_SCOPE: &str = "Sites.Read.All Files.ReadWrite offline_access";
const REFRESH: &str = "synthetic+/=&%refresh";
const MARKER: &str = "synthetic-do-not-disclose";

async fn token_fixture(limits: OAuthLimits) -> (DesktopOAuth, TcpListener) {
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/token", endpoint.local_addr().unwrap());
    let inner = build_client(
        CLIENT_ID,
        limits,
        &url,
        Client::builder().no_proxy().pool_max_idle_per_host(0),
    )
    .unwrap();
    (inner, endpoint)
}

async fn fixture(limits: OAuthLimits) -> (OneDriveOAuth, TcpListener) {
    let (inner, endpoint) = token_fixture(limits).await;
    (OneDriveOAuth { inner }, endpoint)
}

fn check_error(error: OAuthError, expected: OAuthErrorKind) {
    assert_eq!(error.kind(), &expected);
    assert!(error.to_string().contains("Microsoft OAuth"));
    assert!(!format!("{error} {error:?}").contains(MARKER));
    assert!(std::error::Error::source(&error).is_none());
}

#[tokio::test]
async fn common_authorization_url_uses_localhost_and_independent_pkce_and_state() {
    let oauth = OneDriveOAuth::new(CLIENT_ID).unwrap();
    assert_eq!(
        oauth.inner.token_url.as_str(),
        "https://login.microsoftonline.com/common/oauth2/v2.0/token"
    );
    let first = oauth.begin().await.unwrap();
    let second = oauth.begin().await.unwrap();
    for pending in [&first, &second] {
        let url = pending.authorization_url();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("login.microsoftonline.com"));
        assert_eq!(url.path(), "/common/oauth2/v2.0/authorize");
        let params: HashMap<_, _> = url.query_pairs().collect();
        let addr = pending.callback.listener.local_addr().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0);
        assert_eq!(params.len(), 8);
        assert_eq!(params["client_id"], CLIENT_ID);
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["response_mode"], "query");
        assert_eq!(
            params["redirect_uri"],
            format!("http://localhost:{}/", addr.port())
        );
        assert_eq!(params["scope"], EXPECTED_SCOPE);
        assert_eq!(params["code_challenge_method"], "S256");
        let verifier = &pending.callback.verifier;
        assert_eq!(
            params["code_challenge"],
            URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()))
        );
        assert_eq!(params["state"], pending.callback.state);
        assert_ne!(params["state"].as_ref(), verifier);
        for secret in [params["state"].as_ref(), verifier.as_str()] {
            assert_eq!(URL_SAFE_NO_PAD.decode(secret).unwrap().len(), 32);
        }
        assert!(!url.as_str().contains(verifier));
    }
    assert_ne!(first.callback.state, second.callback.state);
    assert_ne!(first.callback.verifier, second.callback.verifier);
}

#[tokio::test]
async fn sharepoint_authorization_and_token_endpoints_use_organizations() {
    let oauth = SharePointOAuth::new(CLIENT_ID).unwrap();
    assert_eq!(
        oauth.inner.token_url.as_str(),
        "https://login.microsoftonline.com/organizations/oauth2/v2.0/token"
    );
    let pending = oauth.begin().await.unwrap();
    let url = pending.authorization_url();
    let mut endpoint = url.clone();
    endpoint.set_query(None);
    assert_eq!(
        endpoint.as_str(),
        "https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize"
    );
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params.len(), 8);
    assert_eq!(params["scope"], SHAREPOINT_SCOPE);
}

#[tokio::test]
async fn validates_callback_and_graph_grants_during_code_exchange() {
    let (inner, endpoint) = token_fixture(OAuthLimits::default()).await;
    let one_drive = OneDriveOAuth {
        inner: inner.clone(),
    };
    let sharepoint = SharePointOAuth { inner };
    for (pending, requested, granted, accepted) in [
        (
            one_drive.begin().await.unwrap(),
            EXPECTED_SCOPE,
            Some("https://graph.microsoft.com/Files.ReadWrite"),
            true,
        ),
        (
            one_drive.begin().await.unwrap(),
            EXPECTED_SCOPE,
            Some("Files.ReadWrite Sites.Read.All User.Read"),
            true,
        ),
        (
            sharepoint.begin().await.unwrap(),
            SHAREPOINT_SCOPE,
            Some("Files.ReadWrite https://graph.microsoft.com/Sites.Read.All User.Read"),
            true,
        ),
        (
            sharepoint.begin().await.unwrap(),
            SHAREPOINT_SCOPE,
            None,
            false,
        ),
    ] {
        let addr = pending.callback.listener.local_addr().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        let host = format!("localhost:{}", addr.port());
        let redirect = format!("http://{host}/");
        let verifier = pending.callback.verifier.clone();
        let code = "synthetic+/=&%code";
        let mut callback = Url::parse(&redirect).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("code", code)
            .append_pair("state", &pending.callback.state);
        let (result, ()) = bounded(pending.complete(), async {
            let wrong = get(&host, &format!("/?state=wrong&code={MARKER}"));
            let rejected = browser(addr, &wrong).await;
            assert!(rejected.starts_with("HTTP/1.1 400 Bad Request\r\n"));
            assert!(!rejected.contains(MARKER));
            let accepted = browser(
                addr,
                &get(&host, &format!("/?{}", callback.query().unwrap())),
            )
            .await;
            assert!(accepted.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(accepted.contains("Referrer-Policy: no-referrer\r\n"));
            assert!(!accepted.contains("synthetic") && !accepted.contains("state="));
            let socket = token_request(
                &endpoint,
                CLIENT_ID,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", &verifier),
                    ("redirect_uri", &redirect),
                    ("scope", requested),
                ],
            )
            .await;
            reply_with_grant(socket, granted, Some("synthetic-refresh")).await;
        })
        .await;
        if accepted {
            let tokens = result.unwrap();
            assert_eq!(tokens.access_token, "synthetic-access");
            assert_eq!(tokens.refresh_token.as_deref(), Some("synthetic-refresh"));
        } else {
            check_error(result.err().unwrap(), OAuthErrorKind::ScopeMismatch);
        }
    }
}

async fn reply_with_grant(socket: TcpStream, scope: Option<&str>, refresh: Option<&str>) {
    let mut body = serde_json::json!({
        "access_token": "synthetic-access", "expires_in": 3600, "token_type": "Bearer",
    });
    if let Some(scope) = scope {
        body["scope"] = scope.into();
    }
    if let Some(refresh) = refresh {
        body["refresh_token"] = refresh.into();
    }
    token_reply(socket, &body.to_string()).await;
}

#[tokio::test]
async fn consent_denial_with_matching_state_ends_the_attempt_without_disclosure() {
    let (oauth, _endpoint) = fixture(OAuthLimits::default()).await;
    let pending = oauth.begin().await.unwrap();
    let addr = pending.callback.listener.local_addr().unwrap();
    let request = get(
        format!("localhost:{}", addr.port()),
        &format!(
            "/?state={}&error=access_denied&error_description={MARKER}",
            pending.callback.state
        ),
    );
    let (result, reply) = bounded(pending.complete(), browser(addr, &request)).await;
    assert!(reply.starts_with("HTTP/1.1 400 Bad Request\r\n"));
    assert!(!reply.contains(MARKER));
    check_error(result.err().unwrap(), OAuthErrorKind::AuthorizationRejected);
}

#[tokio::test]
async fn cancel_during_callback_wait_closes_the_listener() {
    let (oauth, _endpoint) = fixture(OAuthLimits::default()).await;
    let mut pending = oauth.begin().await.unwrap();
    let (start, started) = oneshot::channel();
    let (drop, dropped) = oneshot::channel();
    pending.callback.listener.start_probe = Some(start);
    pending.callback.listener.drop_probe = Some(drop);
    let task = tokio::spawn(pending.complete());
    timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    timeout(Duration::from_secs(5), dropped)
        .await
        .unwrap()
        .unwrap();
}

async fn refresh_request(endpoint: &TcpListener, token: &str, scope: &str) -> TcpStream {
    token_request(
        endpoint,
        CLIENT_ID,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("scope", scope),
        ],
    )
    .await
}

#[tokio::test]
async fn refresh_uses_the_rotated_token_and_retains_it_when_omitted() {
    let (oauth, endpoint) = fixture(OAuthLimits::default()).await;
    let mut token = REFRESH.to_owned();
    for (scope, rotation) in [
        (
            Some("offline_access Files.ReadWrite https://graph.microsoft.com/Sites.Read.All"),
            Some("rotated"),
        ),
        (None, None),
    ] {
        let (result, ()) = bounded(oauth.refresh(&token), async {
            let socket = refresh_request(&endpoint, &token, EXPECTED_SCOPE).await;
            reply_with_grant(socket, scope, rotation).await;
        })
        .await;
        let tokens = result.unwrap();
        assert_eq!(tokens.access_token, "synthetic-access");
        token = tokens.refresh_token.unwrap();
        assert_eq!(token, "rotated");
    }
}

#[tokio::test]
async fn token_status_redirect_invalid_json_and_size_failures_are_sanitized() {
    use OAuthErrorKind::*;
    let (oauth, endpoint) = fixture(OAuthLimits {
        max_token_bytes: 128,
        ..OAuthLimits::default()
    })
    .await;
    for (response, expected) in [
        (format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{MARKER}", MARKER.len()), TokenStatus(StatusCode::BAD_REQUEST)),
        (format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: /{MARKER}\r\nContent-Length: 0\r\n\r\n"), TokenStatus(StatusCode::TEMPORARY_REDIRECT)),
        (format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{MARKER}", MARKER.len()), InvalidTokenResponse),
        (format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n81\r\n{}\r\n0\r\n\r\n", "x".repeat(129)), TokenBodyTooLarge),
    ] {
        let (result, ()) = bounded(oauth.refresh(REFRESH), async {
            refresh_request(&endpoint, REFRESH, EXPECTED_SCOPE).await.write_all(response.as_bytes()).await.unwrap();
        }).await;
        check_error(result.err().unwrap(), expected);
    }
}

#[tokio::test]
async fn refuses_missing_malformed_or_wrong_resource_graph_permissions() {
    let (oauth, endpoint) = fixture(OAuthLimits::default()).await;
    for scope in [
        "",
        "offline_access",
        "Files.Read",
        "Files.ReadWrite.All",
        "files.readwrite",
        "https://example.invalid/Files.ReadWrite",
        "Files.ReadWrite Files.ReadWrite",
        "Files.ReadWrite User.Read User.Read",
        " Files.ReadWrite",
        "Files.ReadWrite https://example.invalid/Sites.Read.All",
        "Files.ReadWrite api://other-app/User.Read",
        &format!("Files.ReadWrite {MARKER}/invalid"),
    ] {
        let (result, ()) = bounded(oauth.refresh(REFRESH), async {
            let socket = refresh_request(&endpoint, REFRESH, EXPECTED_SCOPE).await;
            reply_with_grant(socket, Some(scope), None).await;
        })
        .await;
        let error = result
            .err()
            .unwrap_or_else(|| panic!("accepted invalid scope {scope:?}"));
        check_error(error, OAuthErrorKind::ScopeMismatch);
    }
}

#[tokio::test]
async fn sharepoint_refresh_accepts_graph_supersets_and_rotates_tokens() {
    let (inner, endpoint) = token_fixture(OAuthLimits::default()).await;
    let oauth = SharePointOAuth { inner };
    let mut token = REFRESH.to_owned();
    for (scope, rotation) in [
        (
            concat!(
                "https://graph.microsoft.com/Sites.Read.All ",
                "https://graph.microsoft.com/Files.ReadWrite ",
                "https://graph.microsoft.com/Sites.ReadWrite.All",
            ),
            Some("rotated"),
        ),
        (
            "offline_access Files.ReadWrite Sites.Read.All Files.ReadWrite.All",
            None,
        ),
    ] {
        let (result, ()) = bounded(oauth.refresh(&token), async {
            let socket = refresh_request(&endpoint, &token, SHAREPOINT_SCOPE).await;
            reply_with_grant(socket, Some(scope), rotation).await;
        })
        .await;
        token = result.unwrap().refresh_token.unwrap();
        assert_eq!(token, "rotated");
    }

    for scope in [
        None,
        Some("Files.ReadWrite offline_access"),
        Some("Sites.Read.All offline_access"),
        Some("Sites.Read.All Files.ReadWrite https://graph.microsoft.com/Sites.Read.All"),
        Some("Sites.Read.All Files.ReadWrite Files.ReadWrite"),
        Some(&format!(
            "Sites.Read.All Files.ReadWrite https://example.invalid/{MARKER}"
        )),
        Some("Sites.Read.All Files.ReadWrite api://example/User.Read"),
        Some("Sites.Read.All Files.ReadWrite https://graph.microsoft.com/Sites.Read.All?x"),
        Some("Sites.Read.All Files.ReadWrite https://graph.microsoft.com//User.Read"),
        Some("Sites.Read.All Files.ReadWrite https://graph.microsoft.com/offline_access"),
        Some("Sites.Read.All Files.ReadWrite offline_access offline_access"),
        Some("Sites.Read.All  Files.ReadWrite"),
    ] {
        let (result, ()) = bounded(oauth.refresh(&token), async {
            let socket = refresh_request(&endpoint, &token, SHAREPOINT_SCOPE).await;
            reply_with_grant(socket, scope, None).await;
        })
        .await;
        check_error(result.err().unwrap(), OAuthErrorKind::ScopeMismatch);
    }
}

#[test]
fn client_id_requires_a_bare_application_guid() {
    for id in [
        "",
        "secret",
        "0123456789ab4cde8123456789abcdef",
        "01234567-89ab-4cde-8123-456789abcdeg",
        "{01234567-89ab-4cde-8123-456789abcdef}",
        " 01234567-89ab-4cde-8123-456789abcdef",
    ] {
        check_error(
            OneDriveOAuth::new(id).err().unwrap(),
            OAuthErrorKind::InvalidClientId,
        );
    }
    assert!(OneDriveOAuth::new(&CLIENT_ID.to_uppercase()).is_ok());
}
