//! Unix cross-filesystem regular-file move. Never trust a mapping's size and
//! time match as authorization to remove a source. Keep both inodes open.
use super::move_pin::{expected_file_id, selected_entry};
use super::stable_id::get_stable_id_from_metadata;
use super::staged_write::{move_permissions, WriteDestination};
use super::PendingCleanup;
use blake3::{Hash, Hasher};
use iris_core_domain::types::object::{ObjectRef, StableId};
use iris_core_domain::types::read_handle::ReadHandle;
use iris_platform_integration::trash::TrashSource;
use std::fs::Metadata;
use std::future::Future;
use std::io::{self, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

pub struct VerifiedMove {
    source: TrashSource,
    source_hash: Arc<OnceLock<Hash>>,
    source_hash_ready: Arc<tokio::sync::Notify>,
    cancel: CancellationToken,
    // Keep the cleanup owner, not a second open file: NFS can leave a
    // .nfs entry if the private name is unlinked before the last close.
    verified: OnceLock<(WriteDestination, Metadata)>,
    installed_change: OnceLock<(i64, i64)>,
}

pub(super) struct Readback {
    guard: Arc<VerifiedMove>,
    before: Option<Metadata>,
}

#[async_trait::async_trait]
impl iris_core_domain::types::read_handle::StageReadback for Readback {
    async fn verify(
        &mut self,
        stage: &tokio::fs::File,
        stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
    ) -> io::Result<()> {
        self.before = None;
        use tokio::io::AsyncReadExt;

        let mut hasher = Hasher::new();
        let mut bytes = vec![0; 256 * 1024];
        loop {
            let count = tokio::select! {
                _ = self.guard.cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                count = stream.read(&mut bytes) => count?,
            };
            if count == 0 {
                break;
            }
            hasher.update(&bytes[..count]);
        }
        if hasher.finalize() != self.guard.observed_source_hash().await? {
            return Err(io::Error::other("move readback verification failed"));
        }
        // The stream may have been supplied while later writes were still in
        // flight. Only now, at its EOF, is every range acknowledged, so the
        // stage revision beside the verified bytes is the completed stage.
        let expected = self.guard.metadata().len();
        let file = stage.try_clone().await?.into_std().await;
        self.before = tokio::task::spawn_blocking(move || {
            let size = super::staged_write::fresh_stage_size(&file)?;
            let meta = file.metadata()?;
            Ok::<_, io::Error>((size == meta.len() && meta.len() == expected).then_some(meta))
        })
        .await??;
        Ok(())
    }
}

impl Readback {
    pub(super) fn new(guard: &Arc<VerifiedMove>) -> Self {
        Self {
            guard: guard.clone(),
            before: None,
        }
    }

    fn matches(self, stage: &Metadata) -> bool {
        // On incoherent mounts compare through the refreshed stage instead.
        self.before.is_some_and(|meta| same_revision(&meta, stage))
    }
}

fn same_revision(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && (a.mtime(), a.mtime_nsec()) == (b.mtime(), b.mtime_nsec())
        && (a.ctime(), a.ctime_nsec()) == (b.ctime(), b.ctime_nsec())
}

struct BoundReader {
    stream: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    hash: Hasher,
    source_hash: Arc<OnceLock<Hash>>,
    source_hash_ready: Arc<tokio::sync::Notify>,
}

impl tokio::io::AsyncRead for BoundReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        let start = buf.filled().len();
        std::task::ready!(this.stream.as_mut().poll_read(cx, buf))?;
        if buf.filled().len() == start && buf.remaining() != 0 {
            if this.source_hash.set(this.hash.finalize()).is_ok() {
                this.source_hash_ready.notify_one();
            }
        } else {
            this.hash.update(&buf.filled()[start..]);
        }
        std::task::Poll::Ready(Ok(()))
    }
}

fn check_cancel(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

impl VerifiedMove {
    pub fn open(root: &Path, selected: &ObjectRef, cancel: CancellationToken) -> io::Result<Self> {
        let path = selected_entry(root, selected).map_err(io::Error::other)?;
        let expected = expected_file_id(selected).map_err(io::Error::other)?;
        let source = TrashSource::open(&path)?;
        if let Some(expected) = expected {
            let actual =
                get_stable_id_from_metadata(&path, source.metadata()).map_err(io::Error::other)?;
            if &actual != expected {
                return Err(io::Error::other("selected move source was replaced"));
            }
        }
        if !source.metadata().is_file() {
            return Err(io::Error::other("move requires a regular file"));
        }
        Ok(Self {
            source,
            source_hash: Default::default(),
            source_hash_ready: Default::default(),
            cancel,
            verified: OnceLock::new(),
            installed_change: OnceLock::new(),
        })
    }

    pub fn metadata(&self) -> &Metadata {
        self.source.metadata()
    }

    pub fn read(&self) -> io::Result<ReadHandle> {
        let handle = ReadHandle::buffered_file(
            tokio::fs::File::from_std(self.source.reader()?),
            self.metadata().len(),
            None,
        );
        Ok(self.observe_source(handle))
    }

    /// Bind the SSH reader to the held original via a fresh mounted name.
    pub async fn mapped_read<F: Future<Output = Option<ReadHandle>>>(
        self: &Arc<Self>,
        open: impl FnOnce(String) -> F,
    ) -> Option<ReadHandle> {
        let guard = self.clone();
        let (name, pending) = tokio::task::spawn_blocking(move || {
            check_cancel(&guard.cancel)?;
            let alias = guard.source.read_alias()?;
            Ok::<_, io::Error>((
                alias.name().to_owned(),
                PendingCleanup(Some((alias, guard))),
            ))
        })
        .await
        .ok()?
        .ok()?;
        let handle = open(name).await;
        let (alias, guard) = pending.take();
        tokio::task::spawn_blocking(move || alias.close(&guard.source))
            .await
            .ok()?
            .ok()?;
        let handle = handle?;
        if handle.content_length != Some(self.metadata().len()) {
            return None;
        }
        Some(self.observe_source(handle))
    }

    // Hash bytes as the pinned source is consumed. The digest verifies the
    // staged destination without rereading the source on a parallel path.
    fn observe_source(&self, mut handle: ReadHandle) -> ReadHandle {
        handle.stream = Box::pin(BoundReader {
            stream: handle.stream,
            hash: Hasher::new(),
            source_hash: self.source_hash.clone(),
            source_hash_ready: self.source_hash_ready.clone(),
        });
        handle
    }

    async fn observed_source_hash(&self) -> io::Result<Hash> {
        loop {
            let notified = self.source_hash_ready.notified();
            if let Some(hash) = self.source_hash.get() {
                return Ok(*hash);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                _ = notified => {}
            }
        }
    }

    pub(super) fn verify(
        &self,
        target: WriteDestination,
        readback: Option<Readback>,
    ) -> io::Result<&WriteDestination> {
        let mut stage = target.verification_file()?;
        #[cfg(target_os = "macos")]
        let original = self.source.reader()?;
        let before = stage.metadata()?;
        if before.len() != self.metadata().len() {
            return Err(io::Error::other("wrong move length"));
        }
        if !readback.is_some_and(|comparison| comparison.matches(&before)) {
            stage.rewind()?;
            let digest = self.source_hash.get();
            let mut bytes = vec![0; before.len().min(256 * 1024) as usize];
            // A complete source stream already supplied its digest through EOF.
            // Only an interrupted or partial stream needs a second source open.
            let mut comparison = if digest.is_none() {
                #[cfg(target_os = "linux")]
                let original = self.source.reader()?;
                #[cfg(target_os = "macos")]
                let original = &original;
                Some((original, vec![0; bytes.len()]))
            } else {
                None
            };
            let mut hash = Hasher::new();
            let mut remaining = before.len();
            while remaining != 0 {
                check_cancel(&self.cancel)?;
                let n = remaining.min(bytes.len() as u64) as usize;
                let chunk = &mut bytes[..n];
                stage.read_exact(chunk)?;
                if let Some((original, check)) = &mut comparison {
                    original.read_exact(&mut check[..n])?;
                    if check[..n] != *chunk {
                        return Err(io::Error::other("move verification failed"));
                    }
                } else {
                    hash.update(chunk);
                }
                remaining -= n as u64;
            }
            if let Some(expected) = digest {
                if &hash.finalize() != expected {
                    return Err(io::Error::other("move verification failed"));
                }
            }
        }
        if !same_revision(&before, &stage.metadata()?) {
            return Err(io::Error::other("stage changed during verification"));
        }
        #[cfg(target_os = "macos")]
        copy_attributes(&original, stage)?;
        use std::os::unix::fs::PermissionsExt;
        // A move must not publish a private source with broader read access.
        let mode = (before.mode() | 0o111)
            & move_permissions(self.metadata().mode(), self.metadata().gid(), before.gid());
        if mode != before.mode() & 0o7777 {
            stage.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        stage.set_modified(self.metadata().modified()?)?;
        // Our attribute updates change ctime. Bind the result before the
        // potentially slow sync, not to whatever is present after it.
        let verified = stage.metadata()?;
        if verified.mode() & 0o7777 != mode
            || verified.gid() != before.gid()
            || verified.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(io::Error::other("cannot preserve file permissions"));
        }
        check_cancel(&self.cancel)?;
        stage.sync_all()?;
        self.source.revalidate()?;
        if verified.len() != before.len() || !same_revision(&verified, &stage.metadata()?) {
            return Err(io::Error::other("stage changed while saving move"));
        }
        check_cancel(&self.cancel)?;
        self.verified
            .set((target, verified))
            .map_err(|_| io::Error::other("move already verified"))?;
        Ok(&self.verified.get().expect("just verified").0)
    }

    // LINK and RENAME can themselves change ctime. Sample the held inode
    // immediately after publication, before the relay can pause for Resume.
    pub(super) fn record_install(&self) -> io::Result<()> {
        let (target, _) = self
            .verified
            .get()
            .ok_or_else(|| io::Error::other("missing verified stage"))?;
        let meta = target.verification_file()?.metadata()?;
        self.installed_change
            .set((meta.ctime(), meta.ctime_nsec()))
            .map_err(|_| io::Error::other("move already installed"))
    }

    /// Only after the no-replace install has succeeded. An interrupted commit
    /// leaves the complete destination and never retries source disposition.
    pub fn finish(self, dst: &Path) -> io::Result<StableId> {
        let (target, verified) = self
            .verified
            .into_inner()
            .ok_or_else(|| io::Error::other("missing verified stage"))?;
        let id = get_stable_id_from_metadata(dst, &verified).map_err(io::Error::other)?;
        self.source.trash_if(|| {
            let installed = std::fs::symlink_metadata(dst)?;
            let held = target.verification_file()?.metadata()?;
            if !installed.is_file()
                || installed.dev() != verified.dev()
                || installed.ino() != verified.ino()
                || installed.len() != verified.len()
                || installed.modified()? != verified.modified()?
                || held.nlink() == 0
                || self.installed_change.get() != Some(&(held.ctime(), held.ctime_nsec()))
            {
                return Err(io::Error::other(
                    "verified destination changed; source retained",
                ));
            }
            check_cancel(&self.cancel)
        })?;
        Ok(id)
    }
}

#[cfg(target_os = "macos")]
fn copy_attributes(source: &std::fs::File, stage: &std::fs::File) -> io::Result<()> {
    use rustix::fs::{
        copyfile_state_alloc, copyfile_state_free, fcopyfile, fgetxattr_query, CopyfileFlags,
    };
    // Preserve resource forks, Finder metadata and quarantine without
    // importing ownership or special permissions from a mounted share.
    let state = copyfile_state_alloc()?;
    // SAFETY: fresh state is exclusively owned here and freed once on both paths.
    unsafe {
        let copied = fcopyfile(source, stage, state, CopyfileFlags::XATTR);
        copyfile_state_free(state)?;
        copied?;
    }
    for name in ["com.apple.ResourceFork", "com.apple.quarantine"] {
        let size = match fgetxattr_query(source, name) {
            Err(rustix::io::Errno::NOATTR | rustix::io::Errno::NOTSUP) => continue,
            result => result?,
        };
        if size != fgetxattr_query(stage, name)? {
            return Err(io::Error::other("incomplete file attribute"));
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn move_preserves_resource_fork_without_replacing_staged_data() {
    let source = tempfile::NamedTempFile::new().unwrap();
    let stage = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(source.path().join("..namedfork/rsrc"), b"fork").unwrap();
    std::fs::write(stage.path(), b"staged").unwrap();
    copy_attributes(source.as_file(), stage.as_file()).unwrap();
    assert_eq!(std::fs::read(stage.path()).unwrap(), b"staged");
    assert_eq!(
        std::fs::read(stage.path().join("..namedfork/rsrc")).unwrap(),
        b"fork"
    );
}
