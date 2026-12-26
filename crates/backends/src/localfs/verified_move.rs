//! Unix cross-filesystem regular-file move. Never trust a mapping's size and
//! time match as authorization to remove a source. Keep both inodes open.
use super::move_pin::{expected_file_id, selected_entry};
use super::stable_id::get_stable_id_from_metadata;
use super::staged_write::WriteDestination;
use iris_core_domain::types::object::{ObjectRef, StableId};
use iris_core_domain::types::read_handle::ReadHandle;
use iris_platform_integration::trash::TrashSource;
use ring::digest::{Context, Digest, SHA256};
use std::fs::Metadata;
use std::future::Future;
use std::io::{self, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

pub struct VerifiedMove {
    source: TrashSource,
    downloaded: Arc<OnceLock<Digest>>,
    cancel: CancellationToken,
    // Keep the cleanup owner, not a second open file: NFS can leave a
    // .nfs entry if the private name is unlinked before the last close.
    verified: OnceLock<(WriteDestination, Metadata)>,
}

struct BoundReader {
    stream: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    hash: Context,
    downloaded: Arc<OnceLock<Digest>>,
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
            let _ = this.downloaded.set(this.hash.clone().finish());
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
            downloaded: Default::default(),
            cancel,
            verified: OnceLock::new(),
        })
    }

    pub fn metadata(&self) -> &Metadata {
        self.source.metadata()
    }

    pub fn read(&self) -> io::Result<ReadHandle> {
        Ok(ReadHandle {
            stream: Box::pin(tokio::fs::File::from_std(self.source.reader()?)),
            content_length: Some(self.metadata().len()),
            content_range: None,
        })
    }

    /// Only hash a stream opened by the trusted transport through the fresh
    /// mounted name. Ordinary path opens still require full source comparison.
    pub async fn mapped_read<F: Future<Output = Option<ReadHandle>>>(
        self: &Arc<Self>,
        open: impl FnOnce(String) -> F,
    ) -> Option<ReadHandle> {
        let guard = self.clone();
        let alias = tokio::task::spawn_blocking(move || guard.source.read_alias())
            .await
            .ok()?
            .ok()?;
        let handle = open(alias.name().to_owned()).await;
        let guard = self.clone();
        tokio::task::spawn_blocking(move || alias.close(&guard.source))
            .await
            .ok()?
            .ok()?;
        let mut handle = handle?;
        if handle.content_length != Some(self.metadata().len()) {
            return None;
        }
        handle.stream = Box::pin(BoundReader {
            stream: handle.stream,
            hash: Context::new(&SHA256),
            downloaded: self.downloaded.clone(),
        });
        Some(handle)
    }

    pub(super) fn verify(&self, target: WriteDestination) -> io::Result<&WriteDestination> {
        let mut stage = target.verification_file()?;
        let mut original = self.source.reader()?;
        #[cfg(target_os = "macos")]
        {
            copy_attributes(&original, stage)?;
            original.rewind()?;
        }
        stage.rewind()?;
        let mut hash = self.downloaded.get().map(|_| Context::new(&SHA256));
        let mut right = vec![0; 256 * 1024];
        let mut left = if hash.is_none() {
            vec![0; right.len()]
        } else {
            Vec::new()
        };
        let before = stage.metadata()?;
        if before.len() != self.metadata().len() {
            return Err(io::Error::other("wrong move length"));
        }
        let mut remaining = before.len();
        while remaining != 0 {
            check_cancel(&self.cancel)?;
            let n = remaining.min(right.len() as u64) as usize;
            stage.read_exact(&mut right[..n])?;
            if let Some(hash) = hash.as_mut() {
                hash.update(&right[..n]);
            } else {
                original.read_exact(&mut left[..n])?;
                if left[..n] != right[..n] {
                    return Err(io::Error::other("move verification failed"));
                }
            }
            remaining -= n as u64;
        }
        if let Some(hash) = hash {
            if self.downloaded.get().map(AsRef::as_ref) != Some(hash.finish().as_ref()) {
                return Err(io::Error::other("download verification failed"));
            }
        }
        self.source.revalidate()?;
        let after = stage.metadata()?;
        if (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec()) {
            return Err(io::Error::other("stage changed during verification"));
        }
        use std::os::unix::fs::PermissionsExt;
        // A move must not publish a private source with broader read access.
        let mode = (before.mode() | 0o111) & self.metadata().mode() & 0o777;
        if mode != before.mode() & 0o7777 {
            stage.set_permissions(std::fs::Permissions::from_mode(mode))?;
            if stage.metadata()?.mode() & 0o7777 != mode {
                return Err(io::Error::other("cannot preserve file permissions"));
            }
        }
        stage.set_modified(self.metadata().modified()?)?;
        stage.sync_all()?;
        let verified = stage.metadata()?;
        check_cancel(&self.cancel)?;
        self.verified
            .set((target, verified))
            .map_err(|_| io::Error::other("move already verified"))?;
        Ok(&self.verified.get().expect("just verified").0)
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
            if !installed.is_file()
                || installed.dev() != verified.dev()
                || installed.ino() != verified.ino()
                || installed.len() != verified.len()
                || installed.modified()? != verified.modified()?
                || target.verification_file()?.metadata()?.nlink() == 0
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
