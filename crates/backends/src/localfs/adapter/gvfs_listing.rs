use super::{local_name_entry, BulkAttrs, RawEntryType, RawListEntry};
use futures_util::{stream, StreamExt};
use iris_core_domain::types::list::ListedEntry;
use iris_core_domain::types::object::{BackendId, StableId};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, Proxy};

const GVFS_ROOT: &str = "gvfs";
const GVFS_TRACKER_PATH: &str = "/org/gtk/vfs/mounttracker";
const GVFS_TRACKER_INTERFACE: &str = "org.gtk.vfs.MountTracker";
const GVFS_MOUNT_INTERFACE: &str = "org.gtk.vfs.Mount";
const GVFS_ATTRIBUTES: &str = "standard::name,standard::type,standard::size,standard::is-symlink,time::modified,time::modified-usec,time::created,time::created-usec";
const GVFS_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);
const GVFS_ENUMERATION_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const GVFS_CHANNEL_CAPACITY: usize = 200;

static NEXT_ENUMERATOR_ID: AtomicU64 = AtomicU64::new(1);

type MountInfo = (
    String,
    OwnedObjectPath,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    Vec<u8>,
    (Vec<u8>, HashMap<String, OwnedValue>),
    Vec<u8>,
);
type Attribute = (String, u32, OwnedValue);
type EntryStream = futures_util::stream::BoxStream<'static, io::Result<ListedEntry>>;

/// Use GVFS's batched mount enumerator only for its usual FUSE locations.
/// Missing bus services and older/incompatible mount interfaces retain the
/// ordinary `ReadDir` implementation.
pub(super) async fn try_directory_entries(
    path: PathBuf,
    backend: BackendId,
    parent: StableId,
) -> Option<EntryStream> {
    if !under_gvfs_root(&path) || path.to_str().is_none() {
        return None;
    }

    let connection = tokio::time::timeout(GVFS_FALLBACK_TIMEOUT, Connection::session())
        .await
        .ok()?
        .ok()?;
    let tracker = tokio::time::timeout(
        GVFS_FALLBACK_TIMEOUT,
        Proxy::new(
            &connection,
            "org.gtk.vfs.Daemon",
            GVFS_TRACKER_PATH,
            GVFS_TRACKER_INTERFACE,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let fuse_path = nul_terminated(path.as_os_str().as_bytes());
    let mount: MountInfo = tokio::time::timeout(
        GVFS_FALLBACK_TIMEOUT,
        tracker.call("LookupMountByFusePath", &fuse_path),
    )
    .await
    .ok()?
    .ok()?;
    let (bus_name, mount_object, _, _, _, _, _, _, _, default_location, _, _) = mount;
    let mount_root = fuse_path_from_default_location(&default_location)?;
    if !under_gvfs_root(&mount_root) {
        return None;
    }
    let relative = path.strip_prefix(&mount_root).ok()?;
    let path_data = gvfs_relative_path_data(relative)?;

    let callback_path = format!(
        "/org/iris/GvfsEnumerator/{}",
        NEXT_ENUMERATOR_ID.fetch_add(1, Ordering::Relaxed)
    );
    let (sender, mut receiver) = mpsc::channel(GVFS_CHANNEL_CAPACITY);
    connection
        .object_server()
        .at(
            callback_path.as_str(),
            Enumerator {
                path: path.clone(),
                sender: sender.clone(),
            },
        )
        .await
        .ok()?;

    let mount_path = mount_object.to_string();
    let uri = path.to_str()?.to_owned();
    let callback_for_call = callback_path.clone();
    let sender_for_call = sender.clone();
    let call_connection = connection.clone();
    tokio::spawn(async move {
        let result = async {
            let proxy =
                Proxy::new(&call_connection, bus_name, mount_path, GVFS_MOUNT_INTERFACE).await?;
            let args = (path_data, callback_for_call, GVFS_ATTRIBUTES, 0u32, uri);
            proxy.call::<_, _, ()>("Enumerate", &args).await
        };
        tokio::select! {
            result = result => {
                let event = match result {
                    Ok(()) => EnumerationEvent::Accepted,
                    Err(error) => EnumerationEvent::Failed(error.to_string()),
                };
                let _ = sender_for_call.send(event).await;
            }
            _ = sender_for_call.closed() => {}
        }
    });

    let first = tokio::time::timeout(GVFS_FALLBACK_TIMEOUT, receiver.recv())
        .await
        .ok()??;
    let first = first_listing_event(&mut receiver, first, GVFS_ENUMERATION_IDLE_TIMEOUT).await?;
    Some(enumeration_stream(
        receiver, connection, backend, parent, first,
    ))
}

fn under_gvfs_root(path: &Path) -> bool {
    let mut roots = Vec::with_capacity(2);
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        roots.push(PathBuf::from(runtime_dir).join(GVFS_ROOT));
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".gvfs"));
    }
    roots.iter().any(|root| is_mount_child(path, root))
}

fn is_mount_child(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn nul_terminated(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len() + 1);
    result.extend_from_slice(bytes);
    result.push(0);
    result
}

fn fuse_path_from_default_location(bytes: &[u8]) -> Option<PathBuf> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.is_empty() || bytes.contains(&0) || bytes.first() != Some(&b'/') {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

fn gvfs_relative_path_data(relative: &Path) -> Option<Vec<u8>> {
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return None;
    }
    let bytes = relative.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return None;
    }
    let mut result = Vec::with_capacity(bytes.len() + 2);
    result.push(b'/');
    if relative != Path::new("") && relative != Path::new(".") {
        result.extend_from_slice(bytes);
    }
    result.push(0);
    Some(result)
}

struct Enumerator {
    path: PathBuf,
    sender: mpsc::Sender<EnumerationEvent>,
}

#[zbus::interface(name = "org.gtk.vfs.Enumerator")]
impl Enumerator {
    async fn got_info(&self, infos: Vec<Vec<Attribute>>) {
        for info in infos {
            let Some(entry) = raw_entry(&self.path, info) else {
                let _ = self
                    .sender
                    .send(EnumerationEvent::Failed(
                        "GVFS returned an invalid entry name".to_string(),
                    ))
                    .await;
                return;
            };
            if self
                .sender
                .send(EnumerationEvent::Entry(entry))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    async fn done(&self) {
        let _ = self.sender.send(EnumerationEvent::Done).await;
    }
}

enum EnumerationEvent {
    Entry(RawListEntry),
    Done,
    Accepted,
    Failed(String),
}

async fn first_listing_event(
    receiver: &mut mpsc::Receiver<EnumerationEvent>,
    mut event: EnumerationEvent,
    idle_timeout: Duration,
) -> Option<EnumerationEvent> {
    loop {
        match event {
            ready @ (EnumerationEvent::Entry(_) | EnumerationEvent::Done) => return Some(ready),
            EnumerationEvent::Accepted => {
                event = receive_event(receiver, idle_timeout).await.ok()?
            }
            EnumerationEvent::Failed(_) => return None,
        }
    }
}

async fn receive_event(
    receiver: &mut mpsc::Receiver<EnumerationEvent>,
    idle_timeout: Duration,
) -> io::Result<EnumerationEvent> {
    match tokio::time::timeout(idle_timeout, receiver.recv()).await {
        Ok(Some(event)) => Ok(event),
        Ok(None) => Err(io::Error::other("GVFS enumerator closed before completion")),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GVFS enumeration stopped responding before completion",
        )),
    }
}

fn raw_entry(directory: &Path, info: Vec<Attribute>) -> Option<RawListEntry> {
    let mut name = None;
    let mut file_type = None;
    let mut is_symlink = false;
    let mut size = None;
    let mut modified = None;
    let mut modified_usec = 0;
    let mut created = None;
    let mut created_usec = 0;

    for (key, status, value) in info {
        if status != 0 {
            continue;
        }
        match key.as_str() {
            "standard::name" => name = Vec::<u8>::try_from(value).ok(),
            "standard::type" => file_type = u32::try_from(value).ok(),
            "standard::is-symlink" => is_symlink = bool::try_from(value).unwrap_or(false),
            "standard::size" => size = u64::try_from(value).ok(),
            "time::modified" => modified = u64::try_from(value).ok(),
            "time::modified-usec" => modified_usec = u32::try_from(value).unwrap_or(0),
            "time::created" => created = u64::try_from(value).ok(),
            "time::created-usec" => created_usec = u32::try_from(value).unwrap_or(0),
            _ => {}
        }
    }

    // GVFS exposes standard::name as a GLib byte string (`^ay`), including its NUL.
    let mut name = name?;
    if name.pop() != Some(0)
        || name.is_empty()
        || name.as_slice() == b"."
        || name.as_slice() == b".."
        || name.contains(&b'/')
        || name.contains(&0)
    {
        return None;
    }
    let name = OsString::from_vec(name);
    let display_name = name.to_string_lossy().into_owned();
    let is_symlink = is_symlink || file_type == Some(3);
    let entry_type = match file_type {
        Some(kind @ 1..=6) => RawEntryType::Known {
            is_dir: kind == 2,
            is_symlink,
        },
        Some(_) | None => RawEntryType::Unknown,
    };
    let bulk_attrs = if matches!(
        entry_type,
        RawEntryType::Known {
            is_symlink: false,
            ..
        }
    ) {
        modified
            .and_then(|seconds| timestamp(seconds, modified_usec))
            .and_then(|mtime| {
                let is_regular_file = file_type == Some(1);
                if is_regular_file && size.is_none() {
                    return None;
                }
                Some(BulkAttrs {
                    size: is_regular_file.then_some(size).flatten(),
                    mtime,
                    ctime: created.and_then(|seconds| timestamp(seconds, created_usec)),
                })
            })
    } else {
        None
    };

    Some(RawListEntry {
        path: directory.join(&name),
        name: display_name,
        entry_type,
        bulk_attrs,
    })
}

fn timestamp(seconds: u64, microseconds: u32) -> Option<SystemTime> {
    if microseconds >= 1_000_000 {
        return None;
    }
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds))?
        .checked_add(Duration::from_micros(u64::from(microseconds)))
}

struct GvfsStreamState {
    receiver: mpsc::Receiver<EnumerationEvent>,
    _connection: Connection,
    backend: BackendId,
    parent: StableId,
    first: Option<EnumerationEvent>,
    done: bool,
}

fn enumeration_stream(
    receiver: mpsc::Receiver<EnumerationEvent>,
    connection: Connection,
    backend: BackendId,
    parent: StableId,
    first: EnumerationEvent,
) -> EntryStream {
    stream::unfold(
        GvfsStreamState {
            receiver,
            _connection: connection,
            backend,
            parent,
            first: Some(first),
            done: false,
        },
        |mut state| async move {
            if state.done {
                return None;
            }
            loop {
                let event = match state.first.take() {
                    Some(event) => event,
                    None => match receive_event(&mut state.receiver, GVFS_ENUMERATION_IDLE_TIMEOUT)
                        .await
                    {
                        Ok(event) => event,
                        Err(error) => {
                            state.done = true;
                            return Some((Err(error), state));
                        }
                    },
                };
                match event {
                    EnumerationEvent::Entry(entry) => {
                        let listed = local_name_entry(
                            &state.backend,
                            &entry.path,
                            entry.path.to_string_lossy().into_owned(),
                            &state.parent,
                            entry.name,
                            entry.entry_type,
                            entry.bulk_attrs,
                        );
                        return Some((Ok(listed), state));
                    }
                    EnumerationEvent::Done => return None,
                    EnumerationEvent::Accepted => continue,
                    EnumerationEvent::Failed(message) => {
                        state.done = true;
                        return Some((Err(io::Error::other(message)), state));
                    }
                }
            }
        },
    )
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn attr(name: &str, value: impl Into<Value<'static>>) -> Attribute {
        (
            name.to_string(),
            0,
            OwnedValue::try_from(value.into()).expect("owned test attribute"),
        )
    }

    #[test]
    fn bulk_entries_preserve_metadata_and_leave_symlinks_for_following_stat() {
        let directory = Path::new("/run/user/1000/gvfs/share");
        let file = raw_entry(
            directory,
            vec![
                attr("standard::name", b"file.bin\0".to_vec()),
                attr("standard::type", 1u32),
                attr("standard::size", 42u64),
                attr("time::modified", 1_700_000_000u64),
                attr("time::modified-usec", 123_456u32),
                attr("time::created", 1_600_000_000u64),
                attr("time::created-usec", 654_321u32),
            ],
        )
        .expect("file entry");
        assert!(matches!(
            file.entry_type,
            RawEntryType::Known {
                is_dir: false,
                is_symlink: false
            }
        ));
        let metadata = file.bulk_attrs.expect("bulk metadata");
        assert_eq!(metadata.size, Some(42));
        assert_eq!(metadata.mtime, timestamp(1_700_000_000, 123_456).unwrap());
        assert_eq!(metadata.ctime, timestamp(1_600_000_000, 654_321));

        let symlink = raw_entry(
            directory,
            vec![
                attr("standard::name", b"link\0".to_vec()),
                attr("standard::type", 3u32),
                attr("standard::is-symlink", true),
                attr("standard::size", 5u64),
                attr("time::modified", 1_700_000_000u64),
            ],
        )
        .expect("symlink entry");
        assert!(matches!(
            symlink.entry_type,
            RawEntryType::Known {
                is_symlink: true,
                ..
            }
        ));
        assert!(symlink.bulk_attrs.is_none());
    }

    #[test]
    fn byte_string_names_preserve_native_path_bytes() {
        let bytes = vec![b'f', 0xff, b'o'];
        let mut wire_name = bytes.clone();
        wire_name.push(0);
        let entry = raw_entry(
            Path::new("/run/user/1000/gvfs/share"),
            vec![
                attr("standard::name", wire_name),
                attr("standard::type", 1u32),
            ],
        )
        .expect("byte-string name");
        assert_eq!(entry.path.file_name().unwrap().as_bytes(), bytes);
        assert_eq!(entry.name, "f\u{fffd}o");
    }

    #[test]
    fn unsafe_or_incomplete_names_are_not_joined_into_directory_paths() {
        let directory = Path::new("/run/user/1000/gvfs/share");
        for name in ["", ".", "..", "../escape", "a/b"] {
            let mut wire_name = name.as_bytes().to_vec();
            wire_name.push(0);
            assert!(raw_entry(
                directory,
                vec![
                    attr("standard::name", wire_name),
                    attr("standard::type", 1u32)
                ]
            )
            .is_none());
        }
        for malformed in [
            b"file.bin".to_vec(),
            b"file.bin\0\0".to_vec(),
            b"fi\0le.bin\0".to_vec(),
        ] {
            assert!(raw_entry(
                directory,
                vec![
                    attr("standard::name", malformed),
                    attr("standard::type", 1u32)
                ]
            )
            .is_none());
        }
        assert!(raw_entry(directory, vec![attr("standard::type", 1u32)]).is_none());
    }

    #[test]
    fn gvfs_path_bytes_are_nul_terminated_and_relative_to_the_mount_root() {
        assert_eq!(
            nul_terminated(b"/run/user/1000/gvfs/share"),
            b"/run/user/1000/gvfs/share\0"
        );
        assert_eq!(
            gvfs_relative_path_data(Path::new("folder/file")).as_deref(),
            Some(&b"/folder/file\0"[..])
        );
        assert_eq!(
            gvfs_relative_path_data(Path::new(".")).as_deref(),
            Some(&b"/\0"[..])
        );
        assert_eq!(
            fuse_path_from_default_location(b"/run/user/1000/gvfs/share\0"),
            Some(PathBuf::from("/run/user/1000/gvfs/share"))
        );
    }

    #[test]
    fn gvfs_root_matching_is_component_bounded() {
        let root = Path::new("/run/user/1000/gvfs");
        assert!(is_mount_child(Path::new("/run/user/1000/gvfs/share"), root));
        assert!(!is_mount_child(root, root));
        assert!(!is_mount_child(
            Path::new("/run/user/1000/gvfs-old/share"),
            root
        ));
    }

    #[tokio::test]
    async fn accepted_enumeration_without_callbacks_falls_back_before_any_row() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(EnumerationEvent::Accepted).await.unwrap();
        let accepted = receiver.recv().await.unwrap();
        assert!(
            first_listing_event(&mut receiver, accepted, Duration::from_millis(5))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn enumeration_idle_after_a_row_is_an_incomplete_listing_error() {
        let (sender, mut receiver) = mpsc::channel(2);
        sender.send(EnumerationEvent::Accepted).await.unwrap();
        sender
            .send(EnumerationEvent::Entry(RawListEntry {
                path: PathBuf::from("/run/user/1000/gvfs/share/file"),
                name: "file".to_string(),
                entry_type: RawEntryType::Unknown,
                bulk_attrs: None,
            }))
            .await
            .unwrap();
        let accepted = receiver.recv().await.unwrap();
        let first = first_listing_event(&mut receiver, accepted, Duration::from_millis(5))
            .await
            .expect("entry arrives");
        assert!(matches!(first, EnumerationEvent::Entry(_)));
        let error = match receive_event(&mut receiver, Duration::from_millis(5)).await {
            Err(error) => error,
            Ok(_) => panic!("idle enumeration unexpectedly produced an event"),
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn callback_forwards_entries_and_completion() {
        let (sender, mut receiver) = mpsc::channel(2);
        let callback = Enumerator {
            path: PathBuf::from("/run/user/1000/gvfs/share"),
            sender,
        };
        callback
            .got_info(vec![vec![
                attr("standard::name", b"file.bin\0".to_vec()),
                attr("standard::type", 1u32),
                attr("standard::size", 42u64),
                attr("time::modified", 1_700_000_000u64),
            ]])
            .await;
        assert!(matches!(
            receiver.recv().await,
            Some(EnumerationEvent::Entry(_))
        ));
        callback.done().await;
        assert!(matches!(
            receiver.recv().await,
            Some(EnumerationEvent::Done)
        ));
    }

    #[tokio::test]
    async fn callback_stops_when_the_listing_consumer_cancels() {
        let (sender, receiver) = mpsc::channel(1);
        sender.send(EnumerationEvent::Accepted).await.unwrap();
        let callback = Enumerator {
            path: PathBuf::from("/run/user/1000/gvfs/share"),
            sender,
        };
        let task = tokio::spawn(async move {
            callback
                .got_info(vec![vec![
                    attr("standard::name", b"first\0".to_vec()),
                    attr("standard::type", 1u32),
                ]])
                .await;
        });
        tokio::task::yield_now().await;
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("cancelled listing callback returns")
            .expect("callback task completes");
    }

    #[tokio::test]
    async fn malformed_name_types_fail_the_callback_instead_of_dropping_rows() {
        let (sender, mut receiver) = mpsc::channel(1);
        let callback = Enumerator {
            path: PathBuf::from("/run/user/1000/gvfs/share"),
            sender,
        };
        callback
            .got_info(vec![vec![attr("standard::name", 7u32)]])
            .await;
        assert!(matches!(
            receiver.recv().await,
            Some(EnumerationEvent::Failed(_))
        ));
    }

    #[test]
    fn attribute_values_with_wrong_types_do_not_panic_or_create_bulk_metadata() {
        let entry = raw_entry(
            Path::new("/run/user/1000/gvfs/share"),
            vec![
                attr("standard::name", b"file.bin\0".to_vec()),
                attr("standard::type", 1u32),
                attr("standard::size", "not-a-size".to_string()),
                attr("time::modified", 1_700_000_000u64),
            ],
        )
        .expect("name remains listable");
        assert!(entry.bulk_attrs.is_none());
    }
}
