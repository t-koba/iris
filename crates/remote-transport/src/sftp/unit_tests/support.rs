//! Shared SFTP test fixtures.
//!
//! Memory servers and setup helpers used by more than one test group live
//! here so behaviour stays identical across groups.

use super::prelude::*;

use crate::RemoteTransportMapping;
use russh_sftp::protocol::{Attrs, Packet};
use std::collections::BTreeMap;
#[derive(Clone, Default)]
pub(super) struct MemorySftpServer {
    pub(super) files: Arc<TokioMutex<HashMap<String, Vec<u8>>>>,
    listed: bool,
    // One shared stage for exercising failed server-side durability.
    stage: Option<std::path::PathBuf>,
    advertise_sync: bool,
    sync_success: bool,
    open_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
    close_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
    stale_reads: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl MemorySftpServer {
    pub(super) fn staged(
        stage: std::path::PathBuf,
        open_count: Arc<std::sync::atomic::AtomicUsize>,
        close_count: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            stage: Some(stage),
            advertise_sync: true,
            sync_success: true,
            open_count: Some(open_count),
            close_count: Some(close_count),
            ..Default::default()
        }
    }

    pub(super) fn with_stale_reads(
        mut self,
        remaining: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.stale_reads = Some(remaining);
        self
    }
}

pub(in crate::sftp) fn memory_ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

impl russh_sftp::server::Handler for MemorySftpServer {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        if self.advertise_sync {
            version
                .extensions
                .insert("fsync@openssh.com".into(), "1".into());
        }
        Ok(version)
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        _: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        assert_eq!(request, "fsync@openssh.com");
        if self.sync_success {
            Ok(Packet::Status(memory_ok(id)))
        } else {
            Err(StatusCode::PermissionDenied.into())
        }
    }

    async fn lstat(&mut self, id: u32, _: String) -> Result<Attrs, Self::Error> {
        let meta = self
            .stage
            .as_ref()
            .ok_or(StatusCode::NoSuchFile)?
            .metadata()
            .unwrap();
        Ok(Attrs {
            id,
            attrs: (&meta).into(),
        })
    }

    async fn fstat(&mut self, id: u32, _: HandleId) -> Result<Attrs, Self::Error> {
        self.lstat(id, String::new()).await
    }

    async fn write(
        &mut self,
        id: u32,
        _: HandleId,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        use std::io::{Seek, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(self.stage.as_ref().unwrap())
            .unwrap();
        file.seek(std::io::SeekFrom::Start(offset)).unwrap();
        file.write_all(&data).unwrap();
        Ok(memory_ok(id))
    }
    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        self.listed = false;
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn readdir(
        &mut self,
        id: u32,
        handle: russh_sftp::protocol::SftpHandle,
    ) -> Result<Name, Self::Error> {
        if std::mem::replace(&mut self.listed, true) {
            return Err(StatusCode::Eof.into());
        }
        let prefix = format!("{}/", std::str::from_utf8(handle.as_bytes()).unwrap());
        let mut children = BTreeMap::new();
        for (path, data) in self.files.lock().await.iter() {
            if let Some(relative) = path.strip_prefix(&prefix) {
                let mut attrs = FileAttributes::empty();
                let name = if let Some((dir, _)) = relative.split_once('/') {
                    attrs.set_dir(true);
                    dir
                } else {
                    attrs.set_regular(true);
                    attrs.size = Some(data.len() as u64);
                    relative
                };
                children.insert(name.to_string(), attrs);
            }
        }
        Ok(Name {
            id,
            files: children
                .into_iter()
                .map(|(name, attrs)| File::new(name, attrs))
                .collect(),
        })
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        Ok(Name {
            id,
            files: vec![File::new(path, FileAttributes::empty())],
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        _flags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if let Some(count) = &self.open_count {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Handle {
            id,
            handle: filename.into(),
        })
    }
    async fn close(
        &mut self,
        id: u32,
        _handle: russh_sftp::protocol::SftpHandle,
    ) -> Result<Status, Self::Error> {
        if let Some(count) = &self.close_count {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(memory_ok(id))
    }
    async fn read(
        &mut self,
        id: u32,
        handle: russh_sftp::protocol::SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        if let Some(stage) = &self.stage {
            let bytes = std::fs::read(stage).unwrap();
            let start = offset as usize;
            if start >= bytes.len() {
                return Err(StatusCode::Eof.into());
            }
            let end = start.saturating_add(len as usize).min(bytes.len());
            if self.stale_reads.as_ref().is_some_and(|remaining| {
                remaining
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |count| count.checked_sub(1),
                    )
                    .is_ok()
            }) {
                return Ok(Data {
                    id,
                    data: vec![0; end - start],
                });
            }
            return Ok(Data {
                id,
                data: bytes[start..end].to_vec(),
            });
        }
        let files = self.files.lock().await;
        let file = files
            .get(std::str::from_utf8(handle.as_bytes()).unwrap())
            .ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        if start >= file.len() {
            return Err(StatusCode::Eof.into());
        }
        let short_read_limit = 31_337usize;
        let end = start
            .saturating_add(len as usize)
            .min(start + short_read_limit)
            .min(file.len());
        Ok(Data {
            id,
            data: file[start..end].to_vec(),
        })
    }
}

pub(in crate::sftp) fn mapping_with_auth(auth: SshAuthKind) -> RemoteTransportMapping {
    RemoteTransportMapping {
        id: "mapping-1".into(),
        local_mount_path: "/Volumes/share".into(),
        host: "nas.local".into(),
        ssh_port: 2222,
        ssh_username: "alice".into(),
        remote_base_path: "/volume1/share".into(),
        auth,
        ssh_identity_file: "/Users/alice/.ssh/id_ed25519".into(),
        ssh_password: "top-secret-passphrase".into(),
        enabled: true,
        auto_detected: false,
        notes: String::new(),
    }
}

#[tokio::test]
async fn staged_upload_rejects_source_bytes_beyond_the_declared_length() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut stage = tokio::fs::File::from_std(file.reopen().unwrap());
    let (stream, server) = tokio::io::duplex(4096);
    russh_sftp::server::run(
        server,
        MemorySftpServer {
            stage: Some(file.path().to_owned()),
            ..Default::default()
        },
    )
    .await;
    let client = SftpClient::init(stream, None).await.unwrap();
    let mut input = &b"payload+"[..];
    let error = client
        .try_upload_stage(
            "/stage",
            &mut stage,
            Pin::<&mut &[u8]>::new(&mut input),
            7,
            StageUpload::Copy,
        )
        .await
        .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "upload source grew");
    assert_eq!(std::fs::read(file.path()).unwrap(), b"payload");
}

#[tokio::test]
async fn staged_move_skips_zero_ranges_without_changing_file_bytes() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut stage = tokio::fs::File::from_std(file.reopen().unwrap());
    let mut payload = vec![0; 64 * 1024];
    payload[16 * 1024..32 * 1024].fill(0x5a);
    let mut input = payload.as_slice();
    let (stream, server) = tokio::io::duplex(4096);
    russh_sftp::server::run(
        server,
        MemorySftpServer {
            stage: Some(file.path().to_owned()),
            advertise_sync: true,
            sync_success: true,
            ..Default::default()
        },
    )
    .await;
    let client = SftpClient::init(stream, None).await.unwrap();

    assert!(client
        .try_upload_stage(
            "/stage",
            &mut stage,
            Pin::<&mut &[u8]>::new(&mut input),
            payload.len() as u64,
            StageUpload::Move {
                readback: None,
                trace: None
            },
        )
        .await
        .expect("staged move"));

    assert!(input.is_empty());
    assert_eq!(std::fs::read(file.path()).unwrap(), payload);
}

#[tokio::test]
async fn move_falls_back_before_writing_but_fails_after_rejected_sync() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut stage = tokio::fs::File::from_std(file.reopen().unwrap());
    let mut input = &b"payload"[..];
    for advertise_sync in [false, true] {
        let (stream, server) = tokio::io::duplex(4096);
        russh_sftp::server::run(
            server,
            MemorySftpServer {
                stage: Some(file.path().to_owned()),
                advertise_sync,
                ..Default::default()
            },
        )
        .await;
        let client = SftpClient::init(stream, None).await.unwrap();
        let result = client
            .try_upload_stage(
                "/stage",
                &mut stage,
                Pin::<&mut &[u8]>::new(&mut input),
                7,
                StageUpload::Move {
                    readback: None,
                    trace: None,
                },
            )
            .await;
        if !advertise_sync {
            assert!(!result.unwrap());
            assert_eq!(input, b"payload");
            assert_eq!(file.as_file().metadata().unwrap().len(), 0);
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(error.get_ref().and_then(|e| e.downcast_ref::<SftpError>()),
                Some(SftpError::Status(status)) if status.status_code == StatusCode::PermissionDenied)
            );
            assert_eq!(std::fs::read(file.path()).unwrap(), b"payload");
        }
    }
}
