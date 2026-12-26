//! Never resolve payload or recovery files through the shared parent after reservation.
use super::{internal, BackendError, StagingError};
use rustix::fs::{self, AtFlags, Mode, OFlags, CWD};
use std::fs::File;
use std::io::{self, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(super) struct Stage {
    dir: File,
    // Keep the inode live through commit. Close before unlinking on NFS.
    data: Option<File>,
}

fn same(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

impl Stage {
    pub fn open(path: &Path) -> Result<Self, BackendError> {
        let dir = File::from(
            fs::open(
                path,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| internal(e.into()))?,
        );
        let meta = dir.metadata().map_err(internal)?;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(BackendError::Internal(Box::new(StagingError::NotPrivate)));
        }
        let stage = Self { dir, data: None };
        if meta.mode() & 0o077 != 0 {
            if stage.matches_dir(path).map_err(internal)? {
                let _ = std::fs::remove_dir(path);
            }
            return Err(BackendError::Internal(Box::new(StagingError::NotPrivate)));
        }
        Ok(stage)
    }

    fn matches_dir(&self, path: &Path) -> io::Result<bool> {
        Ok(same(&self.dir.metadata()?, &path.symlink_metadata()?))
    }

    fn create(&self, name: &str, mode: u32) -> io::Result<File> {
        Ok(fs::openat(
            &self.dir,
            name,
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode as _),
        )?
        .into())
    }

    pub fn backup(&self) -> io::Result<File> {
        self.create("original", 0o600)
    }

    pub fn remove_backup(&self) -> io::Result<()> {
        Ok(fs::unlinkat(&self.dir, "original", AtFlags::empty())?)
    }

    pub fn initialize(&mut self, copy: Option<(&mut File, bool)>) -> io::Result<()> {
        let Some((source, clone)) = copy else {
            self.data = Some(self.create("data", 0o666)?);
            return Ok(());
        };
        let meta = source.metadata()?;
        #[cfg(target_os = "macos")]
        if clone && fs::fclonefileat(&*source, &self.dir, "data", fs::CloneFlags::empty()).is_ok() {
            let file = self.open_data(OFlags::RDONLY).inspect_err(|_| {
                let _ = fs::unlinkat(&self.dir, "data", AtFlags::empty());
            })?;
            self.data = Some(file);
            return Ok(());
        }
        let file = self.create("data", 0o600)?;
        let file = self.data.insert(file);
        #[cfg(target_os = "linux")]
        let cloned = clone && fs::ioctl_ficlone(&*file, &*source).is_ok();
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        if !cloned && io::copy(source, file)? != meta.len() {
            return Err(io::Error::other("source size changed during copy"));
        }
        file.set_permissions(meta.permissions())?;
        if let Ok(time) = meta.modified() {
            iris_platform_integration::file_times::preserve_modified_time_of(file, time)?;
        }
        file.sync_all()
    }

    fn open_data(&self, access: OFlags) -> io::Result<File> {
        Ok(fs::openat(
            &self.dir,
            "data",
            access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into())
    }

    pub fn data(&self) -> io::Result<&File> {
        self.data
            .as_ref()
            .ok_or_else(|| io::Error::other("missing staged payload"))
    }

    pub fn writer(&self) -> io::Result<File> {
        // Independent offsets for concurrent ranges, never truncate before verification.
        let file = self.open_data(OFlags::WRONLY)?;
        if !same(&file.metadata()?, &self.data()?.metadata()?) {
            return Err(io::Error::other("staged payload changed"));
        }
        Ok(file)
    }

    pub fn reader(&self) -> io::Result<File> {
        let mut file = self.data()?.try_clone()?;
        file.rewind()?;
        Ok(file)
    }

    fn matches_data(&self) -> io::Result<bool> {
        let stat = fs::statat(&self.dir, "data", AtFlags::SYMLINK_NOFOLLOW)?;
        let meta = fs::fstat(self.data()?)?;
        Ok(meta.st_dev == stat.st_dev && meta.st_ino == stat.st_ino)
    }

    pub fn verify(&self, dir: &Path) -> io::Result<()> {
        if !self.matches_dir(dir)? || !self.matches_data()? {
            return Err(io::Error::other("staging directory or payload changed"));
        }
        Ok(())
    }

    pub fn publish(&self, dst: &Path) -> io::Result<()> {
        match fs::renameat_with(&self.dir, "data", CWD, dst, fs::RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            // Some mounts support LINK but not renameat2(NOREPLACE).
            Err(
                rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS,
            ) => Ok(fs::linkat(&self.dir, "data", CWD, dst, AtFlags::empty())?),
            Err(e) => Err(e.into()),
        }
    }

    pub fn cleanup(&mut self, dir: &Path) {
        if self.matches_data().unwrap_or(false) {
            drop(self.data.take());
            let _ = fs::unlinkat(&self.dir, "data", AtFlags::empty());
        }
        if self.matches_dir(dir).unwrap_or(false) {
            let _ = std::fs::remove_dir(dir);
        }
    }
}
