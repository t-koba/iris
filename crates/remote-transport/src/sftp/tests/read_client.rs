use super::*;
use russh_sftp::protocol::{ExtendedReply, Packet};

const READ_LIMIT: u32 = 10;
use crate::SshAuthKind;
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, Notify};

pub(in crate::sftp) const CONTENT: &[u8] = b"0123456789";
pub(in crate::sftp) const UTF8_NAME: &str = "cafe\u{301}\\写真 %.raw";
pub(in crate::sftp) const REPLACEMENT_NAME: &str = "bad\u{FFFD}name";
pub(in crate::sftp) const REPLACEMENT_ROOT: &str = "/root\u{FFFD}";
pub(in crate::sftp) const MTIME: u32 = 1_700_000_000;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::sftp) enum Request {
    OpenDir(String),
    Lstat(String),
    ReadDir,
    Read(u64, u32),
    Close(HandleId),
}

const SPARSE_PAGE: usize = 20;
const CLOSE_FAILURE_PAGE: usize = 30;
const OFFLINE_PAGE: usize = 40;
const OFFLINE_DIR_PAGE: usize = 41;
const BADMSG_PAGE: usize = 42;
const MANY_UNKNOWN_PAGE: usize = 43;
const PIPELINED_PAGE: usize = 60;
const PIPELINED_PAGE_COUNT: usize = 10;

pub(in crate::sftp) fn opaque(id: usize) -> HandleId {
    let mut bytes = vec![0xff];
    bytes.extend(id.to_be_bytes());
    bytes.into()
}

struct ReadServer {
    requests: mpsc::UnboundedSender<Request>,
    pause: Option<Request>,
    resume: Arc<Notify>,
    handles: HashMap<HandleId, Option<usize>>,
    opened: HashMap<HandleId, FileAttributes>,
    next_handle: usize,
}

impl ReadServer {
    async fn record(&mut self, request: Request) {
        let pause = self.pause.as_ref() == Some(&request);
        self.requests.send(request).unwrap();
        if pause {
            self.pause = None;
            self.resume.notified().await;
        }
    }

    fn allocate(&mut self, id: u32, page: Option<usize>) -> Handle {
        self.next_handle += 1;
        let handle = opaque(self.next_handle);
        self.handles.insert(handle.clone(), page);
        Handle { id, handle }
    }
}

fn attributes(name: &str) -> FileAttributes {
    let mut attrs = FileAttributes::empty();
    attrs.permissions = Some(match name {
        "link" => 0o120777,
        "folder" | "/root" | "/root/mixed" => 0o040755,
        _ if name == REPLACEMENT_ROOT => 0o040755,
        _ => {
            attrs.size = Some(match name {
                "/root/shrunk" => CONTENT.len() as u64 + 1,
                "/root/grew" => CONTENT.len() as u64 - 1,
                _ => CONTENT.len() as u64,
            });
            0o100644
        }
    });
    attrs.atime = Some(MTIME - 1);
    attrs.mtime = Some(MTIME);
    attrs
}

impl russh_sftp::server::Handler for ReadServer {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    async fn init(
        &mut self,
        version: u32,
        _: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        assert_eq!(version, VERSION);
        let mut hello = Version::new();
        hello
            .extensions
            .insert("limits@openssh.com".into(), "1".into());
        Ok(hello)
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        _: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        assert_eq!(request, "limits@openssh.com");
        let data = [0, u64::from(READ_LIMIT), 0, 0]
            .into_iter()
            .flat_map(u64::to_be_bytes)
            .collect();
        Ok(Packet::ExtendedReply(ExtendedReply { id, data }))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let resolved = match path.as_str() {
            "." | "/alias" => "/root",
            "/alias-replacement" => REPLACEMENT_ROOT,
            "/root/a"
            | "/root/sparse"
            | "/root/sparse/denied"
            | "/root/sparse/bad-close"
            | "/root/offline"
            | "/root/offline-dir"
            | "/root/bad-protocol"
            | "/root/many-unknown"
            | "/root/pipeline" => &path,
            _ => return Err(StatusCode::NoSuchFile.into()),
        };
        Ok(Name {
            id,
            files: vec![File::new(resolved, FileAttributes::empty())],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let name = match path.as_str() {
            "/root/link" => "target",
            "/root" => "/root",
            "/root/a" => "a",
            "/root/shrunk" | "/root/grew" => path.as_str(),
            "/root/folder" => "folder",
            "/root/mixed" => "/root/mixed",
            _ if path.as_str() == REPLACEMENT_ROOT => REPLACEMENT_ROOT,
            _ if path.strip_prefix("/root/mixed/") == Some("ok") => "ok",
            _ if path.strip_prefix("/root/mixed/") == Some(REPLACEMENT_NAME) => REPLACEMENT_NAME,
            "/root/omitted" | "/root/sparse" | "/root/sparse/denied" => {
                return Ok(Attrs {
                    id,
                    attrs: FileAttributes::empty(),
                })
            }
            "/root/sparse/ambiguous" => {
                return Ok(Attrs {
                    id,
                    attrs: FileAttributes {
                        size: Some(CONTENT.len() as u64),
                        permissions: Some(0o644),
                        atime: Some(MTIME - 1),
                        mtime: Some(MTIME),
                        ..FileAttributes::empty()
                    },
                });
            }
            _ if path.strip_prefix("/root/") == Some(UTF8_NAME) => UTF8_NAME,
            _ => return Err(StatusCode::NoSuchFile.into()),
        };
        Ok(Attrs {
            id,
            attrs: attributes(name),
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.record(Request::Lstat(path.clone())).await;
        let attrs = match path.as_str() {
            "/root/link" | "/root/sparse/omitted-link" => attributes("link"),
            "/root/sparse/omitted-dir" => attributes("folder"),
            "/root/a"
            | "/root/sparse/omitted-file"
            | "/root/shrunk"
            | "/root/grew"
            | "/root/replaced" => attributes(&path),
            "/root/sparse/probed-link-dir" => return Err(StatusCode::OpUnsupported.into()),
            "/root/sparse/ambiguous" => FileAttributes::empty(),
            "/root/sparse/denied" => return Err(StatusCode::PermissionDenied.into()),
            "/root/offline/offline" => return Err(StatusCode::ConnectionLost.into()),
            "/root/offline-dir/probed-offline" => FileAttributes::empty(),
            "/root/bad-protocol/badmsg" => return Err(StatusCode::BadMessage.into()),
            _ if path.starts_with("/root/many-unknown/") => {
                return Err(StatusCode::OpUnsupported.into())
            }
            _ => return Err(StatusCode::NoSuchFile.into()),
        };
        Ok(Attrs { id, attrs })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let page = match path.as_str() {
            "/root" => Ok(0),
            "/root/folder" => Ok(4),
            "/root/mixed" => Ok(10),
            "/root/sparse" => Ok(SPARSE_PAGE),
            "/root/sparse/bad-close" => Ok(CLOSE_FAILURE_PAGE),
            "/root/sparse/probed-link-dir" => Ok(31),
            "/root/sparse/denied" => Err(StatusCode::PermissionDenied),
            "/root/a" | "/root/sparse/ambiguous" => Err(StatusCode::Failure),
            "/root/offline" => Ok(OFFLINE_PAGE),
            "/root/offline-dir" => Ok(OFFLINE_DIR_PAGE),
            "/root/offline-dir/probed-offline" => Err(StatusCode::ConnectionLost),
            "/root/bad-protocol" => Ok(BADMSG_PAGE),
            "/root/many-unknown" => Ok(MANY_UNKNOWN_PAGE),
            "/root/pipeline" => Ok(PIPELINED_PAGE),
            _ => Err(StatusCode::NoSuchFile),
        };
        self.record(Request::OpenDir(path)).await;
        Ok(self.allocate(id, Some(page?)))
    }

    async fn readdir(&mut self, id: u32, handle: HandleId) -> Result<Name, Self::Error> {
        self.record(Request::ReadDir).await;
        let page = self.handles.get_mut(&handle).unwrap().as_mut().unwrap();
        if (PIPELINED_PAGE..PIPELINED_PAGE + PIPELINED_PAGE_COUNT).contains(page) {
            let batch = *page - PIPELINED_PAGE;
            *page += 1;
            return Ok(Name {
                id,
                files: (0..100)
                    .map(|index| {
                        File::new(
                            format!("entry-{batch:02}-{index:03}"),
                            FileAttributes::empty(),
                        )
                    })
                    .collect(),
            });
        }
        let names: &[&str] = match *page {
            0 => &[".", ".."],
            1 => &["a", "link", ".hidden", "folder"],
            2 => &[UTF8_NAME],
            4 => &["../outside"],
            10 => &["ok", REPLACEMENT_NAME],
            SPARSE_PAGE => &[
                "omitted-dir",
                "a",
                "omitted-file",
                "omitted-link",
                "probed-link-dir",
                "ambiguous",
                "denied",
                "gone",
            ],
            OFFLINE_PAGE => &["offline"],
            OFFLINE_DIR_PAGE => &["probed-offline"],
            BADMSG_PAGE => &["badmsg"],
            MANY_UNKNOWN_PAGE => &[],
            _ => return Err(StatusCode::Eof.into()),
        };
        if *page == MANY_UNKNOWN_PAGE {
            *page += 1;
            return Ok(Name {
                id,
                files: (0..256)
                    .map(|index| File::new(format!("entry-{index:03}"), FileAttributes::empty()))
                    .collect(),
            });
        }
        let sparse = matches!(
            *page,
            SPARSE_PAGE | OFFLINE_PAGE | OFFLINE_DIR_PAGE | BADMSG_PAGE
        );
        *page += 1;
        Ok(Name {
            id,
            files: names
                .iter()
                .map(|name| {
                    let attrs = if sparse && *name != "a" {
                        if matches!(*name, "ambiguous" | "denied") {
                            FileAttributes {
                                size: Some(CONTENT.len() as u64),
                                atime: Some(MTIME - 1),
                                mtime: Some(MTIME),
                                ..FileAttributes::empty()
                            }
                        } else {
                            FileAttributes::empty()
                        }
                    } else {
                        attributes(name)
                    };
                    File::new(*name, attrs)
                })
                .collect(),
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        assert!(
            matches!(
                filename.strip_prefix("/root/"),
                Some("a" | "replaced" | "shrunk" | "grew" | UTF8_NAME)
            ) || filename == "/root/mixed/ok"
                || filename == "/root/omitted"
                || filename == "/root/sparse/denied"
                || filename == "/root/sparse/ambiguous"
                || filename.strip_prefix("/root/mixed/") == Some(REPLACEMENT_NAME),
            "unexpected OPEN for {filename}"
        );
        assert_eq!(flags.bits(), OpenFlags::READ.bits());
        let reply = self.allocate(id, None);
        let mut attrs = attributes(&filename);
        if filename == "/root/replaced" {
            attrs.mtime = Some(MTIME + 1);
        }
        self.opened.insert(reply.handle.clone(), attrs);
        Ok(reply)
    }

    async fn fstat(&mut self, id: u32, handle: HandleId) -> Result<Attrs, Self::Error> {
        Ok(Attrs {
            id,
            attrs: self.opened[&handle].clone(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: HandleId,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        assert_eq!(self.handles[&handle], None);
        assert!((1..=READ_LIMIT).contains(&len));
        self.record(Request::Read(offset, len)).await;
        if offset >= CONTENT.len() as u64 {
            return Err(StatusCode::Eof.into());
        }
        let offset = offset as usize;
        let end = CONTENT.len().min(offset + (len as usize).min(3));
        Ok(Data {
            id,
            data: CONTENT[offset..end].to_vec(),
        })
    }

    async fn close(&mut self, id: u32, handle: HandleId) -> Result<Status, Self::Error> {
        self.opened.remove(&handle);
        let page = self
            .handles
            .remove(&handle)
            .expect("duplicate or unknown CLOSE");
        self.record(Request::Close(handle)).await;
        if page == Some(CLOSE_FAILURE_PAGE) {
            return Err(StatusCode::Failure.into());
        }
        Ok(memory_ok(id))
    }
}

pub(in crate::sftp) struct Wire {
    pub(in crate::sftp) requests: mpsc::UnboundedReceiver<Request>,
    pub(in crate::sftp) resume: Arc<Notify>,
}

impl Wire {
    pub(in crate::sftp) async fn next(&mut self) -> Request {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("missing SFTP request")
            .expect("SFTP server stopped")
    }

    pub(in crate::sftp) async fn closed(&mut self, id: usize) {
        assert_eq!(self.next().await, Request::Close(opaque(id)));
    }
}

pub(in crate::sftp) async fn connect(pause: Option<Request>) -> (SftpClient, Wire) {
    let (client, server) = tokio::io::duplex(4096);
    let (sender, requests) = mpsc::unbounded_channel();
    let resume = Arc::new(Notify::new());
    russh_sftp::server::run(
        server,
        ReadServer {
            requests: sender,
            pause,
            resume: resume.clone(),
            handles: Default::default(),
            opened: Default::default(),
            next_handle: 0,
        },
    )
    .await;
    (
        SftpClient::init(client, None).await.unwrap(),
        Wire { requests, resume },
    )
}

async fn silent_peer() -> (SftpClient, tokio::io::DuplexStream) {
    use tokio::io::AsyncWriteExt;
    let (stream, mut peer) = tokio::io::duplex(256);
    // SFTP v3 VERSION without extensions, in reply to INIT.
    let hello = async {
        peer.read_exact(&mut [0; 9]).await.unwrap();
        peer.write_all(&[0, 0, 0, 5, 2, 0, 0, 0, 3]).await.unwrap();
    };
    let (client, ()) = tokio::join!(SftpClient::init(stream, None), hello);
    let client = client.unwrap();
    assert!(!client.is_retired());
    (client, peer)
}

#[tokio::test]
async fn unanswered_requests_retire_an_otherwise_live_session() {
    for open in [true, false] {
        let (client, _peer) = silent_peer().await;
        client.0.raw.set_timeout(0);
        let result = if open {
            client.open_dir("/").await.map(drop)
        } else {
            client.lstat("/file").await.map(drop)
        };
        assert!(matches!(result, Err(SftpError::Timeout)));
        assert!(client.is_retired());
        assert!(client.has_timed_out());
        assert!(matches!(client.lstat("/next").await, Err(SftpError::IO(_))));
        assert!(matches!(
            client.open_read("/file", 0, None).await,
            Err(SftpError::IO(_))
        ));
    }
}

#[tokio::test]
async fn subsystem_eof_retires_a_reusable_session() {
    use tokio::io::AsyncWriteExt;
    let (client, mut peer) = silent_peer().await;
    peer.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !client.is_retired() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!client.has_timed_out());
}

#[test]
fn connection_options_reject_invalid_fields_before_connecting() {
    let mapping = mapping_with_auth(SshAuthKind::Agent);
    let mut options = SftpConnectionOptions::from(&mapping);
    assert!(options.validate().is_ok());

    options.host.clear();
    assert_eq!(options.validate().unwrap_err(), "SSH host is empty");
    options.host = mapping.host.clone();
    options.port = 0;
    assert_eq!(
        options.validate().unwrap_err(),
        "SSH port must be at least 1"
    );

    options.port = mapping.ssh_port;
    options.auth = SshAuthKind::IdentityFile;
    options.identity_file.clear();
    assert_eq!(
        options.validate().unwrap_err(),
        "SSH identity file must be an absolute path"
    );
    options.identity_file = "relative/key".into();
    assert_eq!(
        options.validate().unwrap_err(),
        "SSH identity file must be an absolute path"
    );

    options.auth = SshAuthKind::Password;
    options.password.clear();
    assert_eq!(options.validate().unwrap_err(), "SSH password is empty");
}

#[test]
fn agent_options_fail_fast_without_agent_support_without_touching_other_fields() {
    use crate::SSH_AGENT_UNSUPPORTED_MESSAGE;

    let mapping = mapping_with_auth(SshAuthKind::Agent);
    let options = SftpConnectionOptions::from(&mapping);
    // Synthetic platform switch: `false` stands in for a build without agent
    // support so the unsupported branch is exercisable on the host without a
    // live agent.
    assert_eq!(
        options.validate_on(false).unwrap_err(),
        SSH_AGENT_UNSUPPORTED_MESSAGE
    );
    // Working methods keep validating on every platform.
    for auth in [
        SshAuthKind::DefaultKey,
        SshAuthKind::IdentityFile,
        SshAuthKind::Password,
    ] {
        let mut working = options.clone();
        working.auth = auth;
        if auth == SshAuthKind::IdentityFile {
            working.identity_file = std::env::temp_dir().to_string_lossy().into_owned();
        }
        if auth == SshAuthKind::Password {
            working.password = "synthetic-secret".into();
        }
        assert!(
            working.validate_on(false).is_ok(),
            "{auth:?} must stay usable without agent support"
        );
        assert!(
            working.validate_on(true).is_ok(),
            "{auth:?} must stay usable with agent support"
        );
    }
}

#[cfg(windows)]
#[test]
fn agent_options_validate_on_windows_without_connecting() {
    let options = SftpConnectionOptions::from(&mapping_with_auth(SshAuthKind::Agent));
    assert!(options.validate().is_ok());
}

#[tokio::test]
async fn ambiguous_paths_are_rejected_by_the_low_level_client() {
    let (client, mut wire) = connect(None).await;
    let ambiguous = format!("/root/mixed/{REPLACEMENT_NAME}");
    for result in [
        client.canonicalize(&ambiguous).await.map(|_| ()),
        client.stat(&ambiguous).await.map(|_| ()),
        client.lstat(&ambiguous).await.map(|_| ()),
        client.open_dir(&ambiguous).await.map(|_| ()),
        client.open_read(&ambiguous, 0, None).await.map(|_| ()),
        client.stat("/root/\0bad").await.map(|_| ()),
    ] {
        assert!(matches!(
            result,
            Err(SftpError::UnexpectedBehavior(message)) if message.contains("unsupported NUL or U+FFFD")
        ));
    }
    assert!(matches!(
        client.canonicalize("/alias-replacement").await,
        Err(SftpError::UnexpectedBehavior(message)) if message.contains("unsupported NUL or U+FFFD")
    ));
    assert!(wire.requests.try_recv().is_err());
}

#[tokio::test]
async fn large_directory_continuations_pipeline_readdir_in_server_order() {
    let (client, mut wire) = connect(None).await;
    let mut dir = client.open_dir("/root/pipeline").await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root/pipeline".into()));

    let head = dir
        .next_page(NonZeroUsize::new(100).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.len(), 100);
    assert_eq!(head[0].name, "entry-00-000");
    assert_eq!(head[99].name, "entry-00-099");
    assert_eq!(wire.next().await, Request::ReadDir);
    assert!(wire.requests.try_recv().is_err());

    for batch in 1..=4 {
        let page = dir
            .next_page(NonZeroUsize::new(256).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.len(), 100);
        assert_eq!(page[0].name, format!("entry-{batch:02}-000"));
        assert_eq!(page[99].name, format!("entry-{batch:02}-099"));
        if batch == 1 {
            let requests: Vec<_> = std::iter::from_fn(|| wire.requests.try_recv().ok()).collect();
            assert_eq!(requests.len(), 4);
            assert!(requests
                .iter()
                .all(|request| matches!(request, Request::ReadDir)));
        } else {
            assert!(wire.requests.try_recv().is_err());
        }
    }

    let page = dir
        .next_page(NonZeroUsize::new(256).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page[0].name, "entry-05-000");
    let requests: Vec<_> = std::iter::from_fn(|| wire.requests.try_recv().ok()).collect();
    assert_eq!(requests.len(), 4);
    assert!(requests
        .iter()
        .all(|request| matches!(request, Request::ReadDir)));
    drop(dir);
    wire.closed(1).await;
    assert!(!client.is_retired());
}

#[tokio::test]
async fn pages_are_bounded_and_lazy_and_keep_link_attributes() {
    let (client, mut wire) = connect(None).await;
    assert_eq!(client.canonicalize(".").await.unwrap(), "/root");
    let mut dir = client.open_dir("/root").await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    assert!(wire.requests.try_recv().is_err());

    let limit = NonZeroUsize::new(2).unwrap();
    let page = dir.next_page(limit).await.unwrap().unwrap();
    assert_eq!(
        page.iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["a", "link"]
    );
    assert!(page[1].metadata.is_symlink());
    assert_eq!(wire.next().await, Request::ReadDir); // dot-only packet
    assert_eq!(wire.next().await, Request::ReadDir);
    assert!(wire.requests.try_recv().is_err());

    assert_eq!(
        dir.next_page(limit).await.unwrap().unwrap()[0].name,
        ".hidden"
    );
    assert!(wire.requests.try_recv().is_err()); // drain buffered packet before requesting another
    assert_eq!(
        dir.next_page(limit).await.unwrap().unwrap()[0].name,
        UTF8_NAME
    );
    assert_eq!(wire.next().await, Request::ReadDir);
    assert!(dir.next_page(limit).await.unwrap().is_none());
    assert_eq!(wire.next().await, Request::ReadDir); // EOF
    wire.closed(1).await;
    assert!(dir.next_page(limit).await.unwrap().is_none());
    dir.close().await.unwrap();

    assert!(client.stat("/root/link").await.unwrap().is_regular());
    assert!(client.lstat("/root/link").await.unwrap().is_symlink());
    assert_eq!(wire.next().await, Request::Lstat("/root/link".into()));
    assert!(matches!(client.lstat("/root/missing").await,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile));
    assert_eq!(wire.next().await, Request::Lstat("/root/missing".into()));
    let dir = client.open_dir("/root").await.unwrap();
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    dir.close().await.unwrap();
    wire.closed(2).await;
}

#[tokio::test]
async fn dropped_open_closes_late_handle() {
    let (client, mut wire) = connect(Some(Request::OpenDir("/root".into()))).await;
    let mut opening = Box::pin(client.open_dir("/root"));
    tokio::select! {
        _ = &mut opening => panic!("OPENDIR replied while paused"),
        request = wire.next() => assert_eq!(request, Request::OpenDir("/root".into())),
    }
    drop(opening);
    drop(client);
    wire.resume.notify_one();
    wire.closed(1).await;
}

#[tokio::test]
async fn canceled_page_can_resume_and_dropped_cursor_closes() {
    let (client, mut wire) = connect(Some(Request::ReadDir)).await;
    let mut dir = client.open_dir("/root").await.unwrap();
    drop(client);
    assert_eq!(wire.next().await, Request::OpenDir("/root".into()));
    let limit = NonZeroUsize::new(1).unwrap();
    let mut paging = Box::pin(dir.next_page(limit));
    tokio::select! {
        _ = &mut paging => panic!("READDIR replied while paused"),
        request = wire.next() => assert_eq!(request, Request::ReadDir),
    }
    drop(paging);
    wire.resume.notify_one();
    let page = dir.next_page(limit).await.unwrap().unwrap();
    assert_eq!(page[0].name, "a");
    assert_eq!(wire.next().await, Request::ReadDir); // only one more request
    drop(dir);
    wire.closed(1).await;
}

#[tokio::test]
async fn read_covers_short_range_and_eof_without_overreading() {
    let (client, mut wire) = connect(None).await;
    let mut buffer = vec![0; 2 * SFTP_READ_CHUNK_BYTES];
    let mut reader = client.open_read("/root/a", 2, Some(5)).await.unwrap();
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 3);
    assert_eq!(&buffer[..3], b"234");
    assert_eq!(wire.next().await, Request::Read(2, 5));
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 2);
    assert_eq!(&buffer[..2], b"56");
    assert_eq!(wire.next().await, Request::Read(5, 2));
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 0);
    wire.closed(1).await;
    drop(reader);

    let mut reader = client
        .open_read("/root/a", 8, Some(buffer.len() as u64))
        .await
        .unwrap();
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 2);
    assert_eq!(&buffer[..2], b"89");
    assert_eq!(wire.next().await, Request::Read(8, READ_LIMIT));
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 0);
    assert_eq!(wire.next().await, Request::Read(10, READ_LIMIT));
    wire.closed(2).await;
}

#[tokio::test]
async fn canceled_read_can_resume_with_a_smaller_buffer() {
    let (client, mut wire) = connect(Some(Request::Read(0, READ_LIMIT))).await;
    let mut reader = client.open_read("/root/a", 0, None).await.unwrap();
    let mut buffer = [0; 8];
    let mut reading = Box::pin(reader.read(&mut buffer));
    tokio::select! {
        _ = &mut reading => panic!("READ replied while paused"),
        request = wire.next() => assert_eq!(
            request,
            Request::Read(0, READ_LIMIT)
        ),
    }
    drop(reading);
    wire.resume.notify_one();
    assert_eq!(reader.read(&mut buffer[..1]).await.unwrap(), 1);
    assert_eq!(buffer[0], b'0');
    assert_eq!(reader.read(&mut buffer).await.unwrap(), 2);
    assert_eq!(&buffer[..2], b"12");
    drop(reader);
    wire.closed(1).await;
}

#[tokio::test]
async fn mapped_download_matches_the_mounted_file_before_reading() {
    let (client, _wire) = connect(None).await;
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(MTIME.into());
    let size = CONTENT.len() as u64;
    assert!(client
        .open_mapped_read("/root/link", size, modified)
        .await
        .is_none());
    assert!(client
        .open_mapped_read("/root/a", size + 1, modified)
        .await
        .is_none());
    assert!(client
        .open_mapped_read("/root/a", size, std::time::UNIX_EPOCH)
        .await
        .is_none());
    assert!(client
        .open_mapped_read("/root/replaced", size, modified)
        .await
        .is_none());
    let mut handle = client
        .open_mapped_read("/root/a", size, modified)
        .await
        .unwrap();
    let mut bytes = Vec::new();
    handle.stream.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, CONTENT);
    for (path, reported) in [("/root/shrunk", size + 1), ("/root/grew", size - 1)] {
        let mut changed = client
            .open_mapped_read(path, reported, modified)
            .await
            .unwrap();
        assert!(changed.stream.read_to_end(&mut Vec::new()).await.is_err());
    }
}
