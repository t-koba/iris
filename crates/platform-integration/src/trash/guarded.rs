//! Recoverable removal of a held entry after checking the move destination.
use rustix::fs::{self, AtFlags, Mode, OFlags};
#[cfg(target_os = "linux")]
use rustix::{fs::RenameFlags, io::Errno};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::{io::Write, os::unix::ffi::OsStrExt};

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
#[cfg(target_os = "macos")]
const ENTRY: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
#[cfg(target_os = "linux")]
const ENTRY: OFlags = OFlags::PATH.union(OFlags::CLOEXEC).union(OFlags::NOFOLLOW);

pub struct TrashSource {
    parent: File,
    path: PathBuf,
    file: File,
    original: Metadata,
    after_alias: std::sync::OnceLock<(i64, i64)>,
}

fn same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    same(a, b) && a.len() == b.len() && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec()
}

fn changed(meta: &Metadata) -> (i64, i64) {
    (meta.ctime(), meta.ctime_nsec())
}

/// A short-lived second name for opening the selected inode over SFTP.
/// Only use an owned directory where other users cannot replace the name.
pub struct ReadAlias {
    parent: File,
    name: String,
    linked: Option<Metadata>,
}

impl ReadAlias {
    pub fn name(&self) -> &str {
        &self.name
    }

    fn checked(&self, expected: &Metadata) -> io::Result<()> {
        let alias = fs::statat(&self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        let identity: (u64, u64) = (alias.st_dev as _, alias.st_ino as _);
        if identity != (expected.dev(), expected.ino()) {
            return Err(io::Error::other("move alias changed"));
        }
        Ok(())
    }

    pub fn close(mut self, source: &TrashSource) -> io::Result<()> {
        let linked = self.linked.as_ref().expect("live alias");
        self.checked(linked)?;
        let before = source.file.metadata()?;
        if !unchanged(linked, &before) || changed(linked) != changed(&before) {
            return Err(io::Error::other("move source changed during SSH open"));
        }
        fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::empty())?;
        self.linked = None;
        let current = source.file.metadata()?;
        if current.nlink() != source.original.nlink() || current.mode() != source.original.mode() {
            return Err(io::Error::other("source links or permissions changed"));
        }
        // LINK and UNLINK themselves change ctime. From here through Trash
        // require this exact stamp, including while the payload is streaming.
        source
            .after_alias
            .set(changed(&current))
            .map_err(|_| io::Error::other("duplicate move alias"))?;
        source.revalidate()
    }
}

impl Drop for ReadAlias {
    fn drop(&mut self) {
        if self
            .linked
            .as_ref()
            .is_some_and(|meta| self.checked(meta).is_ok())
        {
            let _ = fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::empty());
        }
    }
}

impl TrashSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("missing filename"))?;
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("missing parent"))?
            .canonicalize()?;
        let parent = File::from(fs::open(&dir, DIRECTORY, Mode::empty())?);
        let file = File::from(fs::openat(&parent, name, ENTRY, Mode::empty())?);
        let original = file.metadata()?;
        if !original.is_file() && !original.is_symlink() {
            return Err(io::Error::other("expected a file or link"));
        }
        Ok(Self {
            parent,
            path: dir.join(name),
            file,
            original,
            after_alias: Default::default(),
        })
    }

    pub fn read_alias(&self) -> io::Result<ReadAlias> {
        let parent = self.parent.try_clone()?;
        let dir = parent.metadata()?;
        if dir.uid() != rustix::process::geteuid().as_raw() || dir.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.reader()?;
        self.revalidate()?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        let name = format!(".iris-read-{:032x}", u128::from_le_bytes(random));
        fs::linkat(
            &parent,
            self.path.file_name().expect("source"),
            &parent,
            name.as_str(),
            AtFlags::empty(),
        )?;
        let mut alias = ReadAlias {
            parent,
            name,
            linked: Some(self.original.clone()),
        };
        alias.checked(&self.original)?;
        let linked = self.file.metadata()?;
        if !unchanged(&linked, &self.original) || linked.nlink() != self.original.nlink() + 1 {
            return Err(io::Error::other("unexpected move source link"));
        }
        alias.linked = Some(linked);
        Ok(alias)
    }

    pub fn metadata(&self) -> &Metadata {
        &self.original
    }

    pub fn revalidate(&self) -> io::Result<()> {
        let current = self.file.metadata()?;
        if !unchanged(&current, &self.original)
            || (current.ctime(), current.ctime_nsec())
                != self
                    .after_alias
                    .get()
                    .copied()
                    .unwrap_or_else(|| changed(&self.original))
            || !same(&current, &std::fs::symlink_metadata(&self.path)?)
            || !same(
                &self.parent.metadata()?,
                &std::fs::metadata(self.path.parent().expect("parent"))?,
            )
        {
            return Err(io::Error::other("source changed before Trash"));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl TrashSource {
    pub fn reader(&self) -> io::Result<File> {
        // A duplicate would share its cursor with the upload while SSH
        // readback is comparing earlier ranges. Open relative to the held
        // parent without following links, and check the held inode before I/O.
        let name = self
            .path
            .file_name()
            .ok_or_else(|| io::Error::other("missing filename"))?;
        let file = File::from(fs::openat(&self.parent, name, ENTRY, Mode::empty())?);
        if !self.original.is_file() || !unchanged(&file.metadata()?, &self.original) {
            return Err(io::Error::other("move source changed before read"));
        }
        Ok(file)
    }

    pub fn trash_if(self, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        self.commit(check).map(drop)
    }

    fn commit(&self, check: impl FnOnce() -> io::Result<()>) -> io::Result<super::TrashReceipt> {
        if self.path.to_str().is_none() {
            return Err(io::Error::other("cannot represent Trash path"));
        }
        self.revalidate()?;
        check()?;
        // Finder may rename the entry. Only its returned URL can identify
        // the captured file; never retry or permanently delete on error.
        let receipt = super::trash_file_with_receipt(&self.path).map_err(io::Error::other)?;
        let captured = receipt
            .trashed_path
            .as_ref()
            .ok_or_else(|| io::Error::other("missing Trash URL"))?;
        if !unchanged(&self.original, &std::fs::symlink_metadata(captured)?) {
            return Err(io::Error::other(format!(
                "source changed during Trash; check {}",
                captured.display()
            )));
        }
        Ok(receipt)
    }
}

#[cfg(target_os = "linux")]
impl TrashSource {
    pub fn reader(&self) -> io::Result<File> {
        if !self.original.is_file() {
            return Err(io::Error::other("expected regular file"));
        }
        // Follow the kernel reference, never a reopened source pathname.
        use std::os::fd::AsRawFd;
        File::open(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    pub fn trash(self) -> io::Result<()> {
        self.trash_if(|| Ok(()))
    }

    pub fn trash_if(self, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let (root, original) = trash_root(&self.path, self.original.dev())?;
        self.commit(&root, &original, check)
    }

    fn commit(
        &self,
        root: &File,
        original: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let files = owned_dir(root, "files")?;
        let info = owned_dir(root, "info")?;
        let nfs = fs::fstatfs(&files)?.f_type == fs::NFS_SUPER_MAGIC;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        let id = format!("iris-{:032x}", u128::from_le_bytes(random));
        let record = format!("{id}.trashinfo");
        let mut out = File::from(fs::openat(
            &info,
            &record,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let name = self.path.file_name().expect("opened entry");
        let prepare = || -> io::Result<()> {
            // Submit one complete record, even on an uncached network mount.
            let mut encoded = Vec::with_capacity(original.as_os_str().len() + 64);
            encoded.extend_from_slice(b"[Trash Info]\nPath=");
            for &byte in original.as_os_str().as_bytes() {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                    encoded.push(byte);
                } else {
                    write!(encoded, "%{byte:02X}")?;
                }
            }
            writeln!(
                encoded,
                "\nDeletionDate={}",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
            )?;
            out.write_all(&encoded)?;
            out.sync_all()?;
            // Linux NFS rejects rename flags. Only use an ordinary rename
            // into our private namespace, for a fresh 128-bit name reserved
            // by the exclusive info record. Never retry into a public path.
            if nfs
                && (root.metadata()?.mode() & 0o077 != 0
                    || !matches!(
                        fs::statat(&files, &id, AtFlags::SYMLINK_NOFOLLOW),
                        Err(Errno::NOENT)
                    ))
            {
                return Err(io::Error::other("private NFS Trash slot unavailable"));
            }
            self.revalidate()?;
            check()
        };
        if let Err(e) = prepare() {
            let _ = fs::unlinkat(&info, &record, AtFlags::empty());
            return Err(e);
        }
        // Linux has no compare-and-rename. Keep the original inode live and
        // check the captured entry even after a lost server reply.
        let moved = if nfs {
            fs::renameat(&self.parent, name, &files, &id)
        } else {
            fs::renameat_with(&self.parent, name, &files, &id, RenameFlags::NOREPLACE)
        };
        let captured = match fs::openat(&files, &id, ENTRY, Mode::empty()) {
            Ok(fd) => File::from(fd).metadata()?,
            Err(Errno::NOENT) if moved.is_err() => {
                let _ = fs::unlinkat(&info, &record, AtFlags::empty());
                return Err(moved.expect_err("rename failed").into());
            }
            Err(e) => return Err(e.into()),
        };
        if unchanged(&self.original, &captured) {
            return Ok(());
        }
        if moved.is_ok()
            && fs::renameat_with(&files, &id, &self.parent, name, RenameFlags::NOREPLACE).is_ok()
        {
            let _ = fs::unlinkat(&info, &record, AtFlags::empty());
            return Err(io::Error::other("source changed during Trash; restored"));
        }
        Err(io::Error::other(format!(
            "source changed during Trash; check Trash entry {id}"
        )))
    }
}

#[cfg(target_os = "linux")]
fn owned_dir(parent: &File, name: &str) -> io::Result<File> {
    let open = || fs::openat(parent, name, DIRECTORY, Mode::empty());
    let dir = File::from(match open() {
        Err(Errno::NOENT) => {
            match fs::mkdirat(parent, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            open()?
        }
        result => result?,
    });
    let m = dir.metadata()?;
    if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted Trash directory"));
    }
    Ok(dir)
}

#[cfg(target_os = "linux")]
fn trash_root(path: &Path, dev: u64) -> io::Result<(File, PathBuf)> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|p| p.join(".local/share")))
        .ok_or_else(|| io::Error::other("missing home Trash"))?;
    std::fs::create_dir_all(&data)?;
    let home = File::open(data)?;
    if home.metadata()?.dev() == dev {
        return Ok((owned_dir(&home, "Trash")?, path.to_owned()));
    }
    let top = crate::mount::linux_mount_root(path)?;
    let dir = File::from(fs::open(&top, DIRECTORY, Mode::empty())?);
    if dir.metadata()?.dev() != dev {
        return Err(io::Error::other("source mount changed"));
    }
    let relative = path.strip_prefix(&top).expect("mount prefix").to_owned();
    Ok((volume_trash(&dir)?, relative))
}

#[cfg(target_os = "linux")]
fn volume_trash(dir: &File) -> io::Result<File> {
    let uid = rustix::process::geteuid().as_raw();
    // A per-volume Trash can be at a publicly searchable mount root.
    // Home Trash and subdirectories created by other clients may be 0755.
    let private = |parent: &File, name: &str| -> io::Result<File> {
        let trash = owned_dir(parent, name)?;
        if trash.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other("shared volume Trash is not private"));
        }
        Ok(trash)
    };
    if let Ok(shared) = fs::openat(dir, ".Trash", DIRECTORY, Mode::empty()) {
        let shared = File::from(shared);
        if shared.metadata()?.mode() & 0o1000 != 0 {
            if let Ok(user) = private(&shared, &uid.to_string()) {
                return Ok(user);
            }
        }
    }
    private(dir, &format!(".Trash-{uid}"))
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn volume_trash_skips_redirected_user_directories() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let top = tempfile::tempdir().unwrap();
    let root = File::open(top.path()).unwrap();
    let shared = top.path().join(".Trash");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
    let uid = rustix::process::geteuid().as_raw();
    symlink(top.path(), shared.join(uid.to_string())).unwrap();
    let fallback = top.path().join(format!(".Trash-{uid}"));
    assert!(same(
        &volume_trash(&root).unwrap().metadata().unwrap(),
        &fallback.metadata().unwrap()
    ));
    std::fs::remove_dir(&fallback).unwrap();
    symlink(top.path(), fallback).unwrap();
    assert!(volume_trash(&root).is_err());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn trash_preserves_original_location_and_refuses_a_swapped_name() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = File::open(dir.path()).unwrap();
    let path = dir.path().join("a #%.txt");
    fs::write(&path, b"selected").unwrap();
    let source = TrashSource::open(&path).unwrap();
    fs::rename(&path, dir.path().join("other")).unwrap();
    fs::write(&path, b"replacement").unwrap();
    assert!(source.commit(&root, &path, || Ok(())).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
    let info = dir.path().join("info");
    assert_eq!(fs::read_dir(&info).unwrap().count(), 0);
    TrashSource::open(&path)
        .unwrap()
        .commit(&root, &path, || Ok(()))
        .unwrap();
    assert!(!path.exists());
    let record = fs::read_dir(info).unwrap().next().unwrap().unwrap().path();
    assert!(fs::read_to_string(&record)
        .unwrap()
        .contains("/a%20%23%25.txt\nDeletionDate="));
    assert_eq!(
        fs::read(dir.path().join("files").join(record.file_stem().unwrap())).unwrap(),
        b"replacement"
    );
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn move_readers_have_independent_cursors_and_reject_a_replacement() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source");
    std::fs::write(&path, b"abcd").unwrap();
    let source = TrashSource::open(&path).unwrap();
    let mut upload = source.reader().unwrap();
    let mut verify = source.reader().unwrap();
    let mut pair = [0; 2];
    for expected in [b"ab", b"cd"] {
        for reader in [&mut upload, &mut verify] {
            reader.read_exact(&mut pair).unwrap();
            assert_eq!(&pair, expected);
        }
    }
    std::fs::rename(&path, dir.path().join("original")).unwrap();
    std::fs::write(&path, b"abcd").unwrap();
    assert!(source.reader().is_err());
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn guarded_trash_checks_the_resulting_url() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iris-verified-move.txt");
    std::fs::write(&path, b"selected").unwrap();
    let source = TrashSource::open(&path).unwrap();
    assert!(source
        .commit(|| Err(io::ErrorKind::Interrupted.into()))
        .is_err());
    let receipt = source.commit(|| Ok(())).unwrap();
    assert!(!path.exists());
    std::os::unix::fs::symlink("absent", &path).unwrap();
    let conflict = super::restore_files_with_receipts(std::slice::from_ref(&receipt)).unwrap();
    assert_eq!(conflict.failures.len(), 1);
    assert_eq!(std::fs::read_link(&path).unwrap(), Path::new("absent"));
    std::fs::remove_file(&path).unwrap();
    let result = super::restore_files_with_receipts(&[receipt]).unwrap();
    assert!(result.failures.is_empty());
    assert_eq!(std::fs::read(path).unwrap(), b"selected");
}
