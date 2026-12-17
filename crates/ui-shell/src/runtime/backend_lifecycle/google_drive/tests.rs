use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tokio::sync::Notify;

const ID: &str = "google-drive:0123456789abcdef0123456789abcdef";
const ACCESS: &str = "test-access";
const REFRESH: &str = "test-refresh";
const ROTATED: &str = "test-rotated";
const SCOPE: DriveScope = DriveScope::File;

#[derive(Default)]
struct FakeStore {
    values: Mutex<HashMap<String, (String, String)>>,
    writes: AtomicUsize,
    fail_save: AtomicBool,
    fail_delete: AtomicBool,
    block_publish_at: Mutex<Option<PathBuf>>,
}

fn credential_failure() -> CredentialError {
    // Unsafe store diagnostics must never escape the runtime boundary.
    CredentialError::StoreUnavailable {
        message: REFRESH.into(),
    }
}

impl OAuthSecretStore<GoogleDriveSecret> for FakeStore {
    fn load(&self, id: &str) -> Result<GoogleDriveSecret, CredentialError> {
        let (token, grant) = self
            .values
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(credential_failure)?;
        Ok(GoogleDriveSecret::new(token, grant))
    }

    fn save(&self, id: &str, secret: GoogleDriveSecret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.values
            .lock()
            .unwrap()
            .insert(id.into(), secret.into_parts());
        if let Some(path) = self.block_publish_at.lock().unwrap().take() {
            std::fs::create_dir(path).unwrap();
        }
        // A store might report an error after partially committing the write.
        if self.fail_save.load(Ordering::Relaxed) {
            return Err(credential_failure());
        }
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<(), CredentialError> {
        if self.fail_delete.load(Ordering::Relaxed) {
            return Err(credential_failure());
        }
        self.values.lock().unwrap().remove(id);
        Ok(())
    }
}

type RefreshReply = (&'static str, Result<OAuthTokens, OAuthError>);

#[derive(Clone, Default)]
struct FakeRefresh {
    replies: Arc<Mutex<VecDeque<RefreshReply>>>,
    gate: Option<Arc<(Notify, Notify)>>,
}

impl FakeRefresh {
    fn with_replies(replies: impl Into<VecDeque<RefreshReply>>) -> Self {
        Self {
            replies: Arc::new(Mutex::new(replies.into())),
            gate: None,
        }
    }
}

impl DriveRefresh for FakeRefresh {
    async fn refresh(
        &self,
        refresh_token: &str,
        grant: DriveScope,
    ) -> Result<OAuthTokens, OAuthError> {
        assert_eq!(grant, SCOPE);
        let (expected, reply) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected refresh");
        assert!(refresh_token == expected, "wrong refresh token");
        if let Some(gate) = &self.gate {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        reply
    }
}

fn fake_tokens(refresh_token: Option<&str>, scope: DriveScope) -> OAuthTokens {
    OAuthTokens {
        access_token: ACCESS.into(),
        refresh_token: refresh_token.map(str::to_owned),
        expires_at: SystemTime::now() + StdDuration::from_secs(3600),
        scope,
    }
}

fn test_runtime() -> (tempfile::TempDir, Arc<AppRuntime>, Arc<FakeStore>) {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeStore::default());
    let runtime = AppRuntime::initialize_with_oauth_stores(
        Some(temp.path()),
        None,
        store.clone(),
        Arc::new(CredentialManager::new()),
        Arc::new(CredentialManager::new()),
    );
    (temp, runtime, store)
}

fn seed_secret(store: &FakeStore, grant: &str) {
    store
        .values
        .lock()
        .unwrap()
        .insert(ID.into(), (REFRESH.into(), grant.into()));
}

fn provider(runtime: &AppRuntime, refresher: FakeRefresh) -> DriveTokenProvider<FakeRefresh> {
    DriveTokenProvider::new(
        DriveRefreshSession {
            refresher,
            grant: SCOPE,
        },
        Arc::clone(&runtime.drive_secrets),
        runtime.cloud_accounts_path(),
        ID.into(),
        None,
    )
}

const DRIVE_FILES: &str = "/drive/v3/files";
const DRIVE_UPLOAD: &str = "/upload/drive/v3/files";
const DRIVE_PAYLOAD: &[u8] = b"replacement bytes";

struct DriveRelayFixture {
    _temp: tempfile::TempDir,
    runtime: Arc<AppRuntime>,
    listener: tokio::net::TcpListener,
    root: String,
    source: PathBuf,
    destination: String,
}

mod account_lifecycle;
mod cross_drive_move;
mod drive_operations;
mod drive_to_local_move;
mod folder_copy;
mod oauth;

async fn register_loopback_drive(
    runtime: &AppRuntime,
    id: &str,
) -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let backend_id = BackendId(id.into());
    let client = DriveClient::with_loopback(
        ACCESS,
        DriveLimits::default(),
        listener.local_addr().unwrap(),
    )
    .unwrap();
    let location = runtime.register_remote_backend(
        backend_id.clone(),
        "Loopback Drive".into(),
        StableId("root".into()),
        VolumeKind::OtherNetwork,
        Arc::new(GoogleDriveAdapter::new(client, backend_id)),
    );
    (listener, location.path)
}

impl DriveRelayFixture {
    async fn new() -> Self {
        let (temp, runtime, _store) = test_runtime();
        let (listener, root) = register_loopback_drive(&runtime, ID).await;
        let source = temp.path().join("source.bin");
        std::fs::write(&source, DRIVE_PAYLOAD).unwrap();
        let destination = Path::new(&root)
            .join("target.bin")
            .to_string_lossy()
            .into_owned();
        Self {
            _temp: temp,
            runtime,
            listener,
            root,
            source,
            destination,
        }
    }

    async fn get(&self, route: &str, body: &str) {
        assert!(
            drive_exchange(&self.listener, "GET", route, "", body.as_bytes())
                .await
                .is_empty()
        );
    }
}

async fn drive_exchange(
    listener: &tokio::net::TcpListener,
    method: &str,
    route: &str,
    extra_headers: &str,
    response: &[u8],
) -> Vec<u8> {
    let (socket, body) = drive_request(listener, method, route).await;
    drive_reply(socket, "200 OK", extra_headers, response).await;
    body
}

/// Read one request. A path with no query only pins the endpoint.
async fn drive_request(
    listener: &tokio::net::TcpListener,
    method: &str,
    route: &str,
) -> (tokio::net::TcpStream, Vec<u8>) {
    let (socket, actual_method, target, body) = read_drive_request(listener).await;
    assert_eq!(actual_method, method);
    if route.contains('?') {
        assert_eq!(target, route);
    } else {
        assert_eq!(target.split('?').next(), Some(route));
    }
    (socket, body)
}

async fn read_drive_request(
    listener: &tokio::net::TcpListener,
) -> (tokio::net::TcpStream, String, String, Vec<u8>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let target = parts.next().unwrap().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (header, value) = line.split_once(':').unwrap();
        if header.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (socket.into_inner(), method, target, body)
}

async fn drive_reply(
    mut socket: tokio::net::TcpStream,
    status: &str,
    extra_headers: &str,
    response: &[u8],
) {
    use tokio::io::AsyncWriteExt;
    let headers = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n",
        response.len()
    );
    socket.write_all(headers.as_bytes()).await.unwrap();
    socket.write_all(response).await.unwrap();
}

async fn bounded_download<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(StdDuration::from_secs(8), future)
        .await
        .expect("Drive Move loopback timed out")
}
