use super::*;
use iris_core_domain::types::error::BackendError;
use iris_thumb_preview::pipeline::SourceSize;
use std::fmt;
use std::io;
use tokio_util::sync::CancellationToken;

const THUMBNAIL_CACHE_MAINTENANCE_INTERVAL: u64 = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThumbnailGenerationError {
    Unsupported(&'static str),
    Canceled,
    Failed(String),
}

impl fmt::Display for ThumbnailGenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(operation) => write!(f, "unsupported operation: {}", operation),
            Self::Canceled => write!(f, "thumbnail generation canceled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl ThumbnailGenerationError {
    fn from_backend_error(error: BackendError) -> Self {
        match error {
            BackendError::Unsupported { operation } => Self::Unsupported(operation),
            BackendError::Internal(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|io_error| io_error.kind() == io::ErrorKind::Interrupted) =>
            {
                Self::Canceled
            }
            other => Self::Failed(other.to_string()),
        }
    }
}

// Win32 file-attribute flags for Cloud Files placeholders. Recall-on-open
// overlaps FILE_ATTRIBUTE_EA outside directory-enumeration information, so it
// is considered only from WIN32_FIND_DATA returned by FindFirstFileW.
/// Recall-on-data-access: placeholder content is not fully local; reading it
/// may hydrate (download) the file.
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
/// Recall-on-open: virtual file with no physical representation. This bit is
/// trustworthy only in directory-enumeration information classes.
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// Pinned: user intent to keep the file available locally, not proof that
/// hydration completed. It never clears a recall signal.
#[cfg(test)]
const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;

/// Classifies the stat-style attributes exposed by `MetadataExt::file_attributes`.
/// Recall-on-open is deliberately excluded because this API is not an
/// enumeration information class and the bit aliases FILE_ATTRIBUTE_EA there.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cloud_placeholder_stat_hydration_risk(file_attributes: u32) -> bool {
    file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0
}

/// Classifies attributes obtained from a Win32 directory-enumeration result.
/// This context distinguishes recall-on-open from the same bit's stat alias.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cloud_placeholder_enumeration_hydration_risk(file_attributes: u32) -> bool {
    file_attributes & (FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0
}

/// Cloud Files placeholder-state flags reported by
/// `CfGetPlaceholderStateFromAttributeTag` (CldApi, Windows 10 1709+). Values
/// mirror `CF_PLACEHOLDER_STATE_*` in `windows-sys` 0.61.2
/// (`Win32_Storage_CloudFilters`): a bitmask where `INVALID` is all bits set.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CF_PLACEHOLDER_STATE_NO_STATES: u32 = 0;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CF_PLACEHOLDER_STATE_PARTIAL: u32 = 16;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK: u32 = 32;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CF_PLACEHOLDER_STATE_INVALID: u32 = u32::MAX;

/// Classifies a `CF_PLACEHOLDER_STATE` value as an *additional*
/// hydration-risk signal. Only the partial-content flags add risk; every other
/// value (including `NO_STATES` and `INVALID`) contributes nothing, so the
/// existing recall-bit classification is never relaxed. `INVALID` is excluded
/// first because it has every bit set, including the partial-content bits.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cloud_placeholder_state_hydration_risk(placeholder_state: u32) -> bool {
    placeholder_state != CF_PLACEHOLDER_STATE_INVALID
        && placeholder_state != CF_PLACEHOLDER_STATE_NO_STATES
        && placeholder_state
            & (CF_PLACEHOLDER_STATE_PARTIAL | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK)
            != 0
}

/// Fail-closed composition of the enumeration recall-bit signal with the Cloud
/// Files placeholder-state signal: the state can only add hydration-risk
/// classifications, never remove ones the recall bits produce. A missing state
/// (`None`, e.g. CldApi unavailable) leaves the recall-bit outcome unchanged.
/// This observation is pre-open only; it does not prevent the file from
/// hydrating between this check and a later open.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cloud_placeholder_enumeration_hydration_risk_with_state(
    file_attributes: u32,
    placeholder_state: Option<u32>,
) -> bool {
    cloud_placeholder_enumeration_hydration_risk(file_attributes)
        || placeholder_state.is_some_and(cloud_placeholder_state_hydration_risk)
}

/// `CfGetPlaceholderStateFromAttributeTag` (CldApi.dll, `system` ABI),
/// resolved dynamically so hosts without CldApi keep recall-bit behavior.
#[cfg(windows)]
type CfPlaceholderStateFromAttributeTagFn = unsafe extern "system" fn(u32, u32) -> u32;

/// File name of the Windows Cloud Files API library, joined onto the
/// System32 directory by [`cldapi_system_dll_path_from_system_dir`]. Kept
/// separate so the join (the Linux-testable half of the hardened resolution)
/// can be unit-tested without touching the loader.
#[cfg_attr(not(windows), allow(dead_code))]
const CLDAPI_DLL_FILE_NAME: &[u16] = &[
    b'c' as u16,
    b'l' as u16,
    b'd' as u16,
    b'a' as u16,
    b'p' as u16,
    b'i' as u16,
    b'.' as u16,
    b'd' as u16,
    b'l' as u16,
    b'l' as u16,
];

/// Joins a System32 directory prefix (wide characters, without NUL) with the
/// CldApi file name into a NUL-terminated absolute path for the loader.
/// Returns `None` when the directory is empty (or only a NUL), so every
/// resolution failure maps to the recall-bit-only fallback. A trailing
/// separator on the directory is honored without doubling it.
#[cfg_attr(not(windows), allow(dead_code))]
fn cldapi_system_dll_path_from_system_dir(system_dir: &[u16]) -> Option<Vec<u16>> {
    let end = system_dir
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(system_dir.len());
    if end == 0 {
        return None;
    }
    let dir = &system_dir[..end];
    let needs_separator = match dir.last() {
        Some(&unit) => unit != b'\\' as u16 && unit != b'/' as u16,
        None => true,
    };
    let capacity = dir.len() + usize::from(needs_separator) + CLDAPI_DLL_FILE_NAME.len() + 1;
    let mut path = Vec::with_capacity(capacity);
    path.extend_from_slice(dir);
    if needs_separator {
        path.push(b'\\' as u16);
    }
    path.extend_from_slice(CLDAPI_DLL_FILE_NAME);
    path.push(0);
    Some(path)
}

#[cfg(windows)]
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

#[cfg(windows)]
extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn LoadLibraryExW(file_name: *const u16, file: isize, flags: u32) -> isize;
    fn GetProcAddress(module: isize, proc_name: *const u8) -> *const core::ffi::c_void;
}

#[cfg(windows)]
fn cldapi_system_dll_path() -> Option<Vec<u16>> {
    const INITIAL_CAPACITY: u32 = 260;
    let mut buffer = vec![0u16; INITIAL_CAPACITY as usize];
    // SAFETY: `buffer` offers `buffer.len()` writable `u16` slots and the
    // length is passed as the capacity; a zero return means the directory is
    // unavailable and maps to `None`.
    let written = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if written == 0 {
        return None;
    }
    let mut len = written as usize;
    if len >= buffer.len() {
        // The buffer was too small; `written` is the required length without
        // the NUL, so retry once with room for it.
        let required = len.checked_add(1)?;
        buffer.resize(required, 0);
        // SAFETY: as above, with the grown buffer.
        let written = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if written == 0 || (written as usize) >= buffer.len() {
            return None;
        }
        len = written as usize;
    }
    cldapi_system_dll_path_from_system_dir(&buffer[..len])
}

#[cfg(windows)]
fn resolve_cf_placeholder_state_fn() -> Option<CfPlaceholderStateFromAttributeTagFn> {
    const PROC_NAME: &[u8] = b"CfGetPlaceholderStateFromAttributeTag\0";
    // The CldApi library is resolved only via its absolute System32 path:
    // no basename lookup and no pre-loaded-module shortcut, so an
    // application-directory or ambient-search-path `cldapi.dll` can never be
    // substituted. Any failure (directory, load, export) maps to `None` and
    // the caller keeps the recall-bit-only behavior.
    let path = cldapi_system_dll_path()?;
    // SAFETY: `path` is a valid NUL-terminated absolute System32 path; a null
    // module handle means CldApi is unavailable and maps to `None`.
    // `PROC_NAME` is NUL-terminated; a null result means the export is
    // missing.
    // SAFETY: a non-null export address is transmuted to the documented
    // signature; null module/export above already returned `None`.
    // The module handle is intentionally never freed: the transmuted export
    // is cached in a `OnceLock`/static for the process lifetime, so
    // unloading it would leave a dangling function pointer.
    let function = unsafe {
        let module = LoadLibraryExW(path.as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module == 0 {
            return None;
        }
        let address = GetProcAddress(module, PROC_NAME.as_ptr());
        if address.is_null() {
            return None;
        }
        std::mem::transmute::<*const core::ffi::c_void, CfPlaceholderStateFromAttributeTagFn>(
            address,
        )
    };
    Some(function)
}

/// Queries `CfGetPlaceholderStateFromAttributeTag` for `(attributes, tag)`
/// without linking CldApi at load time. Returns `None` when CldApi (or its
/// export) is unavailable; otherwise the raw `CF_PLACEHOLDER_STATE` for
/// `cloud_placeholder_state_hydration_risk` to classify.
#[cfg(windows)]
fn cf_placeholder_state_from_attributes(file_attributes: u32, reparse_tag: u32) -> Option<u32> {
    static RESOLVED: std::sync::OnceLock<Option<CfPlaceholderStateFromAttributeTagFn>> =
        std::sync::OnceLock::new();
    let function = (*RESOLVED.get_or_init(resolve_cf_placeholder_state_fn))?;
    // SAFETY: `function` is the CldApi export resolved by name with the
    // documented `(u32, u32) -> u32` signature; the call passes only values and
    // receives a state enum, touching no caller memory.
    Some(unsafe { function(file_attributes, reparse_tag) })
}

/// Win32 symbolic-link reparse tag, returned in `WIN32_FIND_DATAW::dwReserved0`.
#[cfg(windows)]
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// Windows permits at most 63 reparse points in one path (Microsoft Learn:
/// <https://learn.microsoft.com/en-us/windows/win32/fileio/symbolic-link-programming-considerations>).
#[cfg(windows)]
const MAX_WINDOWS_REPARSE_POINTS: usize = 63;

/// Build an extended-length absolute path without resolving any filesystem links.
/// Lexical normalization is required because `\\?\` paths do not normalize `.`
/// or `..`; this only adjusts path syntax and does not open the target.
#[cfg(windows)]
fn extended_find_path(path: &Path) -> std::ffi::OsString {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::Component;

    let mut path_wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let extended_unc = "\\\\?\\UNC\\".encode_utf16().collect::<Vec<_>>();
    let is_extended_unc = path_wide.starts_with(&extended_unc);
    let is_extended_drive = path_wide.len() >= 7
        && path_wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
        && ((b'A' as u16..=b'Z' as u16).contains(&path_wide[4])
            || (b'a' as u16..=b'z' as u16).contains(&path_wide[4]))
        && path_wide[5] == b':' as u16
        && path_wide[6] == b'\\' as u16;
    if is_extended_unc {
        let mut ordinary_unc = [b'\\' as u16, b'\\' as u16].to_vec();
        ordinary_unc.extend_from_slice(&path_wide[extended_unc.len()..]);
        path_wide = ordinary_unc;
    } else if is_extended_drive {
        path_wide.drain(..4);
    }
    let ordinary_path = PathBuf::from(std::ffi::OsString::from_wide(&path_wide));
    let absolute = if ordinary_path.is_absolute() {
        ordinary_path
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(&ordinary_path))
            .unwrap_or(ordinary_path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized
                    .components()
                    .next_back()
                    .is_some_and(|component| matches!(component, Component::Normal(_)))
                {
                    normalized.pop();
                }
            }
        }
    }

    let mut wide = normalized.as_os_str().encode_wide().collect::<Vec<_>>();
    for unit in &mut wide {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        }
    }
    let starts_with = |prefix: &[u16]| wide.starts_with(prefix);
    if starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
        || starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16])
    {
        return std::ffi::OsString::from_wide(&wide);
    }

    let extended_prefix = "\\\\?\\".encode_utf16().collect::<Vec<_>>();
    if starts_with(&[b'\\' as u16, b'\\' as u16]) {
        let unc_prefix = "\\\\?\\UNC\\".encode_utf16().collect::<Vec<_>>();
        let mut extended = unc_prefix;
        extended.extend_from_slice(&wide[2..]);
        std::ffi::OsString::from_wide(&extended)
    } else if wide.len() >= 3 && wide[1] == b':' as u16 && wide[2] == b'\\' as u16 {
        let mut extended = extended_prefix;
        extended.extend_from_slice(&wide);
        std::ffi::OsString::from_wide(&extended)
    } else {
        std::ffi::OsString::from_wide(&wide)
    }
}

#[cfg(windows)]
fn windows_enumeration_metadata(path: &Path) -> Option<(u32, u32)> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    let path_wide = extended_find_path(path)
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: `path_wide` is NUL-terminated and `data` is writable for the
    // duration of the call. FindFirstFileW only queries name/attributes.
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(path_wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a successful FindFirstFileW handle is closed exactly once.
    unsafe { FindClose(handle) };
    Some((data.dwFileAttributes, data.dwReserved0))
}

/// Whether `path` is an online-only Cloud Files placeholder (Windows only).
///
/// FindFirstFileW returns enumeration attributes, including recall-on-open,
/// without opening file contents. When the final path component is a symbolic
/// link, read its reparse target and inspect that target instead; `read_link`
/// reads link metadata without opening the target's contents. Extended-length
/// paths prevent MAX_PATH from silently switching this guard to the fallback.
/// Stat metadata remains a fallback for ordinary paths and can independently
/// detect recall-on-data-access. Unresolvable symbolic links conservatively
/// skip thumbnailing because their target cannot be proven safe to open.
#[cfg(windows)]
fn source_is_cloud_placeholder_with(
    path: &Path,
    mut enumeration_metadata: impl FnMut(&Path) -> Option<(u32, u32)>,
    mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
    mut stat_hydration_risk: impl FnMut(&Path) -> bool,
) -> bool {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let mut target = path.to_path_buf();
    let mut followed_link = false;
    for hop in 0..=MAX_WINDOWS_REPARSE_POINTS {
        let Some((attributes, reparse_tag)) = enumeration_metadata(&target) else {
            // If a symbolic-link target cannot be enumerated, do not allow its
            // original path to proceed to a content open without the guard.
            return followed_link || stat_hydration_risk(&target);
        };
        // The placeholder state is fail-closed: it can only add risk, so a
        // partially-on-disk file with clean recall bits still classifies as a
        // hydration risk, while NO_STATES/INVALID/unavailable leave the
        // recall-bit outcome unchanged. This check observes pre-open metadata
        // only; it does not prevent hydration racing a later open.
        if cloud_placeholder_enumeration_hydration_risk_with_state(
            attributes,
            cf_placeholder_state_from_attributes(attributes, reparse_tag),
        ) {
            return true;
        }
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 || reparse_tag != IO_REPARSE_TAG_SYMLINK {
            return stat_hydration_risk(&target);
        }
        if hop == MAX_WINDOWS_REPARSE_POINTS {
            // Do not manually follow more links than Windows itself permits.
            return true;
        }

        let Ok(link_target) = read_link(&target) else {
            // A known but unreadable link cannot be safely classified.
            return true;
        };
        target = if link_target.is_absolute() {
            link_target
        } else {
            target
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(link_target)
        };
        followed_link = true;
    }

    // A path that exceeds Windows' reparse limit is not safe to open either.
    true
}

#[cfg(windows)]
pub(crate) fn source_is_cloud_placeholder(path: &Path) -> bool {
    source_is_cloud_placeholder_with(
        path,
        windows_enumeration_metadata,
        |candidate: &Path| std::fs::read_link(candidate),
        stat_has_hydration_risk,
    )
}

#[cfg(windows)]
fn stat_has_hydration_risk(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt as _;

    std::fs::metadata(path)
        .map(|metadata| cloud_placeholder_stat_hydration_risk(metadata.file_attributes()))
        .unwrap_or(false)
}

fn local_source_may_be_opened(path: &Path, is_placeholder: impl FnOnce(&Path) -> bool) -> bool {
    !is_placeholder(path)
}

/// Runs an automatic local media probe only when its source is not a recognized
/// Cloud Files placeholder. The classifier is injectable so the suppression
/// path can be tested without a provider or Windows host.
fn run_local_preview_probe<T>(
    path: &Path,
    is_placeholder: impl FnOnce(&Path) -> bool,
    probe: impl FnOnce() -> T,
) -> Option<T> {
    if local_source_may_be_opened(path, is_placeholder) {
        Some(probe())
    } else {
        None
    }
}

async fn run_local_preview_probe_blocking<T>(
    path: PathBuf,
    is_placeholder: impl FnOnce(&Path) -> bool + Send + 'static,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, tokio::task::JoinError>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || run_local_preview_probe(&path, is_placeholder, probe)).await
}

/// Test-only overrides for the automatic local media probes
/// (`AppRuntime::extract_video_duration` and `AppRuntime::extract_pdf_page_count`).
///
/// Each override is consulted at the exact production call site it stands in
/// for, applies only to the guard test's own synthetic paths, and every helper
/// below forwards to the production implementation for any other path (or while
/// no overrides are installed), so release behavior is unchanged and parallel
/// tests never observe a verdict meant for the guard test:
/// - the support gates are forced open only for a guarded path, because
///   minimal-feature builds (as in the Windows-minimal CI job) have no
///   video/PDF decoders and the entry points would otherwise return before
///   reaching the guard;
/// - the classifier verdict is answered inside
///   `local_source_is_cloud_placeholder` itself, so naming a different
///   classifier at an entry-point call site ignores the installed verdict;
/// - the opener stand-ins run only inside the guarded probe closures, so
///   calling an opener without the guard ignores them too.
///
/// Either bypass therefore fails the guard test. Install with
/// `install_test_local_media_probe_overrides`; the verdicts it carries are
/// computed from the production Cloud Files composition over synthetic
/// attributes, so a broken classifier cannot hide behind a hardcoded stub.
#[cfg(test)]
struct TestLocalMediaProbeOverrides {
    paths: Vec<PathBuf>,
    placeholder_verdict: bool,
    video_started: Arc<std::sync::atomic::AtomicBool>,
    video_result: Option<u64>,
    pdf_started: Arc<std::sync::atomic::AtomicBool>,
    pdf_result: Option<u32>,
}

#[cfg(test)]
static TEST_LOCAL_MEDIA_PROBE_OVERRIDES: Mutex<Option<Arc<TestLocalMediaProbeOverrides>>> =
    Mutex::new(None);

/// Clears the installed [`TestLocalMediaProbeOverrides`] on drop, so parallel
/// tests never observe a stale verdict. Mirrors the guard in
/// `with_test_jobs_runtime` (`runtime.rs`).
#[cfg(test)]
struct TestLocalMediaProbeGuard;

#[cfg(test)]
impl Drop for TestLocalMediaProbeGuard {
    fn drop(&mut self) {
        *TEST_LOCAL_MEDIA_PROBE_OVERRIDES
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[cfg(test)]
fn install_test_local_media_probe_overrides(
    overrides: Arc<TestLocalMediaProbeOverrides>,
) -> TestLocalMediaProbeGuard {
    *TEST_LOCAL_MEDIA_PROBE_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(overrides);
    TestLocalMediaProbeGuard
}

#[cfg(test)]
fn test_local_media_probe_overrides() -> Option<Arc<TestLocalMediaProbeOverrides>> {
    TEST_LOCAL_MEDIA_PROBE_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// Installed overrides, but only when they name `path`. Any other path falls
/// through to the production implementation, so parallel tests probing their
/// own files never observe the guard test's verdicts or stand-in results.
#[cfg(test)]
fn test_local_media_probe_overrides_for(path: &Path) -> Option<Arc<TestLocalMediaProbeOverrides>> {
    test_local_media_probe_overrides().filter(|overrides| {
        overrides
            .paths
            .iter()
            .any(|guarded| guarded.as_path() == path)
    })
}

/// Support gate for the local video-duration probe: forced open only for a
/// guarded path while test overrides are installed, otherwise the production
/// capability check.
fn local_video_duration_probe_supported_for(path: &Path) -> bool {
    #[cfg(test)]
    if test_local_media_probe_overrides_for(path).is_some() {
        return true;
    }
    #[cfg(not(test))]
    let _ = path;
    iris_thumb_preview::video::supports_video_thumbnails()
}

/// Support gate for the local PDF page-count probe: forced open only for a
/// guarded path while test overrides are installed, otherwise the production
/// capability check.
fn local_pdf_page_count_probe_supported_for(path: &Path) -> bool {
    #[cfg(test)]
    if test_local_media_probe_overrides_for(path).is_some() {
        return true;
    }
    #[cfg(not(test))]
    let _ = path;
    iris_thumb_preview::pdf::supports_pdf_thumbnails()
}

fn local_source_is_cloud_placeholder(path: &Path) -> bool {
    #[cfg(test)]
    if let Some(overrides) = test_local_media_probe_overrides_for(path) {
        return overrides.placeholder_verdict;
    }
    #[cfg(windows)]
    {
        source_is_cloud_placeholder(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

impl AppRuntime {
    pub fn set_direct_thumbnail_limits(&self, limits: DirectThumbnailLimits) {
        *self
            .direct_thumbnail
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = limits;
    }

    pub fn track_thumbnail_task(
        &self,
        path: &str,
        abort_handle: AbortHandle,
        cancel_token: CancellationToken,
    ) {
        self.thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                path.to_string(),
                TrackedThumbnailTask {
                    abort_handle,
                    cancel_token,
                },
            );
    }

    pub fn finish_thumbnail_task(&self, path: &str) {
        self.thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(path);
    }

    pub fn cancel_thumbnails<I>(&self, paths: I)
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut handles = self
            .thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for path in paths {
            if let Some(task) = handles.remove(path.as_ref()) {
                task.cancel_token.cancel();
                task.abort_handle.abort();
            }
        }
    }

    #[tracing::instrument(
        skip(self, hint, cancel_token),
        fields(path = %object.display_path, max_dimension = hint.max_dimension)
    )]
    pub async fn generate_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, ThumbnailGenerationError> {
        object
            .ensure_operable()
            .map_err(ThumbnailGenerationError::from_backend_error)?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        let (source_metadata, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(ThumbnailGenerationError::Canceled),
            result = self.load_source_metadata(object, &resolved, content_type) => result
                .map(|(metadata, size)| (Some(metadata), size))
                .unwrap_or((None, SourceSize::Unavailable)),
        };
        let encrypt = self.should_encrypt_cache(path, resolved.kind);

        let persistent = source_metadata.as_ref().filter(|_| !encrypt);
        let session = self
            .session_cache
            .as_ref()
            .filter(|_| encrypt)
            .zip(source_metadata.as_ref())
            .map(|(cache, metadata)| {
                (
                    cache,
                    thumbnail_session_cache_key(object, hint.max_dimension, metadata),
                )
            });
        let cached = if let Some((cache, key)) = &session {
            Self::load_session_thumbnail(cache, key)
        } else if let Some(metadata) = persistent {
            self.load_persistent_thumbnail(object, hint, metadata)
        } else {
            Ok(None)
        };
        if let Some(cached) = cached.map_err(ThumbnailGenerationError::Failed)? {
            return Ok(cached);
        }

        // Freedesktop shared cache (Linux, plain local files only): session,
        // then private disk, then shared, then generate. Encrypted-cache
        // sources stay in the session cache and never touch the shared one.
        #[cfg(target_os = "linux")]
        if resolved.kind == VolumeKind::Local && persistent.is_some() {
            if let Some(shared) = Self::load_shared_thumbnail_blocking(path, hint).await {
                return Ok(shared);
            }
        }

        // Keep synchronous local filesystem checks and decodes off async workers.
        // Windows Cloud Files placeholders are rejected before even the local
        // existence check, so a recall-on-open path is never opened by browse.
        let local_generated = if resolved.kind == VolumeKind::Local {
            let path = path.to_path_buf();
            let hint = hint.clone();
            let content_type = content_type.map(str::to_owned);
            let cancel_token = cancel_token.clone();
            let generated = tokio::task::spawn_blocking(move || {
                #[cfg(windows)]
                if !local_source_may_be_opened(&path, source_is_cloud_placeholder) {
                    return Err(ThumbnailGenerationError::Unsupported(
                        "cloud placeholder or unresolved symbolic link",
                    ));
                }
                if !path.exists() {
                    return Ok(None);
                }
                ThumbnailPipeline::generate_from_path(
                    &path,
                    &hint,
                    content_type.as_deref(),
                    &cancel_token,
                )
                .map(Some)
                .map_err(ThumbnailGenerationError::from_backend_error)
            })
            .await
            .map_err(|error| ThumbnailGenerationError::Failed(error.to_string()))??;
            Some(generated)
        } else {
            None
        };

        let generated = if let Some(Some(generated)) = local_generated {
            generated
        } else {
            let object_ref = self
                .source_object_ref(object, &resolved)
                .map_err(ThumbnailGenerationError::Failed)?;
            let limits = *self
                .direct_thumbnail
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ThumbnailPipeline::generate(
                resolved.adapter,
                &object_ref,
                source_size,
                limits,
                hint,
                content_type,
                cancel_token,
            )
            .await
            .map_err(ThumbnailGenerationError::from_backend_error)?
        };

        if cancel_token.is_cancelled() {
            return Err(ThumbnailGenerationError::Canceled);
        }
        if let Some((cache, cache_key)) = session {
            cache
                .put(&cache_key, &generated.data)
                .map_err(|error| ThumbnailGenerationError::Failed(error.to_string()))?;
        } else if let Some(metadata) = persistent {
            self.store_persistent_thumbnail(object, hint, &generated, metadata)
                .map_err(ThumbnailGenerationError::Failed)?;
        }
        #[cfg(target_os = "linux")]
        if resolved.kind == VolumeKind::Local {
            // Publish only against the revision captured before generation;
            // if the source changed underneath decoding, the store refuses.
            if let Some(metadata) = persistent {
                if let (Some(mtime), Some(size)) = (metadata.mtime, metadata.size) {
                    Self::store_shared_thumbnail_blocking(
                        path,
                        hint.max_dimension,
                        &generated,
                        mtime,
                        size,
                    )
                    .await;
                }
            }
        }

        Ok(generated)
    }

    /// Reads duration from local input or remote ranges without generating a thumbnail.
    pub async fn extract_video_duration(
        &self,
        object: &ObjectRef,
        cancel_token: &CancellationToken,
    ) -> Option<u64> {
        if cancel_token.is_cancelled() {
            return None;
        }
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        if !local_video_duration_probe_supported_for(path) {
            return None;
        }
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local {
            let path = path.to_path_buf();
            let token = cancel_token.clone();
            return run_local_preview_probe_blocking(
                path.clone(),
                local_source_is_cloud_placeholder,
                move || {
                    if token.is_cancelled() {
                        return None;
                    }
                    #[cfg(test)]
                    if let Some(overrides) = test_local_media_probe_overrides_for(&path) {
                        overrides
                            .video_started
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        return overrides.video_result;
                    }
                    iris_thumb_preview::video::extract_video_duration(&path, &token)
                },
            )
            .await
            .ok()
            .flatten()
            .flatten();
        }
        if !resolved.adapter.capabilities().can_range_read {
            return None;
        }
        let (_, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return None,
            result = self.load_source_metadata(object, &resolved, None) => result.ok()?,
        };
        let source = self.source_object_ref(object, &resolved).ok()?;
        ThumbnailPipeline::extract_video_duration(
            resolved.adapter,
            &source,
            source_size,
            cancel_token,
        )
        .await
        .ok()
        .flatten()
    }

    /// Reads PDF page count from local input or remote ranges, never a full download.
    pub async fn extract_pdf_page_count(
        &self,
        object: &ObjectRef,
        cancel_token: &CancellationToken,
    ) -> Option<u32> {
        if cancel_token.is_cancelled() {
            return None;
        }
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        if !local_pdf_page_count_probe_supported_for(path) {
            return None;
        }
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local {
            let path = path.to_path_buf();
            let token = cancel_token.clone();
            let probe = run_local_preview_probe_blocking(
                path.clone(),
                local_source_is_cloud_placeholder,
                move || {
                    if token.is_cancelled() {
                        None
                    } else {
                        #[cfg(test)]
                        if let Some(overrides) = test_local_media_probe_overrides_for(&path) {
                            overrides
                                .pdf_started
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            return overrides.pdf_result;
                        }
                        iris_thumb_preview::pdf::pdf_page_count(&path)
                    }
                },
            );
            return tokio::select! {
                biased;
                _ = cancel_token.cancelled() => None,
                result = probe => result.ok().flatten().flatten(),
            };
        }
        if cfg!(target_os = "macos") || !resolved.adapter.capabilities().can_range_read {
            return None;
        }
        let (_, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return None,
            result = self.load_source_metadata(object, &resolved, None) => result.ok()?,
        };
        let source = self.source_object_ref(object, &resolved).ok()?;
        ThumbnailPipeline::extract_pdf_page_count(
            resolved.adapter,
            &source,
            source_size,
            cancel_token,
        )
        .await
        .ok()
        .flatten()
    }

    async fn load_source_metadata(
        &self,
        object: &ObjectRef,
        resolved: &ResolvedBackend,
        content_type: Option<&str>,
    ) -> Result<(CachedObject, SourceSize), String> {
        if resolved.kind == VolumeKind::Local {
            let metadata = tokio::fs::metadata(&object.display_path)
                .await
                .map_err(|error| error.to_string())?;
            let snapshot = CachedObject {
                backend_id: object.key.backend_id.0.clone(),
                stable_id: object.key.stable_id.0.clone(),
                display_path: object.display_path.clone(),
                size: if metadata.is_file() {
                    Some(metadata.len())
                } else {
                    None
                },
                mtime: metadata.modified().ok(),
                content_type: content_type.map(str::to_string),
                etag: None,
                cached_level: MetadataLevel::L1,
                last_accessed: SystemTime::now(),
            };
            let size = SourceSize::Current(snapshot.size);
            return Ok((snapshot, size));
        }

        if let Some(cached) = self.cached_remote_source_metadata(object, content_type) {
            return Ok((cached, SourceSize::Cached));
        }

        let source = self.source_object_ref(object, resolved)?;
        let metadata = resolved
            .adapter
            .stat(&source)
            .await
            .map_err(|error| error.to_string())?;

        let snapshot = CachedObject {
            backend_id: object.key.backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            display_path: object.display_path.clone(),
            size: metadata.size,
            mtime: metadata.mtime,
            content_type: metadata
                .content_type
                .or_else(|| content_type.map(str::to_string)),
            etag: metadata.etag,
            cached_level: metadata.level,
            last_accessed: SystemTime::now(),
        };
        let size = SourceSize::Current(snapshot.size);
        Ok((snapshot, size))
    }

    fn cached_remote_source_metadata(
        &self,
        object: &ObjectRef,
        content_type: Option<&str>,
    ) -> Option<CachedObject> {
        let mut cached = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_object(&object.key.backend_id.0, &object.key.stable_id.0)
            .ok()
            .flatten()?;

        if cached
            .last_accessed
            .elapsed()
            .ok()
            .is_none_or(|age| age > REMOTE_SOURCE_METADATA_CACHE_TTL)
        {
            return None;
        }
        if cached.size.is_none() && cached.mtime.is_none() && cached.content_type.is_none() {
            return None;
        }

        if cached.content_type.is_none() {
            cached.content_type = content_type.map(str::to_string);
        }
        cached.last_accessed = SystemTime::now();
        Some(cached)
    }

    fn load_persistent_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        source_metadata: &CachedObject,
    ) -> Result<Option<ThumbnailResult>, String> {
        let thumbnail_entry = self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_thumbnail(
                &object.key.backend_id.0,
                &object.key.stable_id.0,
                hint.max_dimension,
            )
            .map_err(|error| error.to_string())?;
        let Some(thumbnail_entry) = thumbnail_entry else {
            return Ok(None);
        };
        if !persistent_thumbnail_is_current(&thumbnail_entry, source_metadata)
            || !thumbnail_entry.cache_file_path.exists()
        {
            return Ok(None);
        }

        let bytes = std::fs::read(&thumbnail_entry.cache_file_path).map_err(|error| {
            format!(
                "failed to read cached thumbnail {}: {}",
                thumbnail_entry.cache_file_path.display(),
                error
            )
        })?;
        Ok(thumbnail_result_from_cached_bytes(
            &thumbnail_entry.cache_file_path,
            bytes,
            Some(thumbnail_entry.format),
        ))
    }

    /// Shared-cache lookup on the Tokio blocking pool.
    ///
    /// The synchronous lookup opens/stats the source, reads the cache file,
    /// and inspects/decodes image bytes (regular-file I/O, PNG chunk parsing,
    /// and image decode fallback), none of which yield to the async runtime.
    /// Running it here instead of inline keeps thumbnail bursts from occupying
    /// async workers serving unrelated work. `spawn_blocking` is pooled and
    /// bounded by the runtime, so no custom thread pool is created.
    ///
    /// Cancellation: a `spawn_blocking` task cannot be aborted mid-run. That
    /// matches the previous inline behavior, where cancellation was only
    /// observed at the explicit checkpoints around this lookup (the
    /// `cancelled()` select before it and the `is_cancelled()` check after
    /// generation): the blocking read still runs to completion while an abort
    /// only stops awaiting its result. A join error (panicked or otherwise
    /// lost blocking task) maps to a cache miss, so the request falls through
    /// to generation exactly as a miss did before.
    /// Single `spawn_blocking` offload for shared-cache lookups (test seam).
    ///
    /// Production [`Self::load_shared_thumbnail_blocking`] passes the real
    /// lookup as `op`; tests pass a gate-blocking probe through this same
    /// function, so replacing the `spawn_blocking` below with an inline call
    /// blocks async workers and fails the burst test. A join error maps to a
    /// cache miss, exactly as a miss did before.
    #[cfg(target_os = "linux")]
    async fn load_shared_thumbnail_blocking_with(
        op: impl FnOnce() -> Option<ThumbnailResult> + Send + 'static,
    ) -> Option<ThumbnailResult> {
        tokio::task::spawn_blocking(op).await.unwrap_or(None)
    }

    #[cfg(target_os = "linux")]
    async fn load_shared_thumbnail_blocking(
        path: &Path,
        hint: &ThumbnailHint,
    ) -> Option<ThumbnailResult> {
        let path = path.to_path_buf();
        let hint = hint.clone();
        Self::load_shared_thumbnail_blocking_with(move || Self::load_shared_thumbnail(&path, &hint))
            .await
    }

    /// Shared-cache publish on the Tokio blocking pool (best effort).
    ///
    /// Same blocking-pool rationale as
    /// [`Self::load_shared_thumbnail_blocking`]: the publish path re-stats
    /// the source, decodes and re-encodes the rendition, and writes/renames
    /// the cache file. The result (including a join error) is ignored, just
    /// as every publish failure was ignored before; a blocking task that
    /// outlives an abort still only writes the revision-guarded entry it
    /// already validated against `mtime`/`size`.
    /// Single `spawn_blocking` offload for shared-cache publishes (test seam).
    ///
    /// Production [`Self::store_shared_thumbnail_blocking`] passes the real
    /// publish as `op`; tests pass a gate-blocking probe through this same
    /// function, so replacing the `spawn_blocking` below with an inline call
    /// blocks async workers and fails the burst test. The `Option` carries the
    /// join result (`None` on join error); production ignores it because every
    /// publish failure was already best-effort.
    #[cfg(target_os = "linux")]
    async fn store_shared_thumbnail_blocking_with<R: Send + 'static>(
        op: impl FnOnce() -> R + Send + 'static,
    ) -> Option<R> {
        tokio::task::spawn_blocking(op).await.ok()
    }

    #[cfg(target_os = "linux")]
    async fn store_shared_thumbnail_blocking(
        path: &Path,
        max_dimension: u32,
        generated: &ThumbnailResult,
        mtime: SystemTime,
        size: u64,
    ) {
        let path = path.to_path_buf();
        let generated = generated.clone();
        let _ = Self::store_shared_thumbnail_blocking_with(move || {
            super::shared_thumbnail_cache::store_generated(
                &path,
                max_dimension,
                &generated,
                mtime,
                size,
            )
        })
        .await;
    }

    #[cfg(target_os = "linux")]
    fn load_shared_thumbnail(path: &Path, hint: &ThumbnailHint) -> Option<ThumbnailResult> {
        let bytes = super::shared_thumbnail_cache::load_verified(path, hint.max_dimension)?;
        // Probe against the shared entry path so the format fallback sees the
        // real `.png` extension rather than the source's.
        let cache_path =
            super::shared_thumbnail_cache::shared_thumbnail_path(path, hint.max_dimension)
                .unwrap_or_else(|| path.to_path_buf());
        thumbnail_result_from_cached_bytes(&cache_path, bytes, Some(ImageFormat::Png))
    }

    /// [`Self::load_shared_thumbnail`] with an explicit cache base directory.
    ///
    /// Same decode as production; the only difference is the `_in` lookup so
    /// tests need not mutate the process-wide `XDG_CACHE_HOME`. Used through
    /// [`Self::load_shared_thumbnail_blocking_with`] for fidelity assertions.
    #[cfg(target_os = "linux")]
    #[cfg_attr(not(test), allow(dead_code))]
    fn load_shared_thumbnail_in(
        base: &Path,
        source: &Path,
        max_dimension: u32,
    ) -> Option<ThumbnailResult> {
        let bytes = super::shared_thumbnail_cache::load_verified_in(base, source, max_dimension)?;
        // Probe against the shared entry path so the format fallback sees the
        // real `.png` extension rather than the source's.
        let cache_path =
            super::shared_thumbnail_cache::shared_thumbnail_path_in(base, source, max_dimension)
                .unwrap_or_else(|| source.to_path_buf());
        thumbnail_result_from_cached_bytes(&cache_path, bytes, Some(ImageFormat::Png))
    }

    fn load_session_thumbnail(
        cache: &SessionCache,
        cache_key: &str,
    ) -> Result<Option<ThumbnailResult>, String> {
        match cache.read(cache_key) {
            Ok(bytes) => {
                let result = thumbnail_result_from_cached_bytes(Path::new(""), bytes, None);
                if result.is_none() {
                    let _ = cache.remove(cache_key);
                }
                Ok(result)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn store_persistent_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        generated: &ThumbnailResult,
        source_metadata: &CachedObject,
    ) -> Result<(), String> {
        let Some(dir) = self.cache_dir("thumbnail-cache") else {
            return Ok(());
        };
        let cache_file_path =
            persistent_thumbnail_path(&dir, object, hint.max_dimension, &generated.format);

        if let Some(parent) = cache_file_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&cache_file_path, &generated.data).map_err(|error| {
            format!(
                "failed to write cached thumbnail {}: {}",
                cache_file_path.display(),
                error
            )
        })?;

        let thumbnail_entry = ThumbnailEntry {
            backend_id: object.key.backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            dimension: hint.max_dimension,
            format: generated.format.clone(),
            cache_file_path: cache_file_path.clone(),
            byte_size: generated.data.len() as u64,
            generated_at: SystemTime::now(),
            source_size: source_metadata.size,
            source_mtime: source_metadata.mtime,
            source_etag: source_metadata.etag.clone(),
        };

        let previous_thumbnail_path = {
            let catalog = self
                .catalog
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let previous = catalog
                .get_thumbnail(
                    &object.key.backend_id.0,
                    &object.key.stable_id.0,
                    hint.max_dimension,
                )
                .map_err(|error| error.to_string())?;
            catalog
                .upsert_object(source_metadata)
                .map_err(|error| error.to_string())?;
            catalog
                .upsert_thumbnail(&thumbnail_entry)
                .map_err(|error| error.to_string())?;
            let writes = self.thumbnail_cache_writes.fetch_add(1, Ordering::Relaxed);
            if writes == 0 || (writes + 1).is_multiple_of(THUMBNAIL_CACHE_MAINTENANCE_INTERVAL) {
                let _ = catalog.evict();
            }
            previous
                .map(|entry| entry.cache_file_path)
                .filter(|path| path != &cache_file_path)
        };

        if let Some(previous_thumbnail_path) = previous_thumbnail_path {
            let _ = std::fs::remove_file(previous_thumbnail_path);
        }

        Ok(())
    }

    fn should_encrypt_cache(&self, source_path: &Path, kind: VolumeKind) -> bool {
        match *self
            .cache_encryption_policy
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            CacheEncryptionPolicy::Never => false,
            CacheEncryptionPolicy::Always => true,
            CacheEncryptionPolicy::Auto => {
                kind == VolumeKind::Local && is_boot_volume_path(source_path)
            }
        }
    }
}

fn thumbnail_extension(format: &ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Png => "png",
        ImageFormat::WebP => "webp",
    }
}

fn thumbnail_session_cache_key(
    object: &ObjectRef,
    dimension: u32,
    source_metadata: &CachedObject,
) -> String {
    use sha2::{Digest, Sha256};

    let mut stamp = Sha256::new();
    stamp.update(source_metadata.size.unwrap_or_default().to_le_bytes());
    if let Some(mtime) = source_metadata.mtime {
        let duration = mtime
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        stamp.update(duration.as_secs().to_le_bytes());
        stamp.update(duration.subsec_nanos().to_le_bytes());
    }
    if let Some(etag) = &source_metadata.etag {
        stamp.update(etag.as_bytes());
    }
    let stamp = stamp.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "thumb:{}:{}:{}:{}",
        object.key.backend_id.0, object.key.stable_id.0, dimension, stamp
    )
}

fn persistent_thumbnail_path(
    base_dir: &Path,
    object: &ObjectRef,
    dimension: u32,
    format: &ImageFormat,
) -> PathBuf {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(object.key.backend_id.0.as_bytes());
    hasher.update([0]);
    hasher.update(object.key.stable_id.0.as_bytes());
    hasher.update([0]);
    hasher.update(dimension.to_le_bytes());
    let digest = hasher.finalize();
    let digest = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    base_dir.join(format!("{digest}.{}", thumbnail_extension(format)))
}

fn persistent_thumbnail_is_current(
    thumbnail_entry: &ThumbnailEntry,
    source_metadata: &CachedObject,
) -> bool {
    if thumbnail_entry.source_size != source_metadata.size {
        return false;
    }
    if thumbnail_entry.source_mtime != source_metadata.mtime {
        return false;
    }

    match (&thumbnail_entry.source_etag, &source_metadata.etag) {
        (Some(cached), Some(current)) => cached == current,
        (None, None) => true,
        _ => false,
    }
}

fn thumbnail_result_from_cached_bytes(
    path: &Path,
    bytes: Vec<u8>,
    format: Option<ImageFormat>,
) -> Option<ThumbnailResult> {
    if let Some(info) = probe_encoded_image_bytes(&bytes) {
        return Some(ThumbnailResult {
            data: bytes,
            format: format.unwrap_or(info.format),
            width: info.width,
            height: info.height,
            source: ThumbnailSource::Cached,
            duration_secs: None,
            page_count: None,
        });
    }

    let format = format.or_else(|| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .and_then(domain_thumbnail_format_from_extension)
    })?;
    let decoded = image::load_from_memory(&bytes).ok()?;

    Some(ThumbnailResult {
        data: bytes,
        format,
        width: decoded.width(),
        height: decoded.height(),
        source: ThumbnailSource::Cached,
        duration_secs: None,
        page_count: None,
    })
}

fn domain_thumbnail_format_from_extension(extension: &str) -> Option<ImageFormat> {
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    /// Guards the automatic metadata probe entry points behind the Cloud Files
    /// placeholder check: the real `extract_video_duration` and
    /// `extract_pdf_page_count` must route local files through
    /// `run_local_preview_probe_blocking` with the production classifier and
    /// openers, so a placeholder verdict keeps both local content openers from
    /// running, while an ordinary file still runs its opener and uses the
    /// result. The verdicts come from the production Cloud Files composition
    /// over synthetic enumeration data, so a broken classifier cannot hide
    /// behind a hardcoded stub; the support and opener overrides are consulted
    /// at the exact production call sites, so bypassing the classifier or an
    /// opener there fails this test.
    #[tokio::test]
    async fn cloud_placeholder_guard_skips_blocking_local_metadata_probes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Synthetic directory-enumeration attributes: a set
        // recall-on-data-access bit means the content is not fully local
        // (placeholder), while clean attributes with no placeholder state mean
        // an ordinary file.
        let placeholder_verdict = cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            None,
        );
        assert!(placeholder_verdict);
        let ordinary_verdict = cloud_placeholder_enumeration_hydration_risk_with_state(0, None);
        assert!(!ordinary_verdict);

        // Synthetic local files. The installed opener stand-ins answer instead
        // of the real content openers, so these paths are never opened; only
        // routing through `resolve_backend` matters.
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let object_for = |file_name: &str| {
            let path = temp.path().join(file_name);
            let resolved = runtime.resolve_backend(&path);
            assert!(matches!(resolved.kind, VolumeKind::Local));
            ObjectRef {
                key: ObjectKey {
                    backend_id: resolved.backend_id.clone(),
                    stable_id: StableId(format!("probe-{file_name}")),
                },
                parent_stable_id: None,
                display_path: path.to_str().unwrap().to_owned(),
                context: None,
                local_path_is_lossy: false,
            }
        };
        let video_object = object_for("online-only.mp4");
        let pdf_object = object_for("online-only.pdf");
        let cancel_token = CancellationToken::new();

        for (label, verdict, expect_probe) in [
            ("placeholder", placeholder_verdict, false),
            ("ordinary file", ordinary_verdict, true),
        ] {
            let video_started = Arc::new(AtomicBool::new(false));
            let pdf_started = Arc::new(AtomicBool::new(false));
            let _probe_overrides =
                install_test_local_media_probe_overrides(Arc::new(TestLocalMediaProbeOverrides {
                    paths: vec![
                        PathBuf::from(&video_object.display_path),
                        PathBuf::from(&pdf_object.display_path),
                    ],
                    placeholder_verdict: verdict,
                    video_started: Arc::clone(&video_started),
                    video_result: Some(42),
                    pdf_started: Arc::clone(&pdf_started),
                    pdf_result: Some(7),
                }));

            // The real entry points, with the production classifier and opener
            // call sites under test-only overrides.
            let video = runtime
                .extract_video_duration(&video_object, &cancel_token)
                .await;
            let pdf = runtime
                .extract_pdf_page_count(&pdf_object, &cancel_token)
                .await;

            if expect_probe {
                assert!(
                    video_started.load(Ordering::SeqCst),
                    "{label}: video probe must run for an ordinary file"
                );
                assert_eq!(video, Some(42), "{label}: video probe must use its result");
                assert!(
                    pdf_started.load(Ordering::SeqCst),
                    "{label}: PDF probe must run for an ordinary file"
                );
                assert_eq!(pdf, Some(7), "{label}: PDF probe must use its result");
            } else {
                assert!(video.is_none(), "{label}: video probe must be skipped");
                assert!(
                    !video_started.load(Ordering::SeqCst),
                    "{label}: video probe must not start for a placeholder"
                );
                assert!(pdf.is_none(), "{label}: PDF probe must be skipped");
                assert!(
                    !pdf_started.load(Ordering::SeqCst),
                    "{label}: PDF probe must not start for a placeholder"
                );
            }
        }
    }

    #[tokio::test]
    async fn local_preview_classifier_runs_on_blocking_pool() {
        let runtime_thread = std::thread::current().id();
        let (tx, rx) = std::sync::mpsc::channel();
        let path = PathBuf::from("unused-placeholder-test-path");
        let result = run_local_preview_probe_blocking(
            path,
            move |_| {
                tx.send(std::thread::current().id()).unwrap();
                true
            },
            || panic!("recognized placeholders must not start probes"),
        )
        .await
        .expect("blocking classifier task");
        assert!(result.is_none());
        assert_ne!(rx.recv().unwrap(), runtime_thread);
    }

    #[cfg(not(target_os = "macos"))]
    #[derive(Default)]
    struct PdfReadProbe {
        stat_calls: std::sync::atomic::AtomicUsize,
        stat_sizes: Mutex<Vec<Option<u64>>>,
        full_reads: std::sync::atomic::AtomicUsize,
        reads: Mutex<Vec<Option<ByteRange>>>,
    }

    #[cfg(not(target_os = "macos"))]
    struct PdfProbeAdapter {
        inner: Arc<LocalFsAdapter>,
        probe: Arc<PdfReadProbe>,
    }

    #[cfg(not(target_os = "macos"))]
    #[async_trait::async_trait]
    impl BackendAdapter for PdfProbeAdapter {
        async fn connect(
            &self,
        ) -> Result<iris_core_domain::types::session::BackendSession, BackendError> {
            self.inner.connect().await
        }

        async fn list_names(
            &self,
            dir: &ObjectRef,
            cursor: Option<iris_core_domain::types::list::ListCursor>,
        ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
            self.inner.list_names(dir, cursor).await
        }

        async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            self.probe
                .stat_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let metadata = self.inner.stat(object).await?;
            self.probe.stat_sizes.lock().unwrap().push(metadata.size);
            Ok(metadata)
        }

        async fn read(
            &self,
            object: &ObjectRef,
            range: Option<ByteRange>,
        ) -> Result<iris_core_domain::types::read_handle::ReadHandle, BackendError> {
            if range.is_none() {
                self.probe
                    .full_reads
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.probe.reads.lock().unwrap().push(range.clone());
            self.inner.read(object, range).await
        }

        async fn write_object(
            &self,
            dst: &ObjectRef,
            data: Vec<u8>,
            on_conflict: ConflictResolution,
        ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
            self.inner.write_object(dst, data, on_conflict).await
        }

        async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
            self.inner.mkdir(parent, name).await
        }

        async fn copy(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: CopyOptions,
        ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
            self.inner.copy(src, dst, options).await
        }

        async fn move_object(
            &self,
            src: &ObjectRef,
            dst: &ObjectRef,
            options: MoveOptions,
        ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
            self.inner.move_object(src, dst, options).await
        }

        async fn delete(
            &self,
            object: &ObjectRef,
            mode: DeleteMode,
        ) -> Result<iris_core_domain::types::operation::OperationTicket, BackendError> {
            self.inner.delete(object, mode).await
        }

        async fn get_metadata(
            &self,
            object: &ObjectRef,
            level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            self.inner.get_metadata(object, level).await
        }

        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            self.inner.get_stable_id(object).await
        }

        fn capabilities(&self) -> iris_core_domain::types::capability::CapabilitySet {
            self.inner.capabilities()
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn valid_pdf_with_large_stream() -> Vec<u8> {
        use std::io::Write;

        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Resources << >> >>",
        ]
        .iter()
        .enumerate()
        {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
        }
        offsets.push(pdf.len());
        let padding = 2 * 1024 * 1024;
        writeln!(pdf, "4 0 obj\n<< /Length {padding} >>\nstream").unwrap();
        pdf.resize(pdf.len() + padding, b' ');
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            writeln!(pdf, "{offset:010} 00000 n ").unwrap();
        }
        writeln!(
            pdf,
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
        )
        .unwrap();
        pdf
    }

    fn test_cached_object(size: Option<u64>, mtime: Option<SystemTime>) -> CachedObject {
        CachedObject {
            backend_id: "local".to_string(),
            stable_id: "inode-1".to_string(),
            display_path: "/tmp/photo.jpg".to_string(),
            size,
            mtime,
            content_type: Some("image/jpeg".to_string()),
            etag: Some("etag-1".to_string()),
            cached_level: MetadataLevel::L1,
            last_accessed: SystemTime::now(),
        }
    }

    fn test_thumbnail_entry(
        source_size: Option<u64>,
        source_mtime: Option<SystemTime>,
    ) -> ThumbnailEntry {
        ThumbnailEntry {
            backend_id: "local".to_string(),
            stable_id: "inode-1".to_string(),
            dimension: 256,
            format: ImageFormat::Jpeg,
            cache_file_path: PathBuf::from("/tmp/thumb.jpg"),
            byte_size: 1024,
            generated_at: SystemTime::now(),
            source_size,
            source_mtime,
            source_etag: Some("etag-1".to_string()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn stale_catalog_pdf_thumbnail_refreshes_size_and_uses_bounded_ranges() {
        use iris_thumb_preview::pipeline::SourceSize;
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("remote");
        std::fs::create_dir_all(&root).unwrap();
        let pdf_path = root.join("sample.pdf");
        let pdf = valid_pdf_with_large_stream();
        std::fs::write(&pdf_path, &pdf).unwrap();
        let page_count = if let Some(required) = std::env::var_os("IRIS_PDFIUM_REQUIRE_LIBRARY")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            // Page counting initializes the fallible PDFium binding. Only then can the
            // read-only accessor report which library the fresh process actually loaded.
            let page_count = iris_thumb_preview::pdf::pdf_page_count(&pdf_path);
            let loaded = iris_thumb_preview::pdf::loaded_pdfium_library()
                .unwrap_or_else(|| panic!("required PDFium library {required:?} was not bound"));
            let loaded_canonical = std::fs::canonicalize(loaded).unwrap_or_else(|error| {
                panic!("cannot canonicalize bound PDFium library {loaded:?}: {error}")
            });
            let required_canonical = std::fs::canonicalize(&required).unwrap_or_else(|error| {
                panic!("cannot canonicalize required PDFium library {required:?}: {error}")
            });
            assert_eq!(
                loaded_canonical, required_canonical,
                "bound PDFium library is not the required library",
            );
            page_count
        } else {
            if !iris_thumb_preview::pdf::pdf_renderer_available() {
                eprintln!("skipping ranged PDF thumbnail regression: PDFium is unavailable");
                return;
            }
            iris_thumb_preview::pdf::pdf_page_count(&pdf_path)
        };
        assert_eq!(
            page_count,
            Some(1),
            "available PDF renderer failed to parse the synthetic PDF",
        );

        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let backend_id = BackendId("pdf-range-probe".into());
        let probe = Arc::new(PdfReadProbe::default());
        let adapter = Arc::new(PdfProbeAdapter {
            inner: Arc::new(LocalFsAdapter::new(root.clone(), backend_id.clone())),
            probe: probe.clone(),
        });
        runtime
            .registry
            .lock()
            .unwrap()
            .register(backend_id.clone(), adapter);
        runtime
            .registered_backends
            .lock()
            .unwrap()
            .push(RegisteredBackend {
                oauth_client: None,
                oauth_token_revoker: None,
                backend_id: backend_id.clone(),
                root_path: root.clone(),
                kind: VolumeKind::OtherNetwork,
                display_name: "synthetic PDF backend".into(),
                root_stable_id: StableId("root".into()),
            });
        let object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("sample".into()),
            },
            parent_stable_id: Some(StableId("root".into())),
            display_path: pdf_path.to_string_lossy().into_owned(),
            context: None,
            local_path_is_lossy: false,
        };
        let stale_metadata = CachedObject {
            backend_id: backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            display_path: object.display_path.clone(),
            size: Some(4),
            mtime: Some(SystemTime::UNIX_EPOCH),
            content_type: Some("application/pdf".into()),
            etag: None,
            cached_level: MetadataLevel::L1,
            last_accessed: SystemTime::now(),
        };
        runtime
            .catalog
            .lock()
            .unwrap()
            .upsert_object(&stale_metadata)
            .unwrap();

        let resolved = runtime.resolve_backend(Path::new(&object.display_path));
        let (cached, source_size) = runtime
            .load_source_metadata(&object, &resolved, Some("application/pdf"))
            .await
            .unwrap();
        assert_eq!(source_size, SourceSize::Cached);
        assert_eq!(
            cached.size,
            Some(4),
            "the catalog size is intentionally stale"
        );
        let thumbnail = runtime
            .generate_thumbnail(
                &object,
                &ThumbnailHint {
                    max_dimension: 64,
                    preferred_formats: vec![ImageFormat::Jpeg],
                },
                Some("application/pdf"),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (64, 32));
        assert_eq!(thumbnail.page_count, Some(1));
        assert_eq!(probe.stat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            probe.stat_sizes.lock().unwrap().as_slice(),
            &[Some(pdf.len() as u64)]
        );
        assert_eq!(probe.full_reads.load(Ordering::SeqCst), 0);

        let reads = probe.reads.lock().unwrap();
        assert!(!reads.is_empty());
        assert!(reads.iter().all(|range| range
            .as_ref()
            .is_some_and(|range| range.length.is_some_and(|length| length <= 256 * 1024))));
        let read_bytes = reads
            .iter()
            .filter_map(|range| range.as_ref()?.length)
            .sum::<u64>();
        assert!(read_bytes < pdf.len() as u64);
    }

    #[tokio::test]
    async fn remote_source_marks_catalog_sizes_as_cached_even_when_missing() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let path = temp.path().join("sample.pdf");
        let bytes = b"%PDF-new";
        std::fs::write(&path, bytes).unwrap();
        let backend_id = BackendId("pdf-metadata-test".into());
        let object = ObjectRef {
            key: ObjectKey {
                backend_id: backend_id.clone(),
                stable_id: StableId("sample".into()),
            },
            parent_stable_id: None,
            display_path: path.to_str().unwrap().into(),
            context: None,
            local_path_is_lossy: false,
        };
        // Exercise the remote metadata path with a local adapter, without a server.
        let resolved = ResolvedBackend {
            adapter: runtime.ensure_local_adapter(&backend_id, temp.path()),
            backend_id,
            root_path: temp.path().to_path_buf(),
            kind: VolumeKind::OtherNetwork,
            root_stable_id: StableId("root".into()),
        };
        let (mut snapshot, size) = runtime
            .load_source_metadata(&object, &resolved, Some("application/pdf"))
            .await
            .unwrap();
        assert_eq!(size, SourceSize::Current(Some(bytes.len() as u64)));

        for cached_size in [Some(4), Some(16), None] {
            snapshot.size = cached_size;
            runtime
                .catalog
                .lock()
                .unwrap()
                .upsert_object(&snapshot)
                .unwrap();
            let (cached, size) = runtime
                .load_source_metadata(&object, &resolved, Some("application/pdf"))
                .await
                .unwrap();
            assert_eq!(size, SourceSize::Cached);
            assert_eq!(cached.size, cached_size);
            let result = iris_thumb_preview::pipeline::ThumbnailPipeline::generate(
                resolved.adapter.clone(),
                &object,
                size,
                Default::default(),
                &ThumbnailHint {
                    max_dimension: 32,
                    preferred_formats: vec![ImageFormat::Jpeg],
                },
                Some("application/pdf"),
                &CancellationToken::new(),
            )
            .await;
            assert!(result.is_err(), "the synthetic PDF is deliberately invalid");
        }
    }

    #[tokio::test]
    async fn missing_session_cache_never_falls_back_to_plaintext() {
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        Arc::get_mut(&mut runtime).unwrap().session_cache.take();
        let dir = runtime.cache_dir("thumbnail-cache").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let path = temp.path().join("sample.png");
        image::RgbImage::new(32, 32).save(&path).unwrap();
        let mut object = runtime.object_ref_for_drop_path(&path).unwrap();
        object.display_path = path.to_str().unwrap().into();
        let hint = ThumbnailHint {
            max_dimension: 16,
            preferred_formats: vec![ImageFormat::Jpeg],
        };

        for (policy, persist) in [
            (CacheEncryptionPolicy::Always, false),
            (CacheEncryptionPolicy::Never, true),
        ] {
            runtime.set_cache_encryption_policy(policy);
            let thumbnail = runtime
                .generate_thumbnail(&object, &hint, Some("image/png"), &CancellationToken::new())
                .await
                .unwrap();
            assert!(!thumbnail.data.is_empty());
            let key = &object.key;
            let entry = runtime
                .catalog
                .lock()
                .unwrap()
                .get_thumbnail(&key.backend_id.0, &key.stable_id.0, hint.max_dimension)
                .unwrap();
            assert_eq!(entry.is_some(), persist);
            let file = dir.read_dir().unwrap().next().transpose().unwrap();
            assert_eq!(file.map(|f| f.path()), entry.map(|e| e.cache_file_path));
        }
    }

    #[test]
    fn persistent_thumbnail_is_current_requires_matching_source_snapshot() {
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let current = test_cached_object(Some(4_096), Some(mtime));
        let entry = test_thumbnail_entry(Some(4_096), Some(mtime));

        assert!(persistent_thumbnail_is_current(&entry, &current));
    }

    #[test]
    fn persistent_thumbnail_is_current_rejects_stale_thumbnail_after_metadata_update() {
        let old_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let new_mtime = old_mtime + Duration::from_secs(60);
        let current = test_cached_object(Some(8_192), Some(new_mtime));
        let stale_entry = test_thumbnail_entry(Some(4_096), Some(old_mtime));

        assert!(!persistent_thumbnail_is_current(&stale_entry, &current));
    }

    #[test]
    fn encrypted_session_key_tracks_source_changes() {
        let object = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("local".to_string()),
                stable_id: StableId("inode-1".to_string()),
            },
            parent_stable_id: None,
            display_path: "/tmp/photo.jpg".to_string(),
        };
        let first_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let second_mtime = first_mtime + Duration::from_secs(1);

        let original = thumbnail_session_cache_key(
            &object,
            256,
            &test_cached_object(Some(10), Some(first_mtime)),
        );
        assert_eq!(
            original,
            thumbnail_session_cache_key(
                &object,
                256,
                &test_cached_object(Some(10), Some(first_mtime))
            )
        );
        assert_ne!(
            original,
            thumbnail_session_cache_key(
                &object,
                256,
                &test_cached_object(Some(11), Some(first_mtime))
            )
        );
        assert_ne!(
            original,
            thumbnail_session_cache_key(
                &object,
                256,
                &test_cached_object(Some(10), Some(second_mtime))
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn cloud_placeholder_guard_blocks_thumbnail_for_synthetic_target_signal() {
        use std::os::windows::fs::symlink_file;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("placeholder.jpg");
        std::fs::write(&target, b"no content open in this test").unwrap();
        let link = directory.path().join("alias.jpg");
        if let Err(error) = symlink_file(Path::new("placeholder.jpg"), &link) {
            if error.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("skipping symbolic-link path check: {error}");
                return;
            }
            panic!("could not create test symbolic link: {error}");
        }

        let is_placeholder = |path: &Path| {
            source_is_cloud_placeholder_with(
                path,
                |candidate| {
                    if candidate == link {
                        Some((
                            windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
                            IO_REPARSE_TAG_SYMLINK,
                        ))
                    } else if candidate == target {
                        Some((FILE_ATTRIBUTE_RECALL_ON_OPEN, 0))
                    } else {
                        None
                    }
                },
                |candidate: &Path| std::fs::read_link(candidate),
                |_| false,
            )
        };

        let target_signal_detected = is_placeholder(&link);
        assert!(
            target_signal_detected,
            "target enumeration reports recall-on-open"
        );
        assert!(
            !local_source_may_be_opened(&link, |_| target_signal_detected),
            "the thumbnail source guard must reject the synthetic placeholder"
        );
    }

    #[cfg(windows)]
    #[test]
    fn cloud_placeholder_guard_checks_symbolic_link_target() {
        use std::os::windows::fs::symlink_file;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("photo.jpg");
        std::fs::write(&target, b"thumbnail source").unwrap();
        let link = directory.path().join("alias.jpg");
        if let Err(error) = symlink_file(Path::new("photo.jpg"), &link) {
            if error.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("skipping symbolic-link path check: {error}");
                return;
            }
            panic!("could not create test symbolic link: {error}");
        }

        assert!(!source_is_cloud_placeholder(&link));
    }

    #[cfg(windows)]
    #[test]
    fn extended_find_path_handles_drive_unc_and_dot_segments() {
        assert_eq!(
            extended_find_path(Path::new(r"C:\Users\..\photo.jpg")),
            std::ffi::OsString::from(r"\\?\C:\photo.jpg"),
        );
        assert_eq!(
            extended_find_path(Path::new(r"\\server\share\folder\photo.jpg")),
            std::ffi::OsString::from(r"\\?\UNC\server\share\folder\photo.jpg"),
        );
        assert_eq!(
            extended_find_path(Path::new(r"\\?\C:\Users\..\photo.jpg")),
            std::ffi::OsString::from(r"\\?\C:\photo.jpg"),
        );
    }

    #[test]
    fn thumbnail_cloud_placeholder_hydration_risk_classification() {
        assert!(!cloud_placeholder_stat_hydration_risk(0));
        assert!(cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        // The same bit is FILE_ATTRIBUTE_EA in stat metadata, not recall-on-open.
        assert!(!cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_OPEN
        ));
        assert!(cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_stat_hydration_risk(
            FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_stat_hydration_risk(
            0x0000_0001 | 0x0000_0020
        ));

        // In enumeration data, recall-on-open is meaningful and should prevent
        // a thumbnail read even when recall-on-data-access is absent.
        assert!(cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_OPEN
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk(
            FILE_ATTRIBUTE_PINNED
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk(
            0x0000_0001 | 0x0000_0020
        ));
    }

    #[test]
    fn thumbnail_cloud_placeholder_state_hydration_risk_mapping() {
        // Only the partial-content flags add risk.
        assert!(!cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_NO_STATES
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIAL
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK
        ));
        assert!(cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_PARTIAL | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK
        ));
        // INVALID has every bit set (including the partial-content bits) yet
        // must never add risk on its own.
        assert!(!cloud_placeholder_state_hydration_risk(
            CF_PLACEHOLDER_STATE_INVALID
        ));
        // Other state flags alone add no risk.
        assert!(!cloud_placeholder_state_hydration_risk(1)); // PLACEHOLDER
        assert!(!cloud_placeholder_state_hydration_risk(2)); // SYNC_ROOT
        assert!(!cloud_placeholder_state_hydration_risk(4)); // ESSENTIAL_PROP_PRESENT
        assert!(!cloud_placeholder_state_hydration_risk(8)); // IN_SYNC
        assert!(!cloud_placeholder_state_hydration_risk(8 | 1));
    }

    #[test]
    fn thumbnail_cloud_placeholder_enumeration_state_composition() {
        // Partial states classify as hydration risk even with clean recall bits.
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_PARTIAL),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK),
        ));
        // NO_STATES preserves the recall-bit outcome both ways.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
            Some(CF_PLACEHOLDER_STATE_NO_STATES),
        ));
        // INVALID never relaxes a recall-bit risk classification.
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            Some(CF_PLACEHOLDER_STATE_INVALID),
        ));
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0,
            Some(CF_PLACEHOLDER_STATE_INVALID),
        ));
        // An unavailable CldApi leaves existing behavior unchanged.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0, None,
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            None,
        ));
    }

    #[test]
    fn cldapi_system_path_construction_never_falls_back_to_basename() {
        // Linux-testable half of the hardened CldApi resolution: the loader
        // only ever receives an absolute System32 path, and any failure maps
        // to `None` so the classifier keeps recall-bit behavior. The
        // `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` half runs only
        // on Windows and is provable only there (presence/absence of the
        // system API and its export).
        assert!(cldapi_system_dll_path_from_system_dir(&[]).is_none());
        assert!(cldapi_system_dll_path_from_system_dir(&[0]).is_none());

        let system: Vec<u16> = "C:\\Windows\\System32".encode_utf16().collect();
        let path = cldapi_system_dll_path_from_system_dir(&system).expect("system path joins");
        assert_eq!(path.last(), Some(&0));
        let without_nul = &path[..path.len() - 1];
        let tail: Vec<u16> = "cldapi.dll".encode_utf16().collect();
        assert!(without_nul.starts_with(&system));
        assert_eq!(without_nul[system.len()], b'\\' as u16);
        assert!(without_nul.ends_with(&tail));
        assert!(without_nul.len() > tail.len());

        let mut trailing = system.clone();
        trailing.push(b'\\' as u16);
        let joined = cldapi_system_dll_path_from_system_dir(&trailing).expect("trailing sep joins");
        let joined = &joined[..joined.len() - 1];
        assert!(joined.ends_with(&tail));
        assert!(!joined
            .windows(2)
            .any(|pair| pair == [b'\\' as u16, b'\\' as u16]));

        // Resolution failure preserves the recall-bit outcome exactly.
        assert!(!cloud_placeholder_enumeration_hydration_risk_with_state(
            0, None
        ));
        assert!(cloud_placeholder_enumeration_hydration_risk_with_state(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            None,
        ));
    }

    /// Shared-cache blocking offload: the Linux lookup/publish wrappers keep
    /// synchronous cache I/O off async workers without changing cache
    /// contents or miss semantics.
    ///
    /// Seam: production `load/store_shared_thumbnail_blocking` delegate to
    /// `load/store_shared_thumbnail_blocking_with`, the single
    /// `spawn_blocking` site per direction. This test calls that same
    /// `_with` path with gate-blocking probe operations (explicit-base `_in`
    /// cache calls for fidelity, synthetic sentinels for the burst), so
    /// replacing either `spawn_blocking` with an inline call blocks the
    /// `current_thread` async worker and fails fast via the bounded waits.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "current_thread")]
    async fn shared_thumbnail_blocking_wrappers_preserve_contents_and_leave_async_workers() {
        use crate::runtime::shared_thumbnail_cache::store_generated_in;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Condvar, Mutex};

        const GATE_WAIT: Duration = Duration::from_secs(5);
        const BOUND: Duration = Duration::from_secs(15);
        const LOAD_BURST: usize = 4;
        const STORE_BURST: usize = 4;

        let hint = ThumbnailHint {
            max_dimension: 128,
            preferred_formats: vec![ImageFormat::Png],
        };

        // Missing source: the production lookup wrapper preserves the sync
        // miss (falls through to generation) and the production publish
        // wrapper is a side-effect-free no-op; neither touches the cache.
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("definitely-missing-source.png");
        assert!(AppRuntime::load_shared_thumbnail_blocking(&missing, &hint)
            .await
            .is_none());
        let missing_generated = ThumbnailResult {
            data: vec![7u8; 16],
            format: ImageFormat::Jpeg,
            width: 64,
            height: 48,
            source: ThumbnailSource::FullDecode,
            duration_secs: None,
            page_count: None,
        };
        let missing_metadata = std::fs::metadata(&missing);
        assert!(missing_metadata.is_err());
        AppRuntime::store_shared_thumbnail_blocking(
            &missing,
            hint.max_dimension,
            &missing_generated,
            SystemTime::now(),
            16,
        )
        .await;

        // Real fixture through the explicit-base seam (no env mutation): a
        // 320x240 source with a JPEG rendition stored for class `normal`.
        let source = temp.path().join("photo.png");
        let rgba = image::RgbaImage::from_pixel(320, 240, image::Rgba([10, 120, 200, 255]));
        rgba.save(&source).unwrap();
        let base = temp.path().join("cache");
        let metadata = std::fs::metadata(&source).unwrap();
        let (mtime, size) = (metadata.modified().unwrap(), metadata.len());
        let mut data = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 70)
            .encode_image(&rgba)
            .unwrap();
        let generated = ThumbnailResult {
            data,
            format: ImageFormat::Jpeg,
            width: 320,
            height: 240,
            source: ThumbnailSource::FullDecode,
            duration_secs: None,
            page_count: None,
        };

        // Store fidelity through the production offload path: the same
        // `_with` function production publishes through, with the real
        // explicit-base publish as the operation.
        let stored = {
            let (base, source, generated) = (base.clone(), source.clone(), generated.clone());
            AppRuntime::store_shared_thumbnail_blocking_with(move || {
                store_generated_in(&base, &source, hint.max_dimension, &generated, mtime, size)
            })
            .await
        };
        assert_eq!(
            stored,
            Some(true),
            "wrapper offload must publish the fitted entry"
        );

        // Load fidelity through the production offload path: the same
        // `_with` function production lookups through, with the real
        // explicit-base lookup+decode as the operation. It must run on a
        // blocking-pool thread and match the inline decode field-for-field.
        let async_thread = std::thread::current().id();
        let loaded = {
            let (base, source) = (base.clone(), source.clone());
            let max_dimension = hint.max_dimension;
            AppRuntime::load_shared_thumbnail_blocking_with(move || {
                assert_ne!(
                    std::thread::current().id(),
                    async_thread,
                    "cache I/O must run on a blocking-pool thread, not the async worker"
                );
                AppRuntime::load_shared_thumbnail_in(&base, &source, max_dimension)
            })
            .await
        };
        let loaded = loaded.expect("stored rendition loads back through the wrapper");
        let inline = AppRuntime::load_shared_thumbnail_in(&base, &source, hint.max_dimension)
            .expect("stored rendition loads back inline");
        assert_eq!(
            loaded.data, inline.data,
            "wrapper load matches inline bytes"
        );
        assert_eq!(loaded.format, inline.format);
        assert_eq!((loaded.width, loaded.height), (inline.width, inline.height));
        assert_eq!(loaded.source, inline.source);

        // Deterministic burst through the SAME `_with` offload production
        // calls: gated probe operations block inside the blocking pool while
        // an unrelated async probe must still complete. No sleeps, no
        // `select!` race: the probe runs strictly before the gate opens, and
        // every wait is bounded so an inline-call mutation fails fast instead
        // of hanging CI.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new(AtomicUsize::new(0));
        let op_threads = Arc::new(Mutex::new(Vec::new()));
        let total = LOAD_BURST + STORE_BURST;
        let mut load_handles = Vec::new();
        let mut store_handles = Vec::new();
        for _ in 0..LOAD_BURST {
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            let op_threads = Arc::clone(&op_threads);
            let sentinel = generated.clone();
            load_handles.push(tokio::spawn(async move {
                AppRuntime::load_shared_thumbnail_blocking_with(move || {
                    op_threads.lock().unwrap().push(std::thread::current().id());
                    entered.fetch_add(1, Ordering::SeqCst);
                    let (lock, cvar) = &*gate;
                    let (guard, timed_out) = cvar
                        .wait_timeout_while(lock.lock().unwrap(), GATE_WAIT, |open| !*open)
                        .unwrap();
                    if !*guard || timed_out.timed_out() {
                        return None;
                    }
                    Some(sentinel)
                })
                .await
            }));
        }
        for _ in 0..STORE_BURST {
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            let op_threads = Arc::clone(&op_threads);
            store_handles.push(tokio::spawn(async move {
                AppRuntime::store_shared_thumbnail_blocking_with(move || {
                    op_threads.lock().unwrap().push(std::thread::current().id());
                    entered.fetch_add(1, Ordering::SeqCst);
                    let (lock, cvar) = &*gate;
                    let (guard, timed_out) = cvar
                        .wait_timeout_while(lock.lock().unwrap(), GATE_WAIT, |open| !*open)
                        .unwrap();
                    *guard && !timed_out.timed_out()
                })
                .await
            }));
        }

        // All burst operations must reach the gate while the async worker
        // stays free to observe them; the bound only fails a stuck pool.
        tokio::time::timeout(BOUND, async {
            while entered.load(Ordering::SeqCst) < total {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("burst operations must reach the blocking-pool gate");
        assert_eq!(
            op_threads.lock().unwrap().len(),
            total,
            "every burst operation must be parked in the blocking pool"
        );

        // The async worker is free: this probe completes while the entire
        // burst is still gated. An inline-call mutation parks the single
        // `current_thread` worker inside the first operation instead, so the
        // gate never opens and the bounded operation waits fail the test.
        let probe_result = tokio::time::timeout(BOUND, async {
            tokio::task::yield_now().await;
            42u32
        })
        .await
        .expect("async workers must stay free while the burst is gated");
        assert_eq!(probe_result, 42);

        // Release the burst and verify results plus offload threads.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let mut seen_loads = 0usize;
        for handle in load_handles {
            let loaded = tokio::time::timeout(BOUND, handle)
                .await
                .expect("burst load joins")
                .expect("burst task joins")
                .expect("gated load must return the sentinel");
            assert_eq!(
                loaded.data, generated.data,
                "burst load result must survive the offload"
            );
            seen_loads += 1;
        }
        let mut seen_stores = 0usize;
        for handle in store_handles {
            let stored = tokio::time::timeout(BOUND, handle)
                .await
                .expect("burst store joins")
                .expect("burst task joins");
            assert_eq!(stored, Some(true), "gated store must report release");
            seen_stores += 1;
        }
        assert_eq!(seen_loads, LOAD_BURST);
        assert_eq!(seen_stores, STORE_BURST);
        let threads = op_threads.lock().unwrap();
        assert_eq!(threads.len(), total);
        assert!(
            threads.iter().all(|thread| *thread != async_thread),
            "burst cache work must run on blocking-pool threads, not the async worker"
        );
    }
}
