//! Shared SFTP test fixtures.
//!
//! Memory servers and setup helpers used by more than one test group live
//! here so behaviour stays identical across groups.

use super::prelude::*;

#[derive(Default)]
pub(super) struct MemoryFaults {
    pub(super) probes: usize,
    pub(super) fail_probe_at: Option<usize>,
    pub(super) closes: usize,
    pub(super) fail_close_at: Option<usize>,
    pub(super) fail_publish_reply_for: Option<String>,
    pub(super) fail_publish: bool,
    pub(super) fail_remove: bool,
    pub(super) fail_io: bool,
    pub(super) pause_io: bool,
    pub(super) no_posix_rename: bool,
    pub(super) occupy_staging: bool,
    pub(super) modes: HashMap<String, Option<u32>>,
    pub(super) fail_lstat: bool,
    pub(super) fail_fstat: bool,
    pub(super) omit_fstat_mode: bool,
    pub(super) ignore_open_mode: bool,
    pub(super) create_umask: u32,
    pub(super) fail_fsetstat: bool,
    pub(super) ignore_fsetstat: bool,
    pub(super) mode_changes: usize,
    pub(super) final_mode_fault: Option<&'static str>,
    pub(super) path_mode_changes: Vec<u32>,
    pub(super) closed_modes: Vec<Option<u32>>,
    pub(super) lstatted: Vec<String>,
    pub(super) written_modes: Vec<Option<u32>>,
    pub(super) broaden_mode_on_write: bool,
    pub(super) listed: HashSet<String>,
    pub(super) opened: Vec<String>,
    pub(super) published: Vec<String>,
    pub(super) removed: Vec<String>,
    pub(super) injected_names: Vec<String>,
}

#[derive(Clone, Default)]
pub(super) struct MemorySftpServer {
    pub(super) files: Arc<TokioMutex<HashMap<String, Vec<u8>>>>,
    pub(super) faults: Arc<Mutex<MemoryFaults>>,
    pub(super) io_started: Arc<tokio::sync::Notify>,
    pub(super) io_resume: Arc<tokio::sync::Notify>,
}

pub(in crate::sftp) fn memory_ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

impl MemorySftpServer {
    async fn check_io(&self, offset: u64) -> Result<(), StatusReply> {
        let (pause, fail) = {
            let faults = self.faults.lock().unwrap();
            (faults.pause_io, faults.fail_io)
        };
        if pause {
            self.io_started.notify_one();
            self.io_resume.notified().await;
        }
        if fail && offset >= SFTP_PIPELINE_CHUNK_BYTES as u64 {
            return Err(StatusCode::Failure.with_message("injected transfer failure"));
        }
        Ok(())
    }

    async fn publish(
        &self,
        id: u32,
        old: String,
        new: String,
        replace: bool,
    ) -> Result<Status, StatusReply> {
        if self.faults.lock().unwrap().fail_publish {
            return Err(StatusCode::Failure.with_message("injected rename failure"));
        }
        let mut files = self.files.lock().await;
        if !replace && files.contains_key(&new) {
            return Err(StatusCode::Failure.with_message("destination exists"));
        }
        let data = files.remove(&old).ok_or(StatusCode::NoSuchFile)?;
        files.insert(new.clone(), data);
        let mut faults = self.faults.lock().unwrap();
        let mode = faults.modes.remove(&old).unwrap_or(Some(0o100644));
        faults.modes.insert(new.clone(), mode);
        faults.published.push(new.clone());
        if faults.fail_publish_reply_for.as_deref() == Some(&new) {
            faults.fail_publish_reply_for = None;
            return Err(
                StatusCode::Failure.with_message("connection reset (injected after rename)")
            );
        }
        Ok(memory_ok(id))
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
        if !self.faults.lock().unwrap().no_posix_rename {
            version
                .extensions
                .insert("posix-rename@openssh.com".into(), "1".into());
        }
        Ok(version)
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        if request != "posix-rename@openssh.com" {
            return Err(StatusCode::OpUnsupported.into());
        }
        let mut input = data.as_slice();
        let mut paths = Vec::new();
        for _ in 0..2 {
            let length = u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
            paths.push(String::from_utf8(input[4..4 + length].to_vec()).unwrap());
            input = &input[4 + length..];
        }
        assert!(input.is_empty());
        self.publish(id, paths[0].clone(), paths[1].clone(), true)
            .await
            .map(Packet::Status)
    }

    async fn rename(&mut self, id: u32, old: String, new: String) -> Result<Status, Self::Error> {
        self.publish(id, old, new, false).await
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        {
            let mut faults = self.faults.lock().unwrap();
            faults.removed.push(filename.clone());
            if faults.fail_remove {
                return Err(StatusCode::Failure.with_message("injected cleanup failure"));
            }
            faults.modes.remove(&filename);
        }
        self.files
            .lock()
            .await
            .remove(&filename)
            .ok_or(StatusCode::NoSuchFile)?;
        Ok(memory_ok(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        _path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        Ok(memory_ok(id))
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let files = self.files.lock().await;
        let data = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(data.len() as u64);
        let faults = self.faults.lock().unwrap();
        if faults.final_mode_fault == Some("verify")
            && path.contains(".iris-sftp-")
            && faults.path_mode_changes.iter().any(|mode| *mode != 0o600)
        {
            return Err(StatusCode::Failure.into());
        }
        attrs.permissions = faults.modes.get(&path).copied().unwrap_or(Some(0o100644));
        Ok(Attrs { id, attrs })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        {
            let mut faults = self.faults.lock().unwrap();
            faults.lstatted.push(path.clone());
            if faults.fail_lstat {
                return Err(StatusCode::PermissionDenied.into());
            }
        }
        self.stat(id, path).await
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        if self.faults.lock().unwrap().fail_fstat {
            return Err(StatusCode::OpUnsupported.into());
        }
        let mut reply = self.stat(id, handle).await?;
        if self.faults.lock().unwrap().omit_fstat_mode {
            reply.attrs.permissions = None;
        }
        Ok(reply)
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let mut faults = self.faults.lock().unwrap();
        faults.mode_changes += 1;
        if faults.fail_fsetstat {
            return Err(StatusCode::PermissionDenied.into());
        }
        assert!(attrs.uid.is_none() && attrs.gid.is_none());
        let mode = attrs.permissions.expect("permissions-only FSETSTAT");
        assert_eq!(mode & !0o777, 0, "no privilege or type bits copied");
        if !faults.ignore_fsetstat {
            faults.modes.insert(handle, Some(0o100000 | mode));
        }
        Ok(memory_ok(id))
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if !self.files.lock().await.contains_key(&path) {
            return Err(StatusCode::NoSuchFile.into());
        }
        let mut faults = self.faults.lock().unwrap();
        assert!(attrs.uid.is_none() && attrs.gid.is_none());
        let mode = attrs.permissions.expect("permissions-only SETSTAT");
        assert_eq!(mode & !0o777, 0, "no privilege or type bits copied");
        assert!(faults.closes > 0, "path chmod must follow CLOSE");
        faults.path_mode_changes.push(mode);
        let fault = if mode == 0o600 {
            None // best-effort re-private must still work after restoration fails
        } else {
            faults.final_mode_fault
        };
        if fault == Some("denied") {
            return Err(StatusCode::PermissionDenied.into());
        }
        if fault != Some("ignored") {
            let applied = if fault == Some("wrong") { 0o666 } else { mode };
            faults.modes.insert(path, Some(0o100000 | applied));
        }
        if fault == Some("lost-reply") {
            return Err(StatusCode::Failure.into());
        }
        Ok(memory_ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        self.faults.lock().unwrap().listed.remove(&path);
        Ok(Handle { id, handle: path })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        if !self.faults.lock().unwrap().listed.insert(handle.clone()) {
            return Err(StatusCode::Eof.into());
        }
        let injected = self.faults.lock().unwrap().injected_names.clone();
        let prefix = format!("{handle}/");
        let mut children = BTreeMap::new();
        for name in injected {
            let mut attrs = FileAttributes::empty();
            attrs.set_regular(true);
            attrs.size = Some(0);
            children.insert(name, attrs);
        }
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
        let mut faults = self.faults.lock().unwrap();
        faults.probes += 1;
        if faults.fail_probe_at == Some(faults.probes) {
            faults.fail_probe_at = None;
            return Err(
                StatusCode::Failure.with_message("connection reset (injected before entry)")
            );
        }
        Ok(Name {
            id,
            files: vec![File::new(path, FileAttributes::empty())],
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        self.faults.lock().unwrap().opened.push(filename.clone());
        let mut files = self.files.lock().await;
        if flags.contains(OpenFlags::EXCLUDE) {
            if self.faults.lock().unwrap().occupy_staging {
                files.insert(filename.clone(), b"not owned by Iris".to_vec());
            }
            if files.contains_key(&filename) {
                return Err(StatusCode::Failure.with_message("exclusive create collision"));
            }
        }
        if flags.contains(OpenFlags::TRUNCATE) {
            files.insert(filename.clone(), Vec::new());
        } else if !files.contains_key(&filename) && !flags.contains(OpenFlags::CREATE) {
            return Err(StatusCode::NoSuchFile.into());
        } else {
            files.entry(filename.clone()).or_default();
        }
        if flags.contains(OpenFlags::CREATE) {
            let mut faults = self.faults.lock().unwrap();
            assert!(attrs.uid.is_none() && attrs.gid.is_none());
            let mode = if faults.ignore_open_mode {
                0o644
            } else {
                attrs.permissions.unwrap_or(0o644) & !faults.create_umask
            };
            faults.modes.insert(filename.clone(), Some(0o100000 | mode));
        }
        Ok(Handle {
            id,
            handle: filename,
        })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        let mut faults = self.faults.lock().unwrap();
        let mode = faults.modes.get(&handle).copied().flatten();
        faults.closed_modes.push(mode);
        faults.closes += 1;
        if faults.fail_close_at == Some(faults.closes) {
            faults.fail_close_at = None;
            return Err(StatusCode::Failure.with_message("connection reset (injected after close)"));
        }
        Ok(memory_ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        self.check_io(offset).await?;
        let files = self.files.lock().await;
        let file = files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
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

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        self.check_io(offset).await?;
        let mut files = self.files.lock().await;
        let file = files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        {
            let mut faults = self.faults.lock().unwrap();
            let mode = faults.modes.get(&handle).copied().flatten();
            faults.written_modes.push(mode);
            if faults.broaden_mode_on_write {
                faults.modes.insert(handle.clone(), Some(0o100666));
            }
        }
        let start = offset as usize;
        let end = start.saturating_add(data.len());
        if file.len() < end {
            file.resize(end, 0);
        }
        file[start..end].copy_from_slice(&data);
        Ok(memory_ok(id))
    }
}

pub(super) async fn memory_sftp_session() -> (Arc<SftpTransferSession>, MemorySftpServer) {
    memory_sftp_with_server(MemorySftpServer::default()).await
}

pub(super) async fn memory_sftp_with_server(
    handler: MemorySftpServer,
) -> (Arc<SftpTransferSession>, MemorySftpServer) {
    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    russh_sftp::server::run(server, handler.clone()).await;
    let session = RawSftpSession::new(client);
    let session = SftpTransferSession::init(session)
        .await
        .expect("initialize memory SFTP");
    (session, handler)
}

pub(super) async fn memory_control_session(server: &MemorySftpServer) -> SftpSession {
    let (client, stream) = tokio::io::duplex(4 * 1024 * 1024);
    russh_sftp::server::run(stream, server.clone()).await;
    SftpSession::new(client)
        .await
        .expect("memory control session")
}

pub(in crate::sftp) fn mapping_with_auth(auth: SshAuthKind) -> RemoteTransportMapping {
    RemoteTransportMapping {
        id: "mapping-1".into(),
        local_mount_path: "/Volumes/share".into(),
        host: "nas.local".into(),
        ssh_port: 2222,
        ssh_username: "alice".into(),
        remote_base_path: "/volume1/share".into(),
        transport: RemoteTransportKind::Sftp,
        auth,
        ssh_identity_file: "/Users/alice/.ssh/id_ed25519".into(),
        ssh_password: "top-secret-passphrase".into(),
        enabled: true,
        auto_detected: false,
        notes: String::new(),
    }
}
