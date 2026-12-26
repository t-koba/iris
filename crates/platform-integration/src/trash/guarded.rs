//! Freedesktop Trash for a single, already verified entry. Ordinary path-based
//! trash APIs cannot check which inode was actually moved by rename.
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const ENTRY: OFlags = OFlags::PATH.union(OFlags::CLOEXEC).union(OFlags::NOFOLLOW);

pub struct TrashSource {
    parent: File,
    path: PathBuf,
    file: File,
    original: Metadata,
}

fn same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    same(a, b) && a.len() == b.len() && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec()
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
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.original
    }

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
            let mut encoded = Vec::new();
            for &byte in original.as_os_str().as_bytes() {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                    encoded.push(byte);
                } else {
                    write!(encoded, "%{byte:02X}")?;
                }
            }
            write!(out, "[Trash Info]\nPath=")?;
            out.write_all(&encoded)?;
            writeln!(
                out,
                "\nDeletionDate={}",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
            )?;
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
            let current = self.file.metadata()?;
            if !unchanged(&current, &self.original)
                || (current.ctime(), current.ctime_nsec())
                    != (self.original.ctime(), self.original.ctime_nsec())
                || !same(&current, &std::fs::symlink_metadata(&self.path)?)
                || !same(
                    &self.parent.metadata()?,
                    &std::fs::metadata(self.path.parent().expect("parent"))?,
                )
            {
                return Err(io::Error::other("source changed before Trash"));
            }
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

fn owned_dir(parent: &File, name: &str) -> io::Result<File> {
    match fs::mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(e) => return Err(e.into()),
    }
    let dir = File::from(fs::openat(parent, name, DIRECTORY, Mode::empty())?);
    let m = dir.metadata()?;
    if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted Trash directory"));
    }
    Ok(dir)
}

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
    let table = std::fs::read_to_string("/proc/self/mounts")?;
    let top = table
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|p| PathBuf::from(crate::mount::unescape_proc_mount_path(p)))
        .filter(|p| path.starts_with(p))
        .max_by_key(|p| p.components().count())
        .ok_or_else(|| io::Error::other("missing source mount"))?;
    let dir = File::from(fs::open(&top, DIRECTORY, Mode::empty())?);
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
    let relative = path.strip_prefix(&top).expect("mount prefix").to_owned();
    if let Ok(shared) = fs::openat(&dir, ".Trash", DIRECTORY, Mode::empty()) {
        let shared = File::from(shared);
        if shared.metadata()?.mode() & 0o1000 != 0 {
            return Ok((private(&shared, &uid.to_string())?, relative));
        }
    }
    Ok((private(&dir, &format!(".Trash-{uid}"))?, relative))
}

#[cfg(test)]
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
