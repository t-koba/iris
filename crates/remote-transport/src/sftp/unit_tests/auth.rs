//! SSH authentication behaviour.

use super::prelude::*;
use super::support::*;
#[cfg(any(unix, windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn default_key_auth_uses_the_configured_passphrase() {
    let passphrase = "synthetic-default-key-passphrase";
    let key = russh::keys::PrivateKey::new(
        russh::keys::ssh_key::private::KeypairData::Ed25519(
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[0x5a; 32]),
        ),
        "synthetic-test-key",
    )
    .expect("synthetic private key");
    let encrypted = key
        .encrypt_with(
            russh::keys::ssh_key::Cipher::Aes256Ctr,
            russh::keys::ssh_key::Kdf::Bcrypt {
                salt: vec![7; 16],
                rounds: 1,
            },
            0x1234_5678,
            passphrase,
        )
        .expect("encrypt synthetic key");
    let temp = tempfile::tempdir().expect("temporary key directory");
    let path = temp.path().join("id_ed25519");
    encrypted
        .write_openssh_file(&path, russh::keys::ssh_key::LineEnding::LF)
        .expect("write encrypted key");
    let options = SftpConnectionOptions {
        setup_timeout: SftpConnectionOptions::DEFAULT_SETUP_TIMEOUT,
        host: "localhost".into(),
        port: 22,
        username: "synthetic-user".into(),
        auth: SshAuthKind::DefaultKey,
        identity_file: String::new(),
        password: passphrase.into(),
    };

    let mut without_passphrase = options.clone();
    without_passphrase.password.clear();
    assert!(russh::keys::load_secret_key(&path, key_passphrase(&without_passphrase)).is_err());
    assert!(russh::keys::load_secret_key(&path, Some("wrong-passphrase")).is_err());
    assert!(russh::keys::load_secret_key(&path, key_passphrase(&options)).is_ok());
    assert!(!format!("{options:?}").contains(passphrase));
}

fn synthetic_ed25519(seed_byte: u8, comment: &str) -> russh::keys::PrivateKey {
    russh::keys::PrivateKey::new(
        russh::keys::ssh_key::private::KeypairData::Ed25519(
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed_byte; 32]),
        ),
        comment,
    )
    .expect("synthetic ed25519 key")
}

#[derive(Clone)]
struct LoopbackSshHandler {
    expected_user: String,
    expected_key: russh::keys::ssh_key::PublicKey,
    offered: Arc<std::sync::atomic::AtomicUsize>,
    verified: Arc<std::sync::atomic::AtomicUsize>,
    password: Arc<std::sync::atomic::AtomicUsize>,
    sftp: MemorySftpServer,
    channels: Arc<TokioMutex<HashMap<russh::ChannelId, russh::Channel<russh::server::Msg>>>>,
}

impl russh::server::Handler for LoopbackSshHandler {
    type Error = SftpHandlerError;

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        _offer: russh::server::PublicKeyOffer<'_>,
    ) -> Result<russh::server::Auth, Self::Error> {
        self.offered
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(russh::server::Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<russh::server::Auth, Self::Error> {
        self.verified
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Comments are not part of key identity; compare key material only.
        if user == self.expected_user && key.public_key.key_data() == self.expected_key.key_data() {
            Ok(russh::server::Auth::Accept)
        } else {
            Ok(russh::server::Auth::reject())
        }
    }

    async fn auth_password(
        &mut self,
        _user: &str,
        _password: &str,
    ) -> Result<russh::server::Auth, Self::Error> {
        self.password
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(russh::server::Auth::reject())
    }

    async fn channel_open_session(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: russh::ChannelId,
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        session.close(channel)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: russh::ChannelId,
        name: &str,
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let channel = self
            .channels
            .lock()
            .await
            .remove(&channel_id)
            .expect("sftp channel must be tracked");
        session.channel_success(channel_id)?;
        let sftp = self.sftp.clone();
        tokio::spawn(async move {
            russh_sftp::server::run(channel.into_stream(), sftp).await;
        });
        Ok(())
    }
}

async fn start_loopback_ssh(
    host_key: russh::keys::PrivateKey,
    handler: LoopbackSshHandler,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback SSH");
    let port = listener.local_addr().expect("loopback port").port();
    let mut server_config = russh::server::Config::default();
    server_config.auth_rejection_time = Duration::ZERO;
    server_config.auth_rejection_time_initial = Some(Duration::ZERO);
    server_config.keys = vec![host_key];
    let config = Arc::new(server_config);
    let task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let config = Arc::clone(&config);
            let handler = handler.clone();
            tokio::spawn(async move {
                if let Ok(session) = russh::server::run_stream(config, socket, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    (port, task)
}

/// Synthetic trust/authentication regression through the real SFTP client
/// boundary: `SftpClient::connect_with_paths` shares the exact production
/// path used by `SftpClient::connect` (`connect` delegates to it with
/// `None` overrides). Isolated temp paths stand in for `known_hosts` and
/// `~/.ssh` without touching process-global `HOME` or real known hosts.
#[tokio::test]
async fn sftp_connect_enforces_known_hosts_before_auth_and_default_key_passphrase() {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;

    let passphrase = "synthetic-loopback-passphrase";
    let client_key = synthetic_ed25519(0x33, "synthetic-client");
    let client_public = client_key.public_key().clone();
    let host_key = synthetic_ed25519(0x11, "synthetic-host");
    let host_public = host_key.public_key().clone();
    let other_host_key = synthetic_ed25519(0x77, "synthetic-other-host");
    let other_public = other_host_key.public_key().clone();

    // Isolated `~/.ssh` containing only the encrypted synthetic default key.
    let home = tempfile::tempdir().expect("isolated home");
    let ssh_dir = home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).expect("isolated .ssh");
    client_key
        .encrypt_with(
            russh::keys::ssh_key::Cipher::Aes256Ctr,
            russh::keys::ssh_key::Kdf::Bcrypt {
                salt: vec![7; 16],
                rounds: 1,
            },
            0x1234_5678,
            passphrase,
        )
        .expect("encrypt synthetic client key")
        .write_openssh_file(
            ssh_dir.join("id_ed25519"),
            russh::keys::ssh_key::LineEnding::LF,
        )
        .expect("write synthetic client key");

    // Reuse the protocol fixture backend for SFTP reads/paging/cleanup.
    let sftp_backend = MemorySftpServer::default();
    sftp_backend
        .files
        .lock()
        .await
        .insert("/root/hello".into(), b"hello-loopback".to_vec());

    let offered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let verified = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let password = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = LoopbackSshHandler {
        expected_user: "synthetic-user".into(),
        expected_key: client_public,
        offered: Arc::clone(&offered),
        verified: Arc::clone(&verified),
        password: Arc::clone(&password),
        sftp: sftp_backend.clone(),
        channels: Arc::new(TokioMutex::new(HashMap::new())),
    };
    let (port, server_task) = start_loopback_ssh(host_key, handler).await;

    let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
    let known_good = known_hosts_dir.path().join("known_hosts_good");
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, &host_public, &known_good)
        .expect("record synthetic host key");
    let known_empty = known_hosts_dir.path().join("known_hosts_empty");
    std::fs::write(&known_empty, b"").expect("empty known_hosts");
    let known_wrong = known_hosts_dir.path().join("known_hosts_wrong");
    russh::keys::known_hosts::learn_known_hosts_path(
        "127.0.0.1",
        port,
        &other_public,
        &known_wrong,
    )
    .expect("record mismatched host key");

    let options_with = |password_value: &str| SftpConnectionOptions {
        setup_timeout: Duration::from_secs(10),
        host: "127.0.0.1".into(),
        port,
        username: "synthetic-user".into(),
        auth: SshAuthKind::DefaultKey,
        identity_file: String::new(),
        password: password_value.into(),
    };
    let reset_probes = || {
        offered.store(0, Ordering::Relaxed);
        verified.store(0, Ordering::Relaxed);
        password.store(0, Ordering::Relaxed);
    };
    let probe_counts = || {
        (
            offered.load(Ordering::Relaxed),
            verified.load(Ordering::Relaxed),
            password.load(Ordering::Relaxed),
        )
    };
    // A TCP endpoint may accept without ever sending its SSH banner.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stalled = options_with("");
    stalled.port = silent.local_addr().unwrap().port();
    stalled.setup_timeout = Duration::from_millis(50);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), SftpClient::connect(&stalled))
            .await
            .expect("silent server kept login pending")
            .err()
            .as_deref(),
        Some("SFTP connection timed out")
    );

    async fn bounded_connect(
        options: &SftpConnectionOptions,
        known_hosts: &Path,
        home: &Path,
    ) -> Result<SftpClient, String> {
        SftpClient::connect_with_paths(options, Some(known_hosts), Some(home)).await
    }

    // Matching host key proceeds to the intended public-key path and
    // completes SFTP initialization (canonicalize, paged list, read).
    reset_probes();
    let client = bounded_connect(&options_with(passphrase), &known_good, home.path())
        .await
        .expect("matching known host proceeds to authentication");
    assert!(
        verified.load(Ordering::Relaxed) >= 1,
        "matching host must reach public-key authentication"
    );
    assert_eq!(password.load(Ordering::Relaxed), 0);
    assert_eq!(
        client
            .canonicalize("/root/hello")
            .await
            .expect("canonicalize over loopback SFTP")
            .as_str(),
        "/root/hello"
    );
    let mut cursor = client.open_dir("/root").await.expect("open loopback dir");
    let page = cursor
        .next_page(NonZeroUsize::new(8).expect("page limit"))
        .await
        .expect("paged read over loopback SFTP")
        .expect("one directory page");
    assert!(page.iter().any(|entry| entry.name == "hello"));
    cursor.close().await.expect("close loopback dir");
    let mut reader = client
        .open_read("/root/hello", 0, None)
        .await
        .expect("open loopback file");
    let mut contents = Vec::new();
    reader
        .read_to_end(&mut contents)
        .await
        .expect("read loopback file");
    assert_eq!(contents, b"hello-loopback");

    // Unknown host key is rejected before the server sees credentials.
    // `check_known_hosts_path` reports no match as `Ok(false)`, which russh
    // surfaces as "Unknown server key" without contacting authentication.
    reset_probes();
    let error = match bounded_connect(&options_with(passphrase), &known_empty, home.path()).await {
        Err(error) => error,
        Ok(_) => panic!("unknown host key must be rejected"),
    };
    assert!(
        error.contains("Unknown server key") || error.contains("known_hosts"),
        "{error}"
    );
    assert_eq!(probe_counts(), (0, 0, 0));

    // Mismatched host key is rejected before the server sees credentials.
    reset_probes();
    let error = match bounded_connect(&options_with(passphrase), &known_wrong, home.path()).await {
        Err(error) => error,
        Ok(_) => panic!("mismatched host key must be rejected"),
    };
    assert!(error.contains("known_hosts"), "{error}");
    assert_eq!(probe_counts(), (0, 0, 0));

    // Encrypted default key refuses a wrong passphrase without contacting auth.
    reset_probes();
    let error =
        match bounded_connect(&options_with("wrong-passphrase"), &known_good, home.path()).await {
            Err(error) => error,
            Ok(_) => panic!("wrong passphrase must fail"),
        };
    assert!(error.contains("failed to load SSH key"), "{error}");
    assert_eq!(probe_counts(), (0, 0, 0));

    // Encrypted default key refuses a missing passphrase without contacting auth.
    reset_probes();
    let error = match bounded_connect(&options_with(""), &known_good, home.path()).await {
        Err(error) => error,
        Ok(_) => panic!("missing passphrase must fail"),
    };
    assert!(error.contains("failed to load SSH key"), "{error}");
    assert_eq!(probe_counts(), (0, 0, 0));

    server_task.abort();
}

#[tokio::test]
async fn mapped_move_binds_parallel_readback_before_payload() {
    use iris_core_domain::types::read_handle::{compare_readback, StageReadback};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ExpectedReadback(Vec<u8>);

    #[async_trait::async_trait]
    impl StageReadback for ExpectedReadback {
        async fn verify(
            &mut self,
            _stage: &tokio::fs::File,
            stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
        ) -> std::io::Result<()> {
            compare_readback(self.0.as_slice(), self.0.len() as u64, stream).await
        }
    }

    let client_key = synthetic_ed25519(0x35, "synthetic-client");
    let host_key = synthetic_ed25519(0x15, "synthetic-host");
    let stage_file = tempfile::NamedTempFile::new().expect("temporary stage");
    let opened = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let stale_reads = Arc::new(AtomicUsize::new(2));
    let handler = LoopbackSshHandler {
        expected_user: "synthetic-user".into(),
        expected_key: client_key.public_key().clone(),
        offered: Arc::new(AtomicUsize::new(0)),
        verified: Arc::new(AtomicUsize::new(0)),
        password: Arc::new(AtomicUsize::new(0)),
        sftp: MemorySftpServer::staged(
            stage_file.path().to_owned(),
            Arc::clone(&opened),
            Arc::clone(&closed),
        )
        .with_stale_reads(Arc::clone(&stale_reads)),
        channels: Arc::new(TokioMutex::new(HashMap::new())),
    };
    let (port, server_task) = start_loopback_ssh(host_key.clone(), handler).await;
    let known_hosts = tempfile::tempdir().expect("known_hosts directory");
    let known_hosts_path = known_hosts.path().join("known_hosts");
    russh::keys::known_hosts::learn_known_hosts_path(
        "127.0.0.1",
        port,
        host_key.public_key(),
        &known_hosts_path,
    )
    .expect("record synthetic host key");
    let home = tempfile::tempdir().expect("isolated home");
    let ssh_dir = home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).expect("isolated .ssh");
    client_key
        .write_openssh_file(
            ssh_dir.join("id_ed25519"),
            russh::keys::ssh_key::LineEnding::LF,
        )
        .expect("write synthetic client key");
    let options = SftpConnectionOptions {
        setup_timeout: Duration::from_secs(5),
        host: "127.0.0.1".into(),
        port,
        username: "synthetic-user".into(),
        auth: SshAuthKind::DefaultKey,
        identity_file: String::new(),
        password: String::new(),
    };
    let client =
        SftpClient::connect_with_paths(&options, Some(&known_hosts_path), Some(home.path()))
            .await
            .expect("connect to loopback SFTP");
    let mut payload = vec![0; 8 * 1024 * 1024 + 1];
    payload[4 * 1024 * 1024..5 * 1024 * 1024].fill(0x5a);
    let mut source = payload.as_slice();
    let mut readback = ExpectedReadback(payload.clone());
    let mut stage = tokio::fs::File::from_std(stage_file.reopen().expect("open stage handle"));
    assert!(client
        .try_upload_stage(
            "/stage",
            &mut stage,
            Pin::<&mut &[u8]>::new(&mut source),
            payload.len() as u64,
            StageUpload::Move {
                readback: Some(&mut readback),
                trace: None,
            },
        )
        .await
        .expect("verified staged move"));
    assert!(source.is_empty());
    assert_eq!(std::fs::read(stage_file.path()).unwrap(), payload);
    assert!(opened.load(Ordering::Relaxed) >= 2);
    // Every opened handle (writer and parallel readback) must be awaited
    // closed before try_upload_stage returns, so publication cannot race a
    // still-open SFTP handle on the server.
    assert_eq!(
        closed.load(Ordering::Relaxed),
        opened.load(Ordering::Relaxed)
    );
    server_task.abort();
}

/// Shared synthetic agent protocol framing: length-prefixed strings/frames
/// plus the minimal identity/signing replies both the duplex and the
/// Windows named-pipe servers speak. Factoring this out keeps the two
/// transports on one implementation instead of two copies.
#[cfg(any(unix, windows))]
fn synthetic_agent_push_string(buf: &mut Vec<u8>, data: &[u8]) {
    let len = u32::try_from(data.len()).expect("synthetic agent string fits in u32");
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(data);
}

#[cfg(any(unix, windows))]
fn synthetic_agent_read_string(frame: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = u32::from_be_bytes(frame.get(*pos..*pos + 4)?.try_into().ok()?) as usize;
    *pos += 4;
    let end = (*pos).checked_add(len)?;
    let out = frame.get(*pos..end)?.to_vec();
    *pos = end;
    Some(out)
}

#[cfg(any(unix, windows))]
async fn synthetic_agent_read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 256 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "synthetic agent frame too large",
        ));
    }
    buf.resize(len, 0);
    stream.read_exact(buf).await.map(|_| ())
}

#[cfg(any(unix, windows))]
fn synthetic_agent_push_frame(buf: &mut Vec<u8>, payload: &[u8]) {
    buf.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("synthetic agent reply fits in u32")
            .to_be_bytes(),
    );
    buf.extend_from_slice(payload);
}

/// Reply frame (length prefix included) for one synthetic agent request.
/// `11` lists the single synthetic identity, `13` signs with it when the
/// blob matches, anything else is a generic failure (`5`).
#[cfg(any(unix, windows))]
fn synthetic_agent_reply(frame: &[u8], blob: &[u8], key: &russh::keys::PrivateKey) -> Vec<u8> {
    use russh::keys::signature::Signer as _;
    use russh::keys::ssh_encoding::Encode as _;

    let mut reply = Vec::new();
    match frame.first() {
        // SSH_AGENTC_REQUEST_IDENTITIES.
        Some(11) => {
            let mut payload = vec![12u8];
            payload.extend_from_slice(&1u32.to_be_bytes());
            synthetic_agent_push_string(&mut payload, blob);
            synthetic_agent_push_string(&mut payload, b"synthetic-agent-client");
            synthetic_agent_push_frame(&mut reply, &payload);
        }
        // SSH_AGENTC_SIGN_REQUEST: string key blob, string data, u32 flags.
        Some(13) => {
            let mut pos = 1;
            let blob_in = synthetic_agent_read_string(frame, &mut pos);
            let data = synthetic_agent_read_string(frame, &mut pos);
            let has_flags = frame.len() >= pos + 4;
            match (blob_in, data) {
                (Some(blob_in), Some(data)) if has_flags && blob_in == blob => {
                    let signature: russh::keys::ssh_key::Signature = key
                        .key_data()
                        .try_sign(&data)
                        .expect("synthetic agent signs");
                    let mut encoded = Vec::new();
                    signature
                        .encode(&mut encoded)
                        .expect("encode synthetic signature");
                    let mut payload = vec![14u8];
                    synthetic_agent_push_string(&mut payload, &encoded);
                    synthetic_agent_push_frame(&mut reply, &payload);
                }
                _ => synthetic_agent_push_frame(&mut reply, &[5u8]),
            }
        }
        _ => synthetic_agent_push_frame(&mut reply, &[5u8]),
    }
    reply
}

/// Serve the synthetic agent protocol until the peer goes away, counting
/// each request. Generic over the transport so the duplex test and the
/// Windows named-pipe test share one implementation.
#[cfg(any(unix, windows))]
async fn run_synthetic_agent(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    blob: &[u8],
    key: &russh::keys::PrivateKey,
    requests: &Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::Ordering;
    let mut frame = Vec::new();
    loop {
        frame.clear();
        if synthetic_agent_read_frame(stream, &mut frame)
            .await
            .is_err()
        {
            break;
        }
        requests.fetch_add(1, Ordering::Relaxed);
        let reply = synthetic_agent_reply(&frame, blob, key);
        if stream.write_all(&reply).await.is_err() {
            break;
        }
    }
}

/// SSH-connect with isolated known-hosts checking, authenticate through
/// the shared [`authenticate_with_agent_client`] helper, then open SFTP.
/// Both the duplex and the named-pipe tests use this so host verification
/// and key handling stay on one path.
#[cfg(any(unix, windows))]
async fn bounded_synthetic_agent_auth<S>(
    port: u16,
    known_hosts: &Path,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
) -> Result<SftpClient, String>
where
    S: russh::keys::agent::client::AgentStream + Unpin + Send,
{
    let config = ssh_client_config();
    let handler = KnownHostsHandler {
        host: "127.0.0.1".into(),
        port,
        known_hosts_path: Some(known_hosts.to_path_buf()),
    };
    let mut handle = tokio::time::timeout(
        Duration::from_secs(10),
        russh::client::connect(Arc::new(config), ("127.0.0.1", port), handler),
    )
    .await
    .expect("loopback SSH stays bounded")
    .map_err(|error| format!("failed to connect SSH session: {error}"))?;
    tokio::time::timeout(
        Duration::from_secs(10),
        authenticate_with_agent_client(&mut handle, "synthetic-user", agent),
    )
    .await
    .expect("loopback agent auth stays bounded")?;
    let stream = open_sftp_channel(&handle).await?;
    SftpClient::init(stream, Some(handle))
        .await
        .map_err(|error| format!("failed to initialize SFTP session: {error}"))
}

/// Unique isolated synthetic pipe name. Never the shared OpenSSH pipe,
/// never derived from `SSH_AUTH_SOCK` or any user agent state.
#[cfg(windows)]
fn unique_synthetic_pipe_name(tag: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        r"\\.\pipe\iris-synthetic-ssh-agent-{}-{}-{}",
        std::process::id(),
        n,
        tag
    )
}

/// Synthetic agent authentication through the shared production helper:
/// an in-memory stream speaks the agent protocol (identity enumeration and
/// signing) while the existing loopback SSH fixture verifies the host key
/// and the offered key. The real named pipe is never contacted.
#[cfg(any(unix, windows))]
#[tokio::test]
async fn agent_authenticates_over_loopback_with_synthetic_in_memory_agent() {
    use russh::keys::agent::client::AgentClient;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    let client_key = synthetic_ed25519(0x44, "synthetic-agent-client");
    let client_public = client_key.public_key().clone();
    let key_blob = client_public.to_bytes().expect("synthetic public key blob");
    let host_key = synthetic_ed25519(0x55, "synthetic-agent-host");
    let host_public = host_key.public_key().clone();

    let agent_key = client_key.clone();
    let agent_blob = key_blob.clone();
    let agent_requests = Arc::new(AtomicUsize::new(0));
    let (agent_client_stream, mut agent_server_stream) = tokio::io::duplex(256 * 1024);
    let server_task = tokio::spawn({
        let agent_requests = Arc::clone(&agent_requests);
        async move {
            run_synthetic_agent(
                &mut agent_server_stream,
                &agent_blob,
                &agent_key,
                &agent_requests,
            )
            .await;
        }
    });

    let sftp_backend = MemorySftpServer::default();
    sftp_backend
        .files
        .lock()
        .await
        .insert("/root/hello".into(), b"hello-loopback".to_vec());
    let offered = Arc::new(AtomicUsize::new(0));
    let verified = Arc::new(AtomicUsize::new(0));
    let password = Arc::new(AtomicUsize::new(0));
    let handler = LoopbackSshHandler {
        expected_user: "synthetic-user".into(),
        expected_key: client_public,
        offered: Arc::clone(&offered),
        verified: Arc::clone(&verified),
        password: Arc::clone(&password),
        sftp: sftp_backend.clone(),
        channels: Arc::new(TokioMutex::new(HashMap::new())),
    };
    let (port, ssh_task) = start_loopback_ssh(host_key, handler).await;

    let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
    let known_good = known_hosts_dir.path().join("known_hosts_good");
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, &host_public, &known_good)
        .expect("record synthetic host key");
    let known_empty = known_hosts_dir.path().join("known_hosts_empty");
    std::fs::write(&known_empty, b"").expect("empty known_hosts");

    // Matching host key reaches the synthetic agent: enumeration, signing
    // and public-key authentication all succeed, then SFTP reads work.
    let mut agent = AgentClient::connect(agent_client_stream);
    let client = bounded_synthetic_agent_auth(port, &known_good, &mut agent)
        .await
        .expect("synthetic agent authenticates");
    assert!(
        verified.load(Ordering::Relaxed) >= 1,
        "synthetic agent must reach public-key authentication"
    );
    assert_eq!(password.load(Ordering::Relaxed), 0);
    assert_eq!(
        client
            .canonicalize("/root/hello")
            .await
            .expect("canonicalize over loopback SFTP")
            .as_str(),
        "/root/hello"
    );
    let mut reader = client
        .open_read("/root/hello", 0, None)
        .await
        .expect("open loopback file");
    let mut contents = Vec::new();
    reader
        .read_to_end(&mut contents)
        .await
        .expect("read loopback file");
    assert_eq!(contents, b"hello-loopback");
    drop(client);

    // Unknown host key is rejected before the agent sees any request.
    let seen = agent_requests.load(Ordering::Relaxed);
    let mut agent = AgentClient::connect(tokio::io::duplex(256 * 1024).0);
    let error = match bounded_synthetic_agent_auth(port, &known_empty, &mut agent).await {
        Err(error) => error,
        Ok(_) => panic!("unknown host key must be rejected"),
    };
    assert!(
        error.contains("Unknown server key") || error.contains("known_hosts"),
        "{error}"
    );
    assert_eq!(agent_requests.load(Ordering::Relaxed), seen);

    ssh_task.abort();
    server_task.abort();
}

/// Windows-only synthetic named-pipe agent through the real
/// `AgentClient::connect_named_pipe` transport: the isolated pipe server
/// speaks the shared synthetic protocol, authentication goes through the
/// shared production helper (via the private parameterized pipe helper
/// with a short test timeout), and the existing loopback SSH fixture
/// verifies the host key and the offered key. The real OpenSSH pipe,
/// `SSH_AUTH_SOCK` and any user agent are never touched.
#[cfg(windows)]
#[tokio::test]
async fn agent_authenticates_over_loopback_with_synthetic_named_pipe_agent() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe = unique_synthetic_pipe_name("auth");
    assert_ne!(pipe, OPENSSH_AGENT_PIPE);
    assert!(!pipe.contains("openssh-ssh-agent"));

    let client_key = synthetic_ed25519(0x46, "synthetic-named-pipe-client");
    let client_public = client_key.public_key().clone();
    let key_blob = client_public.to_bytes().expect("synthetic public key blob");
    let host_key = synthetic_ed25519(0x47, "synthetic-named-pipe-host");
    let host_public = host_key.public_key().clone();

    let agent_key = client_key.clone();
    let agent_blob = key_blob.clone();
    let agent_requests = Arc::new(AtomicUsize::new(0));
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe)
        .expect("create isolated synthetic agent pipe");
    let pipe_task = tokio::spawn({
        let agent_requests = Arc::clone(&agent_requests);
        async move {
            let mut server = server;
            if server.connect().await.is_err() {
                return;
            }
            run_synthetic_agent(&mut server, &agent_blob, &agent_key, &agent_requests).await;
        }
    });

    // Real named-pipe transport with a short test timeout; production
    // keeps the 5 second `AGENT_CONNECT_TIMEOUT` on the same helper.
    let mut agent = connect_agent_named_pipe(&pipe, Duration::from_millis(2000))
        .await
        .expect("synthetic named-pipe agent connects");

    let sftp_backend = MemorySftpServer::default();
    sftp_backend
        .files
        .lock()
        .await
        .insert("/root/hello".into(), b"hello-loopback".to_vec());
    let offered = Arc::new(AtomicUsize::new(0));
    let verified = Arc::new(AtomicUsize::new(0));
    let password = Arc::new(AtomicUsize::new(0));
    let handler = LoopbackSshHandler {
        expected_user: "synthetic-user".into(),
        expected_key: client_public,
        offered: Arc::clone(&offered),
        verified: Arc::clone(&verified),
        password: Arc::clone(&password),
        sftp: sftp_backend.clone(),
        channels: Arc::new(TokioMutex::new(HashMap::new())),
    };
    let (port, ssh_task) = start_loopback_ssh(host_key, handler).await;

    let known_hosts_dir = tempfile::tempdir().expect("isolated known_hosts dir");
    let known_good = known_hosts_dir.path().join("known_hosts_good");
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, &host_public, &known_good)
        .expect("record synthetic host key");
    let known_empty = known_hosts_dir.path().join("known_hosts_empty");
    std::fs::write(&known_empty, b"").expect("empty known_hosts");

    // Matching host key reaches the synthetic named-pipe agent, then SFTP
    // reads work over the same loopback fixture as the duplex test.
    let client = bounded_synthetic_agent_auth(port, &known_good, &mut agent)
        .await
        .expect("synthetic named-pipe agent authenticates");
    assert!(
        verified.load(Ordering::Relaxed) >= 1,
        "synthetic named-pipe agent must reach public-key authentication"
    );
    assert_eq!(password.load(Ordering::Relaxed), 0);
    assert_eq!(
        client
            .canonicalize("/root/hello")
            .await
            .expect("canonicalize over loopback SFTP")
            .as_str(),
        "/root/hello"
    );
    let mut reader = client
        .open_read("/root/hello", 0, None)
        .await
        .expect("open loopback file");
    let mut contents = Vec::new();
    reader
        .read_to_end(&mut contents)
        .await
        .expect("read loopback file");
    assert_eq!(contents, b"hello-loopback");
    drop(client);

    // Unknown host key is rejected before the agent sees any new request,
    // reusing the same pipe-backed agent connection.
    offered.store(0, Ordering::Relaxed);
    verified.store(0, Ordering::Relaxed);
    password.store(0, Ordering::Relaxed);
    let seen = agent_requests.load(Ordering::Relaxed);
    let error = match bounded_synthetic_agent_auth(port, &known_empty, &mut agent).await {
        Err(error) => error,
        Ok(_) => panic!("unknown host key must be rejected"),
    };
    assert!(
        error.contains("Unknown server key") || error.contains("known_hosts"),
        "{error}"
    );
    assert_eq!(agent_requests.load(Ordering::Relaxed), seen);
    assert_eq!(offered.load(Ordering::Relaxed), 0);
    assert_eq!(verified.load(Ordering::Relaxed), 0);
    assert_eq!(password.load(Ordering::Relaxed), 0);

    ssh_task.abort();
    pipe_task.abort();
}

/// A busy synthetic pipe never blocks the caller: the production
/// `connect_named_pipe` retry (50 ms poll, no deadline of its own) stays
/// bounded behind the helper timeout. Uses an isolated pipe with a single
/// instance held by a dummy client, so `ERROR_PIPE_BUSY` persists for the
/// whole attempt without touching the real OpenSSH pipe.
#[cfg(windows)]
#[tokio::test]
async fn named_pipe_busy_connect_stays_bounded() {
    use std::time::Instant;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    // Production keeps its 5 second bound; the test only shortens the
    // deadline through the same private helper.
    assert_eq!(AGENT_CONNECT_TIMEOUT, Duration::from_secs(5));

    let pipe = unique_synthetic_pipe_name("busy");
    assert_ne!(pipe, OPENSSH_AGENT_PIPE);
    assert!(!pipe.contains("openssh-ssh-agent"));

    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .max_instances(1)
        .create(&pipe)
        .expect("create isolated busy pipe");
    // Occupy the sole instance so the next open keeps hitting busy.
    let holder = ClientOptions::new()
        .open(&pipe)
        .expect("holder occupies synthetic pipe");
    server.connect().await.expect("holder connects");

    let start = Instant::now();
    let result = connect_agent_named_pipe(&pipe, Duration::from_millis(250)).await;
    let elapsed = start.elapsed();
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("busy synthetic pipe must not connect"),
    };
    assert!(error.contains("timed out"), "{error}");
    assert!(
        elapsed < Duration::from_secs(5),
        "busy connect stayed bounded, took {elapsed:?}"
    );

    drop(holder);
    drop(server);
}
