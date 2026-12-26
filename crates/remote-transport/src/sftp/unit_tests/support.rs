//! Shared SFTP test fixtures.
//!
//! Memory servers and setup helpers used by more than one test group live
//! here so behaviour stays identical across groups.

use super::prelude::*;

use crate::RemoteTransportMapping;
use std::collections::BTreeMap;
#[derive(Clone, Default)]
pub(super) struct MemorySftpServer {
    pub(super) files: Arc<TokioMutex<HashMap<String, Vec<u8>>>>,
    listed: bool,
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
        Ok(Version::new())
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
        Ok(memory_ok(id))
    }
    async fn read(
        &mut self,
        id: u32,
        handle: russh_sftp::protocol::SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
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
