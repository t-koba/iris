//! Unix cross-filesystem regular-file move. Never trust a mapping's size and
//! time match as authorization to remove a source. Keep both inodes open.
use super::move_pin::{expected_file_id, selected_entry};
use super::stable_id::get_stable_id_from_metadata;
use super::staged_write::WriteDestination;
use iris_core_domain::types::object::{ObjectRef, StableId};
use iris_core_domain::types::read_handle::ReadHandle;
use iris_platform_integration::trash::TrashSource;
use std::fs::Metadata;
use std::io::{self, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

pub struct VerifiedMove {
    source: TrashSource,
    cancel: CancellationToken,
    // Keep the cleanup owner, not a second open file: NFS can leave a
    // .nfs entry if the private name is unlinked before the last close.
    verified: OnceLock<(WriteDestination, Metadata)>,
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

    pub(super) fn verify(&self, target: WriteDestination) -> io::Result<&WriteDestination> {
        let mut stage = target.verification_file()?;
        let mut original = self.source.reader()?;
        #[cfg(target_os = "macos")]
        {
            copy_attributes(&original, stage)?;
            original.rewind()?;
        }
        stage.rewind()?;
        let mut left = vec![0; 256 * 1024];
        let mut right = vec![0; left.len()];
        let before = stage.metadata()?;
        if before.len() != self.metadata().len() {
            return Err(io::Error::other("wrong move length"));
        }
        let mut remaining = before.len();
        while remaining != 0 {
            check_cancel(&self.cancel)?;
            let n = remaining.min(left.len() as u64) as usize;
            original.read_exact(&mut left[..n])?;
            stage.read_exact(&mut right[..n])?;
            if left[..n] != right[..n] {
                return Err(io::Error::other("move verification failed"));
            }
            remaining -= n as u64;
        }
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
