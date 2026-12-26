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
        Ok(Self { dir, data: None })
    }

    // A mount can synthesize 0755 even for mkdir(0700). Other users must
    // never be able to replace a child. Original bytes additionally require
    // an owner-only directory for the recovery copy.
    fn check_access(&self, replacing: bool) -> Result<bool, BackendError> {
        let mode = self.dir.metadata().map_err(internal)?.mode();
        let private = mode & 0o077 == 0;
        if mode & 0o022 != 0 || (replacing && !private) {
            return Err(BackendError::Internal(Box::new(StagingError::NotPrivate)));
        }
        Ok(private)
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

    pub fn backup(&self) -> Result<File, BackendError> {
        self.check_access(true)?;
        self.create("original", 0o600).map_err(internal)
    }

    pub fn remove_backup(&self) -> io::Result<()> {
        Ok(fs::unlinkat(&self.dir, "original", AtFlags::empty())?)
    }

    pub fn initialize(
        &mut self,
        copy: Option<(&mut File, bool)>,
        replacing: bool,
        move_access: Option<(u32, u32)>,
    ) -> Result<(), BackendError> {
        let private = self.check_access(replacing)?;
        #[cfg(target_os = "macos")]
        if let Some((source, true)) = &copy {
            if private
                && fs::fclonefileat(&**source, &self.dir, "data", fs::CloneFlags::empty()).is_ok()
            {
                let file = self
                    .open_data(OFlags::RDONLY)
                    .inspect_err(|_| {
                        let _ = fs::unlinkat(&self.dir, "data", AtFlags::empty());
                    })
                    .map_err(internal)?;
                self.data = Some(file);
                return Ok(());
            }
        }
        let mode = if copy.is_some() || !private {
            0o600
        } else {
            0o666
        };
        let file = self.create("data", mode).map_err(internal)?;
        let file = self.data.insert(file);
        // Directory and file masks can differ. Check the file before any bytes.
        if !private {
            let data = file.metadata().map_err(internal)?;
            if data.uid() != rustix::process::geteuid().as_raw() {
                return Err(BackendError::Internal(Box::new(StagingError::NotPrivate)));
            }
            check_shared_stage(data.mode(), data.gid(), move_access)?;
        }
        let Some((source, _clone)) = copy else {
            return Ok(());
        };
        #[cfg(target_os = "linux")]
        let cloned = _clone && fs::ioctl_ficlone(&*file, &*source).is_ok();
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        copy_contents(source, file, cloned, private).map_err(internal)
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

    fn reopen(&self, access: OFlags) -> io::Result<File> {
        let file = self.open_data(access)?;
        if !same(&file.metadata()?, &self.data()?.metadata()?) {
            return Err(io::Error::other("staged payload changed"));
        }
        Ok(file)
    }

    pub fn writer(&self) -> io::Result<File> {
        // Independent offsets for concurrent ranges, never truncate before verification.
        self.reopen(OFlags::WRONLY)
    }

    pub fn refresh(&mut self) -> io::Result<&File> {
        self.data = Some(self.reopen(OFlags::RDWR)?);
        self.data()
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

    pub fn link(&self, dst: &Path) -> io::Result<()> {
        Ok(fs::linkat(&self.dir, "data", CWD, dst, AtFlags::empty())?)
    }

    pub fn publish(&self, dst: &Path) -> io::Result<()> {
        match fs::renameat_with(&self.dir, "data", CWD, dst, fs::RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            // Some mounts support LINK but not renameat2(NOREPLACE).
            Err(
                rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS,
            ) => self.link(dst),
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

fn copy_contents(
    source: &mut File,
    file: &mut File,
    cloned: bool,
    private: bool,
) -> io::Result<()> {
    let meta = source.metadata()?;
    if !cloned && io::copy(source, file)? != meta.len() {
        return Err(io::Error::other("source size changed during copy"));
    }
    if private {
        file.set_permissions(meta.permissions())?;
    }
    if let Ok(time) = meta.modified() {
        iris_platform_integration::file_times::preserve_modified_time_of(file, time)?;
    }
    file.sync_all()
}

// A mount may ignore both requested modes. Final Move verification
// is too late to prevent exposing a private source while staging.
fn check_shared_stage(
    mode: u32,
    gid: u32,
    move_access: Option<(u32, u32)>,
) -> Result<(), BackendError> {
    let forbidden = 0o022
        | move_access.map_or(0, |(mode, source_gid)| {
            !super::move_permissions(mode, source_gid, gid) & 0o044
        });
    if mode & forbidden != 0 {
        return Err(BackendError::Internal(Box::new(StagingError::NotPrivate)));
    }
    Ok(())
}

#[test]
fn synthetic_mount_modes_must_not_expose_move_data() {
    assert!(check_shared_stage(0o644, 1, Some((0o600, 1))).is_err());
    assert!(check_shared_stage(0o640, 2, Some((0o640, 1))).is_err());
    assert!(check_shared_stage(0o604, 2, Some((0o604, 1))).is_err());
    assert!(check_shared_stage(0o640, 1, Some((0o640, 1))).is_ok());
    assert!(check_shared_stage(0o644, 2, Some((0o644, 1))).is_ok());
    assert!(check_shared_stage(0o664, 1, None).is_err());
}
