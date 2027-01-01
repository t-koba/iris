use crate::error::PlatformError;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Commands that talk to a server (share listing, mounting) give up after this long, so an
/// unreachable host cannot leave the connect dialog spinning forever.
const NETWORK_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Unmounting a busy volume or reading the mount table should be quick.
const LOCAL_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// After the OS accepted a mount request (macOS may first ask for a password in Finder), how
/// long to wait for the new volume to appear.
const MOUNT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkMountProtocol {
    Smb,
    Nfs,
}

impl NetworkMountProtocol {
    fn kind(self) -> VolumeKind {
        match self {
            Self::Smb => VolumeKind::Smb,
            Self::Nfs => VolumeKind::Nfs,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VolumeKind {
    Local,
    Smb,
    Nfs,
    OtherNetwork,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedVolume {
    pub name: String,
    pub mount_path: PathBuf,
    pub ejectable: bool,
    pub kind: VolumeKind,
    pub remote: Option<RemoteMountInfo>,
}

#[derive(Clone, Debug)]
pub struct NetworkMountRequest {
    pub protocol: NetworkMountProtocol,
    pub server: String,
    pub share_path: String,
    pub username: Option<String>,
}

/// Remote server behind a mount point, used for SFTP mapping suggestions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMountInfo {
    pub server: String,
    /// NFS export path, or an SMB share path that may include subdirectories.
    pub remote_path: String,
    /// Only when it could be determined.
    pub username: Option<String>,
}

pub fn list_mounted_volumes() -> Result<Vec<MountedVolume>, PlatformError> {
    #[cfg(target_os = "macos")]
    {
        list_mounted_volumes_macos()
    }

    #[cfg(target_os = "linux")]
    {
        list_mounted_volumes_linux()
    }

    #[cfg(target_os = "windows")]
    {
        list_mounted_volumes_windows()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(Vec::new())
    }
}

/// Classify the containing mount, including mounts not shown in the sidebar.
/// The caller supplies an absolute, canonical path. Unknown filesystems are not local proof.
pub fn is_local_filesystem(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(table) = linux_mount_table() else {
            return false;
        };
        is_local_linux_mount(path, &table)
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(table) = macos_mount_table() else {
            return false;
        };
        let mut candidates = Vec::new();
        for entry in &table {
            let Some(root) = macos_mount_path(entry) else {
                return false;
            };
            if path.starts_with(root) {
                candidates.push((root.to_owned(), entry.f_flags & libc::MNT_LOCAL as u32 != 0));
            }
        }
        is_longest_mount_allowed(candidates)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut root = vec![0; 32768];
        // Both arguments are NUL-terminated or bounded output buffers.
        unsafe {
            GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
                && is_local_windows_drive_type(GetDriveTypeW(root.as_ptr()))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        false
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_local_windows_drive_type(drive_type: u32) -> bool {
    matches!(drive_type, 2 | 3 | 6) // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_RAMDISK
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn is_longest_mount_allowed(candidates: Vec<(PathBuf, bool)>) -> bool {
    let Some(longest) = candidates
        .iter()
        .map(|(mount, _)| mount.as_os_str().len())
        .max()
    else {
        return false;
    };
    let mut matching = candidates
        .iter()
        .filter(|(mount, _)| mount.as_os_str().len() == longest);
    let Some((_, local)) = matching.next() else {
        return false;
    };
    *local && matching.all(|(_, local)| *local)
}

#[cfg(target_os = "linux")]
fn is_known_local_linux_filesystem(fs: &str) -> bool {
    matches!(
        fs,
        "btrfs"
            | "exfat"
            | "ext2"
            | "ext3"
            | "ext4"
            | "f2fs"
            | "fuseblk"
            | "hfsplus"
            | "jfs"
            | "msdos"
            | "ntfs3"
            | "overlay"
            | "ramfs"
            | "reiserfs"
            | "tmpfs"
            | "udf"
            | "vfat"
            | "xfs"
            | "zfs"
    )
}

#[cfg(target_os = "linux")]
fn is_linux_mount_allowed(
    path: &Path,
    table: &[u8],
    filesystem_is_allowed: fn(&str) -> bool,
) -> bool {
    let candidates = linux_mounts(table)
        .filter(|entry| path.starts_with(&entry.root))
        .map(|entry| (entry.root, filesystem_is_allowed(entry.fs)))
        .collect();
    is_longest_mount_allowed(candidates)
}

#[cfg(target_os = "linux")]
fn is_local_linux_mount(path: &Path, table: &[u8]) -> bool {
    is_linux_mount_allowed(path, table, is_known_local_linux_filesystem)
}

#[cfg(target_os = "linux")]
fn is_known_local_or_network_linux_filesystem(fs: &str) -> bool {
    is_known_local_linux_filesystem(fs)
        || matches!(
            linux_volume_kind(fs),
            VolumeKind::Smb | VolumeKind::Nfs | VolumeKind::OtherNetwork
        )
}

#[cfg(target_os = "linux")]
fn is_known_local_or_network_linux_mount(path: &Path, table: &[u8]) -> bool {
    is_linux_mount_allowed(path, table, is_known_local_or_network_linux_filesystem)
}

/// Whether an absolute, canonical Linux path is on a recognized local or
/// network filesystem. Unknown mounts, including unrecognized FUSE filesystems,
/// are not proof of an expected content-read path.
#[cfg(target_os = "linux")]
pub fn is_known_local_or_network_filesystem(path: &Path) -> bool {
    if let Some(known_network_mount) = known_gvfs_network_path(path) {
        return known_network_mount;
    }
    let Ok(table) = linux_mount_table() else {
        return false;
    };
    is_known_local_or_network_linux_mount(path, &table)
}

#[cfg(target_os = "linux")]
fn known_gvfs_network_path(path: &Path) -> Option<bool> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    known_gvfs_network_path_under(path, &PathBuf::from(runtime_dir).join("gvfs"))
}

#[cfg(target_os = "linux")]
fn known_gvfs_network_path_under(path: &Path, gvfs_root: &Path) -> Option<bool> {
    let relative = match path.strip_prefix(gvfs_root) {
        Ok(relative) => relative,
        Err(_) => return None,
    };
    let Some(mount_name) = relative.components().next() else {
        return Some(false);
    };
    let Some(mount_name) = mount_name.as_os_str().to_str() else {
        return Some(false);
    };
    Some(parse_gvfs_mount_name(mount_name).is_some_and(|(kind, _)| {
        matches!(
            kind,
            VolumeKind::Smb | VolumeKind::Nfs | VolumeKind::OtherNetwork
        )
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sort_mounted_volumes(volumes: &mut [MountedVolume]) {
    volumes.sort_by(|left, right| left.mount_path.cmp(&right.mount_path));
    // Stacked mounts do not establish which source is visible at this path.
    for group in volumes.chunk_by_mut(|a, b| a.mount_path == b.mount_path) {
        if group.len() > 1 {
            for volume in group {
                volume.remote = None;
            }
        }
    }
}

pub fn mount_network_share(request: &NetworkMountRequest) -> Result<MountedVolume, PlatformError> {
    let mounted = list_mounted_volumes()?;
    if let Some(existing) = find_existing_network_mount(&mounted, request) {
        return Ok(existing);
    }
    #[cfg(target_os = "macos")]
    {
        let url = network_mount_url(request);
        run_command(
            Command::new("open").arg(url),
            "network mount via open",
            NETWORK_COMMAND_TIMEOUT,
        )?;
    }

    #[cfg(target_os = "linux")]
    {
        let url = network_mount_url(request);
        run_command(
            Command::new("gio").args(["mount", &url]),
            "network mount via gio",
            NETWORK_COMMAND_TIMEOUT,
        )?;
        // gvfs serves every share below one FUSE mount, so the mount table shows nothing new;
        // ask gio where it put this one.
        if let Some(volume) = gvfs_volume_for_url(&url, request.protocol.kind()) {
            return Ok(volume);
        }
    }

    #[cfg(target_os = "windows")]
    let drive = {
        // Let the mount command claim this letter or fail if another caller won it.
        let drive = ('A'..='Z')
            .rev()
            .map(|letter| format!("{letter}:"))
            .find(|name| !mounted.iter().any(|volume| volume.name == *name))
            .ok_or_else(|| PlatformError::Mount {
                message: "no free drive letter".into(),
            })?;
        mount_network_share_windows(request, &drive)?;
        drive
    };

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = request;
        return Err(PlatformError::Mount {
            message: "network mounts are unsupported on this platform".to_string(),
        });
    }

    let deadline = Instant::now() + MOUNT_DISCOVERY_TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let volumes = list_mounted_volumes()?;
        #[cfg(windows)]
        let found = {
            let requested_kind = request.protocol.kind();
            volumes
                .into_iter()
                .find(|volume| {
                    volume.name == drive
                        && (volume.kind == requested_kind
                            || volume.kind == VolumeKind::OtherNetwork)
                })
                .map(|mut volume| {
                    // This drive was just mounted by our protocol-specific command.
                    volume.kind = requested_kind;
                    volume
                })
        };
        #[cfg(not(windows))]
        let found = find_existing_network_mount(&volumes, request);
        if let Some(volume) = found {
            return Ok(volume);
        }
    }
    Err(PlatformError::Mount {
        message: "could not identify the requested network mount".into(),
    })
}

/// Mounting a share that is already mounted makes no new volume appear; reuse the mount.
fn find_existing_network_mount(
    mounted: &[MountedVolume],
    request: &NetworkMountRequest,
) -> Option<MountedVolume> {
    let wanted_share = request.share_path.trim_matches('/');
    mounted
        .iter()
        .filter(|volume| volume.kind == request.protocol.kind())
        .find(|volume| {
            volume.remote.as_ref().is_some_and(|info| {
                info.server.eq_ignore_ascii_case(request.server.trim())
                    && info.remote_path.trim_matches('/') == wanted_share
            })
        })
        .cloned()
}

pub fn unmount_volume(path: &Path) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        run_command(
            Command::new("diskutil")
                .arg("unmount")
                .arg(path.as_os_str()),
            "diskutil unmount",
            LOCAL_COMMAND_TIMEOUT,
        )
    }

    #[cfg(target_os = "linux")]
    {
        run_command(
            Command::new("gio")
                .arg("mount")
                .arg("-u")
                .arg(path.as_os_str()),
            "gio mount -u",
            LOCAL_COMMAND_TIMEOUT,
        )
        .or_else(|_| {
            run_command(
                Command::new("umount").arg(path.as_os_str()),
                "umount",
                LOCAL_COMMAND_TIMEOUT,
            )
        })
    }

    #[cfg(target_os = "windows")]
    {
        let drive = path
            .to_string_lossy()
            .trim_end_matches('\\')
            .trim_end_matches('/')
            .to_string();
        run_command(
            Command::new("net").args(["use", &drive, "/delete", "/y"]),
            "net use /delete",
            LOCAL_COMMAND_TIMEOUT,
        )
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        Err(PlatformError::Mount {
            message: "unmount is unsupported on this platform".to_string(),
        })
    }
}

/// Lists shares on a server (`showmount -e` for NFS).
pub fn list_network_shares(
    protocol: NetworkMountProtocol,
    server: &str,
    username: Option<&str>,
) -> Result<Vec<String>, PlatformError> {
    match protocol {
        NetworkMountProtocol::Smb => list_smb_shares(server, username),
        NetworkMountProtocol::Nfs => list_nfs_exports(server),
    }
}

/// Splits padded command columns: fields are separated by runs of two or
/// more spaces/tabs, so single spaces inside a name stay in their field.
fn column_fields(line: &str) -> Vec<&str> {
    let line = line.trim();
    let mut fields = Vec::new();
    let mut start = 0;
    let mut run = 0usize;
    for (index, ch) in line.char_indices() {
        if ch == ' ' || ch == '\t' {
            run += 1;
        } else {
            if run >= 2 && start < index - run {
                fields.push(&line[start..index - run]);
                start = index;
            }
            run = 0;
        }
    }
    if start < line.len() {
        fields.push(&line[start..]);
    }
    fields
}

/// The share name in a `net view`/`smbclient` row whose type is Disk.
fn disk_share_name(line: &str) -> Option<String> {
    let fields = column_fields(line);
    if fields.len() >= 2 {
        let collapsed = collapsed_share_name(fields[0], true);
        // With a single trailing field the row may be a collapsed
        // name+Type with a one-field Comment, so a trailing type token
        // in fields[0] decides whatever that field says. With more
        // fields the padded Type column is established and decides.
        if fields.len() == 2 && !matches!(fields[1], "Disk" | "IPC" | "Print") {
            if let Some(name) = collapsed {
                return name;
            }
        }
        return match fields[1] {
            "Disk" => Some(fields[0].to_string()),
            "IPC" | "Print" => None,
            _ => collapsed.flatten(),
        };
    }
    collapsed_share_name(line, false).flatten()
}

/// The last standalone Disk/IPC/Print token of `text`. With `trailing_only`
/// it counts only when it ends the text, and the outer `None` then means
/// the text holds no collapsed Type token at all.
fn collapsed_share_name(text: &str, trailing_only: bool) -> Option<Option<String>> {
    fn standalone(text: &str, word: &str) -> Vec<usize> {
        text.match_indices(word)
            .map(|(index, _)| index)
            .filter(|&index| {
                let before = &text[..index];
                let after = &text[index + word.len()..];
                (index == 0 || before.ends_with([' ', '\t']))
                    && (after.is_empty() || after.starts_with([' ', '\t']))
            })
            .collect()
    }
    let mut last: Option<(usize, &str)> = None;
    for word in ["Disk", "IPC", "Print"] {
        if let Some(index) = standalone(text, word).pop() {
            if last.is_none_or(|(at, _)| index > at) {
                last = Some((index, word));
            }
        }
    }
    let (index, word) = last?;
    if trailing_only && index + word.len() != text.trim_end().len() {
        return None;
    }
    Some(if word == "Disk" {
        let name = text[..index].trim_end();
        (!name.is_empty()).then(|| name.to_string())
    } else {
        None
    })
}

#[cfg(not(target_os = "windows"))]
fn export_path(line: &str) -> Option<String> {
    let fields = column_fields(line);
    if fields.len() >= 2 && fields[0].starts_with('/') {
        return Some(fields[0].to_string());
    }
    line.split_whitespace()
        .next()
        .filter(|path| path.starts_with('/'))
        .map(str::to_string)
}

#[cfg(target_os = "windows")]
fn list_smb_shares(server: &str, _username: Option<&str>) -> Result<Vec<String>, PlatformError> {
    let target = format!(r"\\{}", server);
    let output = command_output(
        Command::new("net").args(["view", &target]),
        "net view",
        NETWORK_COMMAND_TIMEOUT,
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut shares = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('\\') || trimmed.starts_with('-') {
            continue;
        }
        if let Some(name) = disk_share_name(trimmed) {
            shares.push(name);
        }
    }
    shares_or_command_error(shares, &output, "net view")
}

#[cfg(not(target_os = "windows"))]
fn list_smb_shares(server: &str, username: Option<&str>) -> Result<Vec<String>, PlatformError> {
    let mut cmd = Command::new("smbclient");
    cmd.arg("-L").arg(server).arg("-N");
    if let Some(user) = username {
        if !user.is_empty() {
            cmd.arg("-U").arg(user);
        }
    }
    let output = command_output(&mut cmd, "smbclient", NETWORK_COMMAND_TIMEOUT)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut shares = Vec::new();
    let mut in_share_section = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Sharename") || trimmed.starts_with("--------") {
            in_share_section = true;
            continue;
        }
        if in_share_section {
            if trimmed.is_empty() {
                in_share_section = false;
                continue;
            }
            if let Some(name) = disk_share_name(trimmed) {
                shares.push(name);
            }
        }
    }
    shares_or_command_error(shares, &output, "smbclient")
}

/// A failed listing (unreachable host, refused login) must not look like "no shares".
fn shares_or_command_error(
    shares: Vec<String>,
    output: &Output,
    description: &str,
) -> Result<Vec<String>, PlatformError> {
    if shares.is_empty() && !output.status.success() {
        return Err(command_failure(output, description));
    }
    Ok(shares)
}

#[cfg(target_os = "windows")]
fn list_nfs_exports(_server: &str) -> Result<Vec<String>, PlatformError> {
    // Windows has no `showmount`, so report unsupported and let the UI fall back to manual entry.
    Err(PlatformError::Mount {
        message: "Automatic NFS export discovery is not supported on Windows. Enter the export path manually.".to_string(),
    })
}

#[cfg(not(target_os = "windows"))]
fn list_nfs_exports(server: &str) -> Result<Vec<String>, PlatformError> {
    let output = command_output(
        Command::new("showmount").args(["-e", server]),
        "showmount",
        NETWORK_COMMAND_TIMEOUT,
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut exports = Vec::new();
    for line in stdout.lines().skip(1) {
        // Format: "/export/path  host1,host2"
        let trimmed = line.trim();
        if let Some(path) = export_path(trimmed) {
            exports.push(path);
        }
    }
    shares_or_command_error(exports, &output, "showmount")
}

#[cfg(not(target_os = "windows"))]
fn network_mount_url(request: &NetworkMountRequest) -> String {
    let share_path = request.share_path.trim_start_matches('/');
    match request.protocol {
        NetworkMountProtocol::Smb => match request.username.as_deref() {
            Some(username) if !username.is_empty() => {
                format!("smb://{}@{}/{}", username, request.server, share_path)
            }
            _ => format!("smb://{}/{}", request.server, share_path),
        },
        NetworkMountProtocol::Nfs => format!("nfs://{}/{share_path}", request.server),
    }
}

fn run_command(
    command: &mut Command,
    description: &str,
    timeout: Duration,
) -> Result<(), PlatformError> {
    let output = command_output(command, description, timeout)?;
    if output.status.success() {
        return Ok(());
    }
    Err(command_failure(&output, description))
}

fn command_failure(output: &Output, description: &str) -> PlatformError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let details = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };

    PlatformError::Mount {
        message: format!("{} failed: {}", description, details),
    }
}

/// Like `Command::output`, but kills the command after `timeout`. Stdin is closed so a tool
/// that wants to prompt for a password fails instead of waiting for input nobody can give.
fn command_output(
    command: &mut Command,
    description: &str,
    timeout: Duration,
) -> Result<Output, PlatformError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| PlatformError::Mount {
            message: format!("failed to execute {}: {}", description, error),
        })?;
    // Drain both pipes while waiting so a chatty command cannot block on a full pipe.
    let stdout = read_pipe_in_background(child.stdout.take());
    let stderr = read_pipe_in_background(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PlatformError::Mount {
                    message: format!(
                        "{} did not finish within {} seconds",
                        description,
                        timeout.as_secs()
                    ),
                });
            }
            Err(error) => {
                return Err(PlatformError::Mount {
                    message: format!("failed to wait for {}: {}", description, error),
                })
            }
        }
    };

    // A helper the command left running may keep the pipe open; do not wait for it.
    let collect = |pipe: mpsc::Receiver<Vec<u8>>| {
        pipe.recv_timeout(Duration::from_secs(1))
            .unwrap_or_default()
    };
    Ok(Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

fn read_pipe_in_background(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(bytes);
        });
    }
    receiver
}

#[cfg(target_os = "macos")]
fn list_mounted_volumes_macos() -> Result<Vec<MountedVolume>, PlatformError> {
    let mut volumes = Vec::new();
    let directory = Path::new("/Volumes");
    for entry in &macos_mount_table()? {
        let Some(root) = macos_mount_path(entry).filter(|path| path.parent() == Some(directory))
        else {
            continue;
        };
        let Some(name) = root.file_name() else {
            continue;
        };
        volumes.push(MountedVolume {
            name: name.to_string_lossy().into_owned(),
            mount_path: root.to_owned(),
            ejectable: true,
            kind: macos_volume_kind(entry),
            remote: macos_remote_mount(entry),
        });
    }
    // The startup disk appears here as a symlink to /, not a separate mount.
    // Inspect only the link itself; never follow entries into offline shares.
    let entries = std::fs::read_dir(directory).map_err(|error| PlatformError::Mount {
        message: format!("failed to read /Volumes: {error}"),
    })?;
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_symlink())
            && std::fs::read_link(entry.path()).is_ok_and(|target| target == Path::new("/"))
        {
            volumes.push(MountedVolume {
                name: entry.file_name().to_string_lossy().into_owned(),
                mount_path: entry.path(),
                ejectable: false,
                kind: VolumeKind::Local,
                remote: None,
            });
        }
    }
    sort_mounted_volumes(&mut volumes);
    Ok(volumes)
}

/// Read cached kernel records, without asking each filesystem for fresh statistics.
#[cfg(target_os = "macos")]
fn macos_mount_table() -> Result<Vec<libc::statfs>, PlatformError> {
    let failed = || PlatformError::Mount {
        message: format!("getfsstat: {}", std::io::Error::last_os_error()),
    };
    // SAFETY: a null buffer requests just the count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let mut capacity = usize::try_from(count).map_err(|_| failed())? + 1;
    loop {
        let bytes = i32::try_from(capacity.saturating_mul(std::mem::size_of::<libc::statfs>()))
            .map_err(|_| PlatformError::Mount {
                message: "mount table exceeds getfsstat buffer size".into(),
            })?;
        // SAFETY: statfs consists of integers and arrays of integers. Initialize even
        // unused field tails, then provide exactly the allocated byte count.
        let mut table = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
        let filled = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let filled = usize::try_from(filled).map_err(|_| failed())?;
        if filled < capacity {
            table.truncate(filled);
            return Ok(table);
        }
        // A full table may have been truncated by concurrent mounts.
        capacity *= 2;
    }
}

#[cfg(target_os = "macos")]
fn macos_field(field: &[libc::c_char]) -> Option<&std::ffi::OsStr> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: c_char and u8 have the same size and alignment. Stay inside the field.
    let bytes = unsafe { std::slice::from_raw_parts(field.as_ptr().cast::<u8>(), field.len()) };
    let value = std::ffi::CStr::from_bytes_until_nul(bytes).ok()?;
    // A terminator in the last slot cannot distinguish a full name from
    // one truncated by the kernel. Neither is proof of a mount identity.
    if value.to_bytes_with_nul().len() == field.len() {
        return None;
    }
    Some(std::ffi::OsStr::from_bytes(value.to_bytes()))
}

#[cfg(target_os = "macos")]
fn macos_mount_path(entry: &libc::statfs) -> Option<&Path> {
    let root = Path::new(macos_field(&entry.f_mntonname)?);
    root.is_absolute().then_some(root)
}

#[cfg(target_os = "macos")]
fn macos_volume_kind(entry: &libc::statfs) -> VolumeKind {
    match macos_field(&entry.f_fstypename).and_then(std::ffi::OsStr::to_str) {
        Some("smbfs") => VolumeKind::Smb,
        Some("nfs") => VolumeKind::Nfs,
        _ if entry.f_flags & libc::MNT_LOCAL as u32 != 0 => VolumeKind::Local,
        _ => VolumeKind::OtherNetwork,
    }
}

/// `server/share[/subdir]`, the source of an SMB mount without its leading `//`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn smb_mount_info(source: &str, username: Option<String>) -> Option<RemoteMountInfo> {
    let (server, share) = source.split_once('/')?;
    (!server.is_empty() && !share.is_empty()).then(|| RemoteMountInfo {
        server: server.to_string(),
        remote_path: share.to_string(),
        username,
    })
}

/// `server:/export`, the source of an NFS mount.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn nfs_mount_info(source: &str) -> Option<RemoteMountInfo> {
    let (server, export) = source.split_once(":/")?;
    let server = server
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(server);
    (!server.is_empty()).then(|| RemoteMountInfo {
        server: server.to_string(),
        remote_path: format!("/{export}"),
        username: None,
    })
}

#[cfg(target_os = "macos")]
fn macos_remote_mount(entry: &libc::statfs) -> Option<RemoteMountInfo> {
    let source = macos_field(&entry.f_mntfromname)?.to_str()?;
    match macos_volume_kind(entry) {
        VolumeKind::Smb => {
            let source = source.strip_prefix("//")?;
            let (username, rest) = match source.split_once('@') {
                Some((user, rest)) if !user.contains('/') => (Some(user.to_string()), rest),
                _ => (None, source),
            };
            smb_mount_info(rest, username)
        }
        VolumeKind::Nfs => nfs_mount_info(source),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn linux_mount_table() -> std::io::Result<Vec<u8>> {
    std::fs::read("/proc/self/mounts")
}

#[cfg(target_os = "linux")]
struct LinuxMount<'a> {
    root: PathBuf,
    fs: &'a str,
    source: &'a [u8],
    options: &'a [u8],
}

// Linux show_vfsmnt separates fields with literal spaces. Neither Unicode
// whitespace nor invalid UTF-8 splits a native name or hides a deeper mount.
#[cfg(target_os = "linux")]
fn linux_mounts(table: &[u8]) -> impl Iterator<Item = LinuxMount<'_>> {
    table.split(|&b| b == b'\n').filter_map(|line| {
        let mut fields = line.split(|&b| b == b' ');
        let source = fields.next()?;
        let root = PathBuf::from(proc_field(fields.next()?));
        let fs = std::str::from_utf8(fields.next()?).unwrap_or_default();
        Some(LinuxMount {
            root,
            fs,
            source,
            options: fields.next().unwrap_or_default(),
        })
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_mount_root(path: &Path) -> std::io::Result<PathBuf> {
    let table = linux_mount_table()?;
    linux_mounts(&table)
        .map(|entry| entry.root)
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
        .ok_or_else(|| std::io::Error::other("missing source mount"))
}

#[cfg(target_os = "linux")]
fn linux_volume(entry: LinuxMount<'_>) -> Option<MountedVolume> {
    let LinuxMount {
        root: mount_path,
        fs,
        source,
        options,
    } = entry;
    if is_linux_system_mount(&mount_path, fs) {
        return None;
    }
    let kind = linux_volume_kind(fs);
    let remote = match kind {
        VolumeKind::Smb => {
            let username = options
                .split(|&b| b == b',')
                .find_map(|opt| opt.strip_prefix(b"username="))
                .and_then(|user| proc_field(user).into_string().ok());
            proc_field(source)
                .to_str()
                .and_then(|name| smb_mount_info(name.trim_start_matches("//"), username))
        }
        VolumeKind::Nfs => proc_field(source).to_str().and_then(nfs_mount_info),
        _ => None,
    };
    Some(MountedVolume {
        name: mount_path
            .file_name()
            .unwrap_or(mount_path.as_os_str())
            .to_str()?
            .to_owned(),
        ejectable: mount_path != Path::new("/"),
        kind,
        remote,
        mount_path,
    })
}

#[cfg(target_os = "linux")]
fn list_mounted_volumes_linux() -> Result<Vec<MountedVolume>, PlatformError> {
    let mounts = linux_mount_table().map_err(|error| PlatformError::Mount {
        message: format!("failed to read /proc/self/mounts: {error}"),
    })?;
    let mut volumes: Vec<_> = linux_mounts(&mounts).filter_map(linux_volume).collect();
    volumes.extend(gvfs_volumes());

    sort_mounted_volumes(&mut volumes);
    Ok(volumes)
}

/// Shares mounted through GIO (`gio mount`, the desktop file manager) live as directories of
/// the single gvfs FUSE mount, which the mount table hides below `/run`.
#[cfg(target_os = "linux")]
fn gvfs_volumes() -> Vec<MountedVolume> {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(Path::new(&runtime_dir).join("gvfs")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let (kind, name) = parse_gvfs_mount_name(&entry.file_name().to_string_lossy())?;
            Some(MountedVolume {
                name,
                mount_path: entry.path(),
                remote: None,
                ejectable: true,
                kind,
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn gvfs_volume_for_url(url: &str, kind: VolumeKind) -> Option<MountedVolume> {
    let output = command_output(
        Command::new("gio").env("LC_ALL", "C").args(["info", url]),
        "gio info",
        NETWORK_COMMAND_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let local_path = std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("local path: "))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())?;
    let name = local_path
        .file_name()
        .and_then(|name| parse_gvfs_mount_name(&name.to_string_lossy()))
        .map(|(_, name)| name)
        .unwrap_or_else(|| local_path.to_string_lossy().into_owned());
    Some(MountedVolume {
        name,
        mount_path: local_path,
        remote: None,
        ejectable: true,
        kind,
    })
}

/// `smb-share:server=nas,share=photos` -> (Smb, "photos"); `nfs:host=nas,prefix=%2Fexport` ->
/// (Nfs, "export"). Local devices (MTP, cameras) are not network volumes and are skipped.
#[cfg(any(target_os = "linux", test))]
fn parse_gvfs_mount_name(file_name: &str) -> Option<(VolumeKind, String)> {
    let (scheme, params) = file_name.split_once(':')?;
    let value = |key: &str| {
        params.split(',').find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == key).then(|| percent_decode(value))
        })
    };
    match scheme {
        "smb-share" => Some((VolumeKind::Smb, value("share")?)),
        "nfs" => {
            let host = value("host")?;
            let export = value("prefix").unwrap_or_default();
            let name = export
                .trim_end_matches('/')
                .rsplit('/')
                .find(|segment| !segment.is_empty())
                .map(str::to_string)
                .unwrap_or(host);
            Some((VolumeKind::Nfs, name))
        }
        "sftp" | "ftp" | "ftps" | "dav" | "davs" | "afp-volume" => Some((
            VolumeKind::OtherNetwork,
            value("volume").or_else(|| value("host"))?,
        )),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(target_os = "linux")]
fn linux_volume_kind(fs_type: &str) -> VolumeKind {
    match fs_type {
        "cifs" | "smb3" | "smbfs" => VolumeKind::Smb,
        "nfs" | "nfs4" => VolumeKind::Nfs,
        "fuse.sshfs" | "davfs" => VolumeKind::OtherNetwork,
        _ => VolumeKind::Local,
    }
}

#[cfg(target_os = "linux")]
fn is_linux_system_mount(mount_path: &Path, fs_type: &str) -> bool {
    matches!(
        fs_type,
        "proc"
            | "sysfs"
            | "tmpfs"
            | "devtmpfs"
            | "devpts"
            | "securityfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "overlay"
            | "squashfs"
            | "nsfs"
            | "ramfs"
            | "autofs"
    ) || mount_path.starts_with("/proc")
        || mount_path.starts_with("/sys")
        || mount_path.starts_with("/dev")
        || mount_path.starts_with("/run")
}

#[cfg(target_os = "linux")]
fn proc_field(mut field: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::with_capacity(field.len());
    while let Some(i) = field.iter().position(|&b| b == b'\\') {
        bytes.extend_from_slice(&field[..i]);
        field = &field[i + 1..];
        bytes.push(match field.get(..3) {
            Some(b"040") => b' ',
            Some(b"011") => b'\t',
            Some(b"012") => b'\n',
            Some(b"134") => b'\\',
            Some(b"043") => b'#',
            _ => {
                bytes.push(b'\\');
                continue;
            }
        });
        field = &field[3..];
    }
    bytes.extend_from_slice(field);
    std::ffi::OsString::from_vec(bytes)
}

#[cfg(target_os = "windows")]
fn list_mounted_volumes_windows() -> Result<Vec<MountedVolume>, PlatformError> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::Storage::InstallableFileSystems::{WNNC_NET_MS_NFS, WNNC_NET_SMB};

    // SAFETY: GetLogicalDrives takes no arguments. Bits 0 through 25 name A: through Z:.
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(PlatformError::Mount {
            message: format!("GetLogicalDrives: {}", std::io::Error::last_os_error()),
        });
    }

    // DRIVE_REMOTE alone does not identify a protocol. Resolve only providers
    // that Windows itself reports for SMB and NFS; unknown providers stay generic.
    let smb_provider = windows_network_provider_name(WNNC_NET_SMB);
    let nfs_provider = windows_network_provider_name(WNNC_NET_MS_NFS);
    let mut volumes = Vec::new();
    for letter in b'A'..=b'Z' {
        if drives & (1 << (letter - b'A')) == 0 {
            continue;
        }
        let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
        // SAFETY: root is a live, nul-terminated UTF-16 drive root with trailing slash.
        let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
        let name = format!("{}:", char::from(letter));
        let (provider, remote) = if drive_type == 4 {
            windows_drive_info(&name)
        } else {
            (None, None)
        };
        let kind = if drive_type == 4 {
            classify_windows_network_provider(
                provider.as_deref(),
                smb_provider.as_deref(),
                nfs_provider.as_deref(),
            )
        } else {
            VolumeKind::Local
        };
        volumes.push(MountedVolume {
            mount_path: PathBuf::from(format!("{name}\\")),
            name,
            remote: (kind == VolumeKind::Smb).then_some(remote).flatten(),
            ejectable: matches!(drive_type, 2 | 4), // DRIVE_REMOVABLE or DRIVE_REMOTE
            kind,
        });
    }
    Ok(volumes)
}

#[cfg(target_os = "windows")]
fn windows_network_provider_name(network_type: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetProviderNameW;

    let mut buffer = [0u16; 256];
    let mut length = buffer.len() as u32;
    // SAFETY: the output buffer is writable for `length` UTF-16 code units.
    let result = unsafe { WNetGetProviderNameW(network_type, buffer.as_mut_ptr(), &mut length) };
    if result != NO_ERROR {
        return None;
    }
    let end = buffer.iter().position(|unit| *unit == 0)?;
    String::from_utf16(&buffer[..end]).ok()
}

#[cfg(target_os = "windows")]
fn windows_drive_info(local_name: &str) -> (Option<String>, Option<RemoteMountInfo>) {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::WNet::{
        WNetGetConnectionW, WNetGetResourceInformationW, NETRESOURCEW, RESOURCETYPE_DISK,
    };

    // A Windows path is at most 32,767 UTF-16 code units; a mapped drive's
    // remote name can include subdirectories, so keep the full path bounded.
    let local_name: Vec<u16> = local_name.encode_utf16().chain([0]).collect();
    let mut remote_name = vec![0u16; 32768];
    let mut remote_name_length = remote_name.len() as u32;
    // SAFETY: local_name is nul-terminated and remote_name is a writable output buffer.
    let result = unsafe {
        WNetGetConnectionW(
            local_name.as_ptr(),
            remote_name.as_mut_ptr(),
            &mut remote_name_length,
        )
    };
    if result != NO_ERROR {
        return (None, None);
    }
    let Some(remote_name_end) = remote_name.iter().position(|unit| *unit == 0) else {
        return (None, None);
    };
    if remote_name_end == 0 {
        return (None, None);
    }
    let remote_mount = String::from_utf16(&remote_name[..remote_name_end])
        .ok()
        .and_then(|remote| windows_smb_remote_mount_info(&remote));
    remote_name.truncate(remote_name_end + 1);

    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: remote_name.as_mut_ptr(),
        ..Default::default()
    };
    // WNet returns the NETRESOURCEW and its strings in this caller-owned buffer.
    let mut buffer = vec![0usize; 16 * 1024];
    let mut buffer_length = (buffer.len() * std::mem::size_of::<usize>()) as u32;
    let mut system_path = std::ptr::null_mut();
    // SAFETY: resource is initialized and the aligned output buffer has `buffer_length` bytes.
    let result = unsafe {
        WNetGetResourceInformationW(
            &resource,
            buffer.as_mut_ptr().cast(),
            &mut buffer_length,
            &mut system_path,
        )
    };
    if result != NO_ERROR {
        return (None, remote_mount);
    }
    // SAFETY: WNetGetResourceInformationW writes a NETRESOURCEW at the buffer start.
    let info = unsafe { *buffer.as_ptr().cast::<NETRESOURCEW>() };
    (
        windows_wide_string_in_buffer(info.lpProvider.cast_const(), &buffer),
        remote_mount,
    )
}

#[cfg(any(target_os = "windows", test))]
fn windows_smb_remote_mount_info(remote: &str) -> Option<RemoteMountInfo> {
    let remote = remote
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| remote.strip_prefix(r"\\"))?
        .trim_end_matches('\\');
    let mut parts = remote.split('\\');
    let server = parts.next()?;
    let path: Vec<_> = parts.collect();
    let invalid_component = |value: &str| {
        value.is_empty()
            || value == "."
            || value == ".."
            || value
                .chars()
                .any(|character| matches!(character, '\\' | '/' | '\0'))
    };
    if invalid_component(server)
        || path.is_empty()
        || path.iter().any(|part| invalid_component(part))
    {
        return None;
    }
    Some(RemoteMountInfo {
        server: server.to_owned(),
        remote_path: path.join("/"),
        username: None,
    })
}

#[cfg(target_os = "windows")]
fn windows_wide_string_in_buffer(value: *const u16, buffer: &[usize]) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let start = buffer.as_ptr() as usize;
    let end = start.checked_add(buffer.len() * std::mem::size_of::<usize>())?;
    let address = value as usize;
    if address < start || address >= end || (address - start) % std::mem::size_of::<u16>() != 0 {
        return None;
    }
    let units = (end - address) / std::mem::size_of::<u16>();
    // SAFETY: WNet returns this pointer into the caller-owned buffer; its bounds
    // are checked above before forming the UTF-16 slice.
    let value = unsafe { std::slice::from_raw_parts(value, units) };
    let end = value.iter().position(|unit| *unit == 0)?;
    String::from_utf16(&value[..end]).ok()
}

#[cfg(any(target_os = "windows", test))]
fn classify_windows_network_provider(
    provider: Option<&str>,
    smb_provider: Option<&str>,
    nfs_provider: Option<&str>,
) -> VolumeKind {
    let Some(provider) = provider.filter(|provider| !provider.is_empty()) else {
        return VolumeKind::OtherNetwork;
    };
    if smb_provider
        .is_some_and(|expected| !expected.is_empty() && provider.eq_ignore_ascii_case(expected))
    {
        VolumeKind::Smb
    } else if nfs_provider
        .is_some_and(|expected| !expected.is_empty() && provider.eq_ignore_ascii_case(expected))
    {
        VolumeKind::Nfs
    } else {
        VolumeKind::OtherNetwork
    }
}

#[cfg(target_os = "windows")]
fn mount_network_share_windows(
    request: &NetworkMountRequest,
    drive: &str,
) -> Result<(), PlatformError> {
    match request.protocol {
        NetworkMountProtocol::Smb => {
            let target = format!(
                r"\\{}\{}",
                request.server,
                request.share_path.trim_start_matches('/')
            );
            run_command(
                Command::new("net").args(["use", drive, &target, "/persistent:no"]),
                "net use",
                NETWORK_COMMAND_TIMEOUT,
            )
        }
        NetworkMountProtocol::Nfs => {
            let target = format!(
                "{}:/{}",
                request.server,
                request.share_path.trim_start_matches('/')
            );
            run_command(
                Command::new("mount").args(["-o", "anon", &target, drive]),
                "mount",
                NETWORK_COMMAND_TIMEOUT,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_smb_remote_names_preserve_the_complete_mapped_root() {
        let root = RemoteMountInfo {
            server: "Server".into(),
            remote_path: "Share".into(),
            username: None,
        };
        let subfolder = RemoteMountInfo {
            server: "Server".into(),
            remote_path: "Share/Folder".into(),
            username: None,
        };
        assert_eq!(
            windows_smb_remote_mount_info(r"\\Server\Share"),
            Some(root.clone())
        );
        assert_eq!(
            windows_smb_remote_mount_info(r"\\?\UNC\Server\Share"),
            Some(root)
        );
        assert_eq!(
            windows_smb_remote_mount_info(r"\\Server\Share\Folder"),
            Some(subfolder.clone())
        );
        assert_eq!(
            windows_smb_remote_mount_info(r"\\?\UNC\Server\Share\Folder"),
            Some(subfolder)
        );
        assert!(windows_smb_remote_mount_info(r"\\Server\Share\..\Other").is_none());
        assert!(windows_smb_remote_mount_info(r"\\Server\Share\\Folder").is_none());
        assert!(windows_smb_remote_mount_info(r"Server\Share").is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn drive_move_fails_closed_on_ambiguous_mounts() {
        let root = PathBuf::from("/");
        let mount = PathBuf::from("/mnt/share");
        assert!(is_longest_mount_allowed(vec![
            (root.clone(), true),
            (mount.clone(), true),
        ]));
        assert!(!is_longest_mount_allowed(vec![
            (root, true),
            (mount.clone(), true),
            (mount, false),
        ]));
        assert!(!is_longest_mount_allowed(Vec::new()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_known_local_linux_filesystems_are_accepted() {
        assert!(is_known_local_linux_filesystem("ext4"));
        assert!(is_known_local_linux_filesystem("fuseblk"));
        assert!(is_known_local_linux_filesystem("tmpfs"));
        for remote_or_unknown in ["cifs", "nfs4", "fuse.sshfs", "fuse.rclone", "unknown"] {
            assert!(!is_known_local_linux_filesystem(remote_or_unknown));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cloud_fuse_mounts_are_not_confirmed_local() {
        use std::os::unix::ffi::OsStrExt;
        let table = b"disk / ext4 rw 0 0\ncloud /mnt/cloud\xc2\xa0drive fuse.rclone rw 0 0\nusb /mnt/\xff fuse.unknown rw 0 0\n";
        assert!(!is_local_linux_mount(
            Path::new(std::ffi::OsStr::from_bytes(b"/mnt/\xff/photo")),
            table
        ));
        assert!(is_local_linux_mount(
            Path::new("/home/user/photo.jpg"),
            table
        ));
        assert!(!is_local_linux_mount(
            Path::new("/mnt/cloud\u{a0}drive/photo.jpg"),
            table
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn preview_mount_policy_allows_recognized_network_but_blocks_unknown_fuse() {
        let table = concat!(
            "disk / ext4 rw 0 0\n",
            "server:/photos /mnt/nfs nfs4 rw 0 0\n",
            "//server/photos /mnt/smb cifs rw 0 0\n",
            "server:/photos /mnt/sshfs fuse.sshfs rw 0 0\n",
            "server /mnt/dav davfs rw 0 0\n",
            "cloud /mnt/cloud fuse.rclone rw 0 0\n",
        )
        .as_bytes();
        for path in [
            "/home/user/photo.jpg",
            "/mnt/nfs/photo.jpg",
            "/mnt/smb/photo.jpg",
            "/mnt/sshfs/photo.jpg",
            "/mnt/dav/photo.jpg",
        ] {
            assert!(is_known_local_or_network_linux_mount(
                Path::new(path),
                table
            ));
        }
        assert!(!is_known_local_or_network_linux_mount(
            Path::new("/mnt/cloud/photo.jpg"),
            table
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gvfs_network_paths_are_recognized_without_allowing_unknown_entries() {
        let root = Path::new("/run/user/1000/gvfs");
        assert_eq!(
            known_gvfs_network_path_under(
                &root.join("smb-share:server=nas,share=photos/photo.jpg"),
                root
            ),
            Some(true)
        );
        assert_eq!(
            known_gvfs_network_path_under(&root.join("unknown:mount=file/photo.jpg"), root),
            Some(false)
        );
        assert_eq!(
            known_gvfs_network_path_under(Path::new("/home/user/photo.jpg"), root),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_discovery_matches_the_unescaped_export_and_rejects_stacked_roots() {
        let request = NetworkMountRequest {
            protocol: NetworkMountProtocol::Nfs,
            server: "nas".into(),
            share_path: "/My Photos".into(),
            username: None,
        };
        let table = b"other:/My\\040Photos /mnt/a nfs rw\nnas:/My\\040Photos /mnt/My\\040Photos nfs4 rw\n//nas/Team\\040Photos /mnt/b cifs rw,username=user\n";
        let mut volumes: Vec<_> = linux_mounts(table).filter_map(linux_volume).collect();
        let smb = volumes[2].remote.as_ref().unwrap();
        assert_eq!(smb.remote_path, "Team Photos");
        assert_eq!(smb.username.as_deref(), Some("user"));
        assert_eq!(
            find_existing_network_mount(&volumes, &request)
                .unwrap()
                .mount_path,
            Path::new("/mnt/My Photos")
        );
        volumes
            .extend(linux_mounts(b"/dev/\xff /mnt/My\\040Photos ext4 rw").filter_map(linux_volume));
        sort_mounted_volumes(&mut volumes);
        assert!(find_existing_network_mount(&volumes, &request).is_none());
    }

    #[test]
    fn gvfs_mount_names_map_to_network_volumes() {
        assert_eq!(
            parse_gvfs_mount_name("smb-share:server=nas.local,share=photos,user=me"),
            Some((VolumeKind::Smb, "photos".to_string()))
        );
        assert_eq!(
            parse_gvfs_mount_name("nfs:host=nas,prefix=%2Fexport%2Fmedia"),
            Some((VolumeKind::Nfs, "media".to_string()))
        );
        assert_eq!(
            parse_gvfs_mount_name("sftp:host=build.example.com,user=ci"),
            Some((VolumeKind::OtherNetwork, "build.example.com".to_string()))
        );
        assert_eq!(parse_gvfs_mount_name("mtp:host=Android_1234"), None);
        assert_eq!(parse_gvfs_mount_name("not-a-mount"), None);
    }

    #[test]
    fn percent_decoding_keeps_invalid_escapes_verbatim() {
        assert_eq!(percent_decode("My%20Share"), "My Share");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_kernel_table_identifies_local_startup_disk() {
        assert!(is_local_filesystem(Path::new("/")));
        assert!(is_local_filesystem(
            &std::env::temp_dir().canonicalize().unwrap()
        ));
        assert!(list_mounted_volumes()
            .unwrap()
            .iter()
            .all(|volume| volume.mount_path.parent() == Some(Path::new("/Volumes"))));
    }

    #[test]
    fn drive_move_accepts_only_known_local_windows_drive_types() {
        for local in [2, 3, 6] {
            // Removable, fixed, RAM disk.
            assert!(is_local_windows_drive_type(local), "drive type {local}");
        }
        for other in [0, 1, 4, 5, 7] {
            // Unknown, no root, remote, optical, unrecognized.
            assert!(!is_local_windows_drive_type(other), "drive type {other}");
        }
    }

    #[test]
    fn windows_network_provider_detection_does_not_assume_every_remote_drive_is_smb() {
        assert_eq!(
            classify_windows_network_provider(
                Some("Microsoft Windows Network"),
                Some("microsoft windows network"),
                Some("Microsoft NFS"),
            ),
            VolumeKind::Smb
        );
        assert_eq!(
            classify_windows_network_provider(
                Some("Microsoft NFS"),
                Some("Microsoft Windows Network"),
                Some("Microsoft NFS"),
            ),
            VolumeKind::Nfs
        );
        assert_eq!(
            classify_windows_network_provider(
                Some("Other Network Provider"),
                Some("Microsoft Windows Network"),
                Some("Microsoft NFS"),
            ),
            VolumeKind::OtherNetwork
        );
        assert_eq!(
            classify_windows_network_provider(None, Some("Microsoft Windows Network"), None),
            VolumeKind::OtherNetwork
        );
    }

    #[test]
    fn disk_share_names_keep_their_spaces() {
        assert_eq!(
            disk_share_name("My Share        Disk").as_deref(),
            Some("My Share")
        );
        assert_eq!(disk_share_name("Photos  Disk").as_deref(), Some("Photos"));
        assert_eq!(
            disk_share_name("Disk Backup  Disk").as_deref(),
            Some("Disk Backup")
        );
        assert_eq!(
            disk_share_name("A very long share name Disk").as_deref(),
            Some("A very long share name")
        );
        assert_eq!(disk_share_name("IPC$  IPC  IPC Service"), None);
        assert_eq!(
            disk_share_name("My Disk Station Backup Disk").as_deref(),
            Some("My Disk Station Backup")
        );
        assert_eq!(disk_share_name("My Disk        IPC       Remote IPC"), None);
        assert_eq!(disk_share_name("My Disk IPC Remote IPC"), None);
        assert_eq!(
            disk_share_name("Long Share Name Disk  Disk backup").as_deref(),
            Some("Long Share Name")
        );
        assert_eq!(
            disk_share_name("Long Name Disk  IPC share").as_deref(),
            Some("Long Name")
        );
        // Two fields with an exact type token second are a padded row
        // whose name itself ends in a type word (empty Comment).
        assert_eq!(
            disk_share_name("Backup Disk  Disk").as_deref(),
            Some("Backup Disk")
        );
        assert_eq!(
            disk_share_name("Shared Print  Disk").as_deref(),
            Some("Shared Print")
        );
        assert_eq!(disk_share_name("Long Share Name Disk  Print"), None);
        assert_eq!(disk_share_name("NoTypeHere"), None);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn export_paths_keep_their_spaces() {
        assert_eq!(
            export_path("/my export  nas.local").as_deref(),
            Some("/my export")
        );
        assert_eq!(
            export_path("/srv/share host1,host2").as_deref(),
            Some("/srv/share")
        );
        assert_eq!(
            export_path("/mnt/a\u{a0}b  nas.local").as_deref(),
            Some("/mnt/a\u{a0}b")
        );
        assert_eq!(export_path("relative  host"), None);
    }

    #[cfg(unix)]
    #[test]
    fn command_output_kills_commands_that_exceed_the_timeout() {
        let started = Instant::now();
        let result = command_output(
            Command::new("sleep").arg("5"),
            "sleep",
            Duration::from_millis(200),
        );
        assert!(
            matches!(result, Err(PlatformError::Mount { message }) if message.contains("did not finish"))
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn failed_share_listing_is_an_error_rather_than_no_shares() {
        let output = command_output(
            Command::new("sh").args(["-c", "echo 'Connection to nas failed' >&2; exit 1"]),
            "smbclient",
            Duration::from_secs(5),
        )
        .expect("run sh");
        let error = shares_or_command_error(Vec::new(), &output, "smbclient")
            .expect_err("failure must surface");
        assert!(error.to_string().contains("Connection to nas failed"));
    }
}
