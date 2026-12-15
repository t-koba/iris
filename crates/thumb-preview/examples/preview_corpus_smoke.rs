//! Correctness smoke plus bounded fixture-backed JPEG/CR3/video/PDF diagnostics.

use iris_core_domain::types::thumbnail::{
    ImageFormat, ThumbnailHint, ThumbnailResult, ThumbnailSource,
};
use iris_thumb_preview::{encoded, image_generic, pdf, raw, video};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs::{self, File},
    io::Read,
    path::Path,
    process::Command,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_DIMENSION: u32 = 256;
const HASH_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct LatencyConfig {
    warmups: usize,
    samples: usize,
}

fn latency_config() -> Result<LatencyConfig, Box<dyn Error>> {
    let warmups = std::env::var("IRIS_PREVIEW_LATENCY_WARMUPS")?.parse()?;
    let samples = std::env::var("IRIS_PREVIEW_LATENCY_SAMPLES")?.parse()?;
    if samples == 0 {
        return Err("IRIS_PREVIEW_LATENCY_SAMPLES must be greater than zero".into());
    }
    Ok(LatencyConfig { warmups, samples })
}

fn check(
    name: &str,
    result: Option<ThumbnailResult>,
    start: Instant,
    require_nonuniform_pixels: bool,
    announce: bool,
) -> Result<ThumbnailResult, Box<dyn Error>> {
    let thumb = result.ok_or_else(|| format!("{name}: preview extraction failed"))?;
    if thumb.format != ImageFormat::Jpeg {
        return Err(format!("{name}: output format is not JPEG").into());
    }
    let decoded = image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)
        .map_err(|err| format!("{name}: invalid JPEG: {err}"))?;
    if (decoded.width(), decoded.height()) != (thumb.width, thumb.height) {
        return Err(format!("{name}: decoded dimensions do not match header").into());
    }
    if thumb.width == 0 || thumb.height == 0 {
        return Err(format!("{name}: empty output").into());
    }
    if thumb.width > MAX_DIMENSION || thumb.height > MAX_DIMENSION {
        return Err(format!("{name}: output exceeds blur bound").into());
    }
    // Reject blank output as well as header-only or dimension-only successes.
    if require_nonuniform_pixels {
        let pixels = decoded.to_rgb8();
        let first = pixels.get_pixel(0, 0);
        if !pixels.pixels().any(|pixel| pixel != first) {
            return Err(format!("{name}: blank output").into());
        }
    }
    if let Some(diagnostic) = check_diagnostic(name, &thumb, start, announce) {
        println!("{diagnostic}");
    }
    Ok(thumb)
}

/// The single-run diagnostic `check` may announce, or `None` when the caller
/// owns stdout (the paired sampler's line protocol starts with this
/// fixture's correctness record, so any diagnostic line would desync it).
fn check_diagnostic(
    name: &str,
    thumb: &ThumbnailResult,
    start: Instant,
    announce: bool,
) -> Option<String> {
    announce.then(|| {
        format!(
            "{name}: {}x{}, {} bytes, {:?}, single-run correctness diagnostic {:?}",
            thumb.width,
            thumb.height,
            thumb.data.len(),
            thumb.source,
            start.elapsed()
        )
    })
}

fn compiled_build_settings() -> Result<(&'static str, Option<&'static str>), Box<dyn Error>> {
    let profile = option_env!("IRIS_BUILD_PROFILE")
        .filter(|value| !value.is_empty())
        .ok_or("IRIS_BUILD_PROFILE was not compiled into the smoke")?;
    let opt_level = option_env!("IRIS_BUILD_OPT_LEVEL")
        .filter(|value| !value.is_empty())
        .ok_or("IRIS_BUILD_OPT_LEVEL was not compiled into the smoke")?;
    Ok((profile, (profile == "release").then_some(opt_level)))
}

fn digest_hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn verify_pinned_fixture(dir: &Path, filename: &str) -> Result<(String, u64), Box<dyn Error>> {
    let manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/preview-corpus/fixtures.json");
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest_path)?)?;
    let entry = manifest["files"]
        .as_array()
        .and_then(|files| {
            files
                .iter()
                .find(|entry| entry["filename"].as_str() == Some(filename))
        })
        .ok_or("fixture is absent from the pinned manifest")?;
    let expected_size = entry["size"]
        .as_u64()
        .ok_or("fixture manifest has no valid size")?;
    let expected_digest = entry["sha256"]
        .as_str()
        .ok_or("fixture manifest has no SHA-256")?;

    let path = dir.join(filename);
    let actual_size = fs::metadata(&path)?.len();
    if actual_size != expected_size {
        return Err(format!(
            "{filename}: size {actual_size} does not match pinned size {expected_size}"
        )
        .into());
    }

    // Stream in a fixed-size buffer so verifying the 29 MiB CR3 does not add a
    // second whole-file allocation to the preview measurement process.
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; HASH_BUFFER_BYTES];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or("fixture byte count overflow")?;
        if total > expected_size {
            return Err(format!("{filename}: input grew beyond its pinned size").into());
        }
        hasher.update(&buffer[..count]);
    }
    if total != expected_size {
        return Err(format!("{filename}: input ended before its pinned size").into());
    }
    let actual_digest = digest_hex(&hasher.finalize());
    if actual_digest != expected_digest {
        return Err(format!("{filename}: SHA-256 does not match the pinned manifest").into());
    }
    Ok((actual_digest, actual_size))
}

#[cfg(target_os = "linux")]
fn cpu_model() -> Option<String> {
    let contents = fs::read_to_string("/proc/cpuinfo").ok()?;
    contents.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        matches!(key.trim(), "model name" | "Hardware").then(|| value.trim().to_owned())
    })
}

#[cfg(target_os = "macos")]
fn cpu_model() -> Option<String> {
    for key in ["machdep.cpu.brand_string", "hw.model"] {
        let Ok(output) = Command::new("sysctl").args(["-n", key]).output() else {
            continue;
        };
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn cpu_model() -> Option<String> {
    std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn cpu_model() -> Option<String> {
    None
}

#[cfg(feature = "video")]
fn ffmpeg_runtime() -> serde_json::Value {
    serde_json::json!({
        "codec_version": ffmpeg_next::codec::version(),
        "format_version": ffmpeg_next::format::version(),
        "util_version": ffmpeg_next::util::version(),
        "configuration": ffmpeg_next::codec::configuration(),
        "license": ffmpeg_next::codec::license(),
    })
}

#[cfg(not(feature = "video"))]
fn ffmpeg_runtime() -> serde_json::Value {
    serde_json::Value::Null
}

fn runtime_identity() -> Result<serde_json::Value, Box<dyn Error>> {
    let rustc = Command::new("rustc")
        .arg("--version")
        .arg("--verbose")
        .output()?;
    if !rustc.status.success() {
        return Err("rustc --version --verbose did not succeed".into());
    }
    let rustc = String::from_utf8(rustc.stdout)?.trim().to_owned();
    let lockfile = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    let lockfile_digest = digest_hex(&Sha256::digest(fs::read(lockfile)?));
    let (build_profile, release_opt_level) = compiled_build_settings()?;
    Ok(serde_json::json!({
        "identity_schema": "iris.preview_identity.v2",
        "source_revision": std::env::var("GITHUB_SHA").ok(),
        "workflow_run_id": std::env::var("GITHUB_RUN_ID").ok(),
        "crate": env!("CARGO_PKG_NAME"),
        "crate_version": env!("CARGO_PKG_VERSION"),
        "cargo_lock_sha256": lockfile_digest,
        "rustc": rustc,
        "target_os": std::env::consts::OS,
        "target_arch": std::env::consts::ARCH,
        "runner_name": std::env::var("RUNNER_NAME").ok(),
        "runner_os": std::env::var("RUNNER_OS").ok(),
        "runner_arch": std::env::var("RUNNER_ARCH").ok(),
        "runner_image_os": std::env::var("ImageOS").ok(),
        "runner_image_version": std::env::var("ImageVersion").ok(),
        "cpu_model": cpu_model(),
        "available_parallelism": std::thread::available_parallelism().ok().map(|n| n.get()),
        "build_profile": build_profile,
        "release_opt_level": release_opt_level,
        "features": {
            "video": cfg!(feature = "video"),
            "pdf": cfg!(feature = "pdf"),
            "raw_full": cfg!(feature = "raw-full"),
        },
        "ffmpeg_runtime": ffmpeg_runtime(),
        "jpeg_cr3_runtime": "Iris Rust preview code; dependency versions are bound by cargo_lock_sha256; FFmpeg and PDFium are not invoked by these two operations"
    }))
}

fn percentile(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len() - 1) * percent / 100]
}

/// Return (min, median, p90, MAD, max) without reordering the caller's samples.
type SampleStats = (u64, u64, u64, u64, u64);
fn sample_statistics(samples: &[u64]) -> Result<SampleStats, Box<dyn Error>> {
    if samples.is_empty() {
        return Err("latency samples must not be empty".into());
    }
    let sorted = {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        sorted
    };
    let median = percentile(&sorted, 50);
    let mut deviations: Vec<u64> = sorted
        .iter()
        .map(|sample| sample.abs_diff(median))
        .collect();
    deviations.sort_unstable();
    Ok((
        sorted[0],
        median,
        percentile(&sorted, 90),
        percentile(&deviations, 50),
        sorted[sorted.len() - 1],
    ))
}

struct MeasurementSpec<'a> {
    operation: &'a str,
    filename: &'a str,
    fixture_digest: &'a str,
    fixture_size: u64,
    output: &'a ThumbnailResult,
    identity: &'a serde_json::Value,
    uses_ffmpeg: bool,
    expected_pixels: Option<&'a image::RgbImage>,
}

fn latency_report<F>(
    spec: &MeasurementSpec<'_>,
    config: LatencyConfig,
    mut extract: F,
) -> Result<serde_json::Value, Box<dyn Error>>
where
    F: FnMut() -> Option<ThumbnailResult>,
{
    let expected_dimensions = (spec.output.width, spec.output.height);
    for _ in 0..config.warmups {
        let thumb = extract().ok_or(format!(
            "{}: preview failed during latency warmup",
            spec.filename
        ))?;
        validate_timed_output(
            spec.filename,
            &thumb,
            expected_dimensions,
            spec.expected_pixels,
        )?;
        std::hint::black_box(thumb);
    }

    let mut samples = Vec::with_capacity(config.samples);
    for _ in 0..config.samples {
        let start = Instant::now();
        let thumb = extract().ok_or(format!(
            "{}: preview failed during latency measurement",
            spec.filename
        ))?;
        let elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        validate_timed_output(
            spec.filename,
            &thumb,
            expected_dimensions,
            spec.expected_pixels,
        )?;
        std::hint::black_box(thumb);
        samples.push(elapsed_ns);
    }

    let (min_ns, median_ns, p90_ns, mad_ns, max_ns) = sample_statistics(&samples)?;
    let mut report = serde_json::json!({
        "record": "iris.preview_latency.v1",
        "operation": spec.operation,
        "uses_ffmpeg": spec.uses_ffmpeg,
        "input": {
            "filename": spec.filename,
            "sha256": spec.fixture_digest,
            "size_bytes": spec.fixture_size,
        },
        "output": {
            "format": "jpeg",
            "width": spec.output.width,
            "height": spec.output.height,
            "bytes": spec.output.data.len(),
            "source": format!("{:?}", spec.output.source),
        },
        "timing": {
            "unit": "nanoseconds",
            "warmup_iterations": config.warmups,
            "sample_count": samples.len(),
            "samples_ns": samples,
            "min": min_ns,
            "median": median_ns,
            "p90": p90_ns,
            "median_absolute_deviation": mad_ns,
            "max": max_ns,
        },
        "identity": spec.identity,
        "measurement_scope": "crate-level local-file extraction, not UI/end-to-end latency; CR3 measures embedded-preview extraction, not sensor demosaic",
        "comparison": "diagnostic only; pairing requires matching input, output dimensions and build/runner/source identity",
    });
    if let Some(pixels) = spec.expected_pixels {
        report["pdf_runtime"] = pdf_runtime();
        report["output"]["decoded_rgb_sha256"] =
            digest_hex(&Sha256::digest(pixels.as_raw())).into();
        report["repeated_output_validation"] = "decoded RGB equality to correctness baseline on every warmup/sample; validation excluded from timing".into();
        report["comparison"] =
            "renderer-specific diagnostic only; not an FFmpeg effect or cross-platform comparison"
                .into();
    }
    Ok(report)
}

/// Attribute the actually loaded PDFium library for opt-in gates; no token is printed.
fn print_pdfium_runtime() {
    // Only the opt-in gate emits a record; the path is the module actually
    // loaded by this process, never the env var value, so a system fallback
    // cannot be misattributed to the staged file.
    let required =
        std::env::var_os("IRIS_PDFIUM_REQUIRE_LIBRARY").is_some_and(|value| !value.is_empty());
    if !required {
        return;
    }
    let Some(path) = loaded_pdfium_path() else {
        return;
    };
    println!(
        "PREVIEW_PDFIUM_RUNTIME {}",
        serde_json::json!({"path": path, "required": true})
    );
}

#[cfg(target_os = "linux")]
/// Path of the PDFium module actually loaded by this process.
///
/// `libloading` opens PDFium with `RTLD_LOCAL`, so its symbols are absent from
/// the default loader scope; the process' mappings are the source of truth.
fn loaded_pdfium_path() -> Option<String> {
    let maps = fs::read_to_string("/proc/self/maps").ok()?;
    maps.lines().find_map(|line| {
        // `address perms offset dev inode pathname`; the pathname is the last
        // field and can itself contain spaces.
        let path = line.splitn(6, char::is_whitespace).nth(5)?;
        let name = Path::new(path).file_name()?.to_str()?;
        (name == "libpdfium.so" || name.starts_with("libpdfium.so."))
            .then(|| path.trim().to_owned())
    })
}

#[cfg(target_os = "macos")]
/// macOS thumbnails use CoreGraphics and never load PDFium.
///
/// There is no PDFium module to attribute on this platform, so the optional
/// provenance record stays absent. Linux and Windows report their actually
/// loaded module; no dyld image-list API is required at the deployment target.
fn loaded_pdfium_path() -> Option<String> {
    None
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
    fn GetModuleFileNameW(handle: *mut std::ffi::c_void, buf: *mut u16, size: u32) -> u32;
}

/// Path of the PDFium module actually loaded by this process, via the loader.
///
/// `GetModuleHandleW` finds `pdfium.dll` only when it is already loaded, and
/// `GetModuleFileNameW` reports the file that provided it; a system fallback
/// reports its own path instead of the staged file.
#[cfg(windows)]
fn loaded_pdfium_path() -> Option<String> {
    use std::os::windows::ffi::OsStringExt;

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let name = wide_null("pdfium.dll");
        // SAFETY: GetModuleHandleW only reads loader state; null means not loaded.
        let handle = GetModuleHandleW(name.as_ptr());
        if handle.is_null() {
            return None;
        }
        let mut capacity: u32 = 1024;
        loop {
            let mut buf = vec![0u16; capacity as usize];
            // SAFETY: buf is valid for `capacity` u16s.
            let len = GetModuleFileNameW(handle, buf.as_mut_ptr(), capacity);
            if len == 0 {
                return None;
            }
            if len < capacity - 1 {
                buf.truncate(len as usize);
                let path = std::ffi::OsString::from_wide(&buf).into_string().ok()?;
                if path.is_empty() {
                    return None;
                }
                return Some(path);
            }
            capacity = capacity.checked_mul(2)?;
            if capacity > 32768 {
                return None;
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn loaded_pdfium_path() -> Option<String> {
    None
}

/// FFmpeg DLL filename stems attributed by the installed-preview gate.
///
/// These are the shared libraries of the approved FFmpeg source pin that the
/// Windows preview path may load. Only these stems are attributed; anything
/// else the loader resolved is irrelevant to the preview evidence.
#[cfg(all(windows, feature = "video"))]
const FFMPEG_MODULE_STEMS: [&str; 7] = [
    "avcodec-",
    "avdevice-",
    "avfilter-",
    "avformat-",
    "avutil-",
    "swresample-",
    "swscale-",
];

/// Attribute the actually loaded FFmpeg DLLs for the installed-preview gate.
///
/// The modules come from a snapshot of the process loader, never from PATH or
/// the install inventory, so a fallback or shadowed DLL reports its own path.
/// Silent (no record) outside Windows with the `video` feature: only that
/// configuration can enumerate its loaded modules. Fail closed on Windows:
/// no record on enumeration failure or an empty module list, so the
/// installed smoke's exactly-one-record gate rejects the evidence instead of
/// binding a partial module list.
#[cfg(all(windows, feature = "video"))]
fn print_ffmpeg_runtime() {
    let Some(modules) = loaded_ffmpeg_modules() else {
        return;
    };
    if modules.is_empty() {
        return;
    }
    println!(
        "PREVIEW_FFMPEG_RUNTIME {}",
        serde_json::json!({ "modules": modules })
    );
}

#[cfg(not(all(windows, feature = "video")))]
fn print_ffmpeg_runtime() {}

#[cfg(all(windows, feature = "video"))]
#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut std::ffi::c_void;
    fn Module32FirstW(snapshot: *mut std::ffi::c_void, entry: *mut ModuleEntry32W) -> i32;
    fn Module32NextW(snapshot: *mut std::ffi::c_void, entry: *mut ModuleEntry32W) -> i32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    fn GetLastError() -> u32;
}

#[cfg(all(windows, feature = "video"))]
#[repr(C)]
struct ModuleEntry32W {
    dw_size: u32,
    th32_module_id: u32,
    th32_process_id: u32,
    glblcnt_usage: u32,
    proccnt_usage: u32,
    mod_base_addr: *mut u8,
    mod_base_size: u32,
    h_module: *mut std::ffi::c_void,
    sz_module: [u16; 256],
    sz_exe_path: [u16; 260],
}

/// Names and paths of the FFmpeg DLLs actually loaded by this process.
///
/// Enumerates the loader's module snapshot and keeps the approved FFmpeg
/// stems; `GetModuleHandleW` cannot probe them because the versioned file
/// names (for example `avcodec-62.dll`) are not known to this helper.
///
/// Fail-closed: any snapshot or walk error, any entry whose name cannot be
/// decoded (so the stem filter cannot rule it out), and any stem-matched
/// entry with an undecodable, unterminated or empty path aborts the whole
/// enumeration (`None`). The gate then emits no record, and the installed
/// smoke's exactly-one-record gate rejects the evidence instead of binding
/// a partial module list.
#[cfg(all(windows, feature = "video"))]
fn loaded_ffmpeg_modules() -> Option<Vec<serde_json::Value>> {
    use std::os::windows::ffi::OsStringExt;

    const TH32CS_SNAPMODULE: u32 = 0x0000_0008;
    const TH32CS_SNAPMODULE32: u32 = 0x0000_0010;
    // ERROR_NO_MORE_ITEMS: the only clean end of a Toolhelp32 module walk.
    const NO_MORE_ITEMS: u32 = 18;

    fn entry_name(entry: &ModuleEntry32W) -> Option<String> {
        let end = entry.sz_module.iter().position(|unit| *unit == 0)?;
        let name = std::ffi::OsString::from_wide(&entry.sz_module[..end])
            .into_string()
            .ok()?;
        (!name.is_empty()).then_some(name)
    }

    fn entry_path(entry: &ModuleEntry32W) -> Option<String> {
        let end = entry.sz_exe_path.iter().position(|unit| *unit == 0)?;
        let path = std::ffi::OsString::from_wide(&entry.sz_exe_path[..end])
            .into_string()
            .ok()?;
        (!path.is_empty()).then_some(path)
    }

    fn is_ffmpeg_module(name: &str) -> bool {
        let lower = name.to_lowercase();
        lower.ends_with(".dll")
            && FFMPEG_MODULE_STEMS
                .iter()
                .any(|stem| lower.starts_with(stem))
    }

    let mut modules = Vec::new();
    unsafe {
        // SAFETY: snapshot of the current process; the handle is closed below.
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, 0);
        if (snapshot as isize) == -1 {
            return None;
        }
        let mut entry = ModuleEntry32W {
            dw_size: std::mem::size_of::<ModuleEntry32W>() as u32,
            th32_module_id: 0,
            th32_process_id: 0,
            glblcnt_usage: 0,
            proccnt_usage: 0,
            mod_base_addr: std::ptr::null_mut(),
            mod_base_size: 0,
            h_module: std::ptr::null_mut(),
            sz_module: [0; 256],
            sz_exe_path: [0; 260],
        };
        // SAFETY: `entry.dw_size` is initialized; the snapshot stays open.
        if Module32FirstW(snapshot, &mut entry) == 0 {
            // SAFETY: handle returned by `CreateToolhelp32Snapshot` above.
            CloseHandle(snapshot);
            return None;
        }
        loop {
            // The stem filter needs the name, so an undecodable name may
            // hide an FFmpeg module and fails the enumeration instead of
            // silently skipping the entry.
            let Some(name) = entry_name(&entry) else {
                // SAFETY: handle returned by `CreateToolhelp32Snapshot` above.
                CloseHandle(snapshot);
                return None;
            };
            if is_ffmpeg_module(&name) {
                let Some(path) = entry_path(&entry) else {
                    // SAFETY: handle returned by `CreateToolhelp32Snapshot` above.
                    CloseHandle(snapshot);
                    return None;
                };
                modules.push(serde_json::json!({ "name": name, "path": path }));
            }
            // SAFETY: same initialized entry and open snapshot.
            if Module32NextW(snapshot, &mut entry) == 0 {
                // SAFETY: GetLastError only reads the calling thread's error state.
                let clean_end = GetLastError() == NO_MORE_ITEMS;
                // SAFETY: handle returned by `CreateToolhelp32Snapshot` above.
                CloseHandle(snapshot);
                if !clean_end {
                    return None;
                }
                break;
            }
        }
    }
    modules.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    Some(modules)
}

fn pdf_runtime() -> serde_json::Value {
    if cfg!(target_os = "macos") {
        serde_json::json!({"renderer": "CoreGraphics", "runtime": "macOS system framework"})
    } else {
        serde_json::json!({"renderer": "PDFium", "runtime": "dynamically loaded PDFium; this diagnostic does not establish provenance or attestation"})
    }
}

fn validate_timed_output(
    name: &str,
    thumb: &ThumbnailResult,
    expected: (u32, u32),
    expected_pixels: Option<&image::RgbImage>,
) -> Result<(), Box<dyn Error>> {
    if thumb.format != ImageFormat::Jpeg {
        return Err(format!("{name}: timed output format is not JPEG").into());
    }
    if (thumb.width, thumb.height) != expected {
        return Err(format!("{name}: timed output dimensions changed").into());
    }
    if thumb.data.is_empty() {
        return Err(format!("{name}: timed output is empty").into());
    }
    if let Some(pixels) = expected_pixels {
        let decoded = image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)
            .map_err(|err| format!("{name}: invalid repeated JPEG: {err}"))?
            .to_rgb8();
        if &decoded != pixels {
            return Err(format!("{name}: repeated rendered pixels changed").into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod faults {
    // Cargo tracks option_env! changes when reusing the example binary.
    pub const ENABLED: bool = option_env!("IRIS_OPT3_HEVC_FAULTS").is_some();

    pub const ISOLATED: &str = "isolated_hevc";
    pub const PINS: &str = "hevc_after_pins";
    pub const JPEG: &str = "hevc_after_jpeg";
    pub const CR3: &str = "hevc_after_cr3";
    pub const H264: &str = "hevc_after_h264";
    pub const CONTROLS: [&str; 5] = [ISOLATED, PINS, JPEG, CR3, H264];

    fn parse(stat: &str) -> Option<(u64, u64)> {
        // comm (field 2) can contain spaces and ')'. Skip through flags (9),
        // then read minflt (10) and majflt (12), not the child counters.
        let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
        Some((fields.nth(7)?.parse().ok()?, fields.nth(1)?.parse().ok()?))
    }

    pub fn read() -> std::io::Result<(u64, u64)> {
        parse(&std::fs::read_to_string("/proc/self/stat")?)
            .ok_or(std::io::ErrorKind::InvalidData.into())
    }

    #[test]
    fn process_counters_only() {
        let prefix = "1 (a ) b) R 4 5 6 7 8 9";
        assert_eq!(parse(&format!("{prefix} 10 11 12 13")), Some((10, 12)));
        assert_eq!(parse(&format!("{prefix} 10 11")), None);
        assert_eq!(parse(&format!("{prefix} -1 11 12")), None);
    }
}

fn correctness_fixture(
    filename: &str,
    pin: &(String, u64),
    thumb: &ThumbnailResult,
) -> serde_json::Value {
    serde_json::json!({
        "filename": filename, "sha256": pin.0, "size_bytes": pin.1,
        "output": {"width": thumb.width, "height": thumb.height, "format": "jpeg",
                   "source": format!("{:?}", thumb.source)},
    })
}

const JPEG: &str = "landscape.jpg";
const SMALL: &str = "sample.jpg";
const CR3: &str = "canon-eos-r.cr3";
const H264: &str = "bunny.mp4";
const PDF: &str = "one-page.pdf";
const HEVC: &str = "hevc.mp4";
const TIMED: [&str; 5] = [JPEG, CR3, H264, PDF, HEVC];
/// Same-operation paired sampler: one helper per side serves every timed
/// operation over stdin/stdout. Requests for the SAME operation are
/// interleaved B/C then C/B across 16 rounds x 15 matched pairs (240
/// samples/side/operation plus 2 warmups). Both helpers stay alive for the
/// whole collection; nothing is rebuilt or respawned per block.
const SAMPLER_MODE: &str = "--paired-sampler";
const SAMPLER_J2K_OPERATION: &str = "image_generic::extract_image_thumbnail_from_bytes";
const SAMPLER_J2K_FILENAME: &str = "paired-j2k.jp2";
const SAMPLER_J2K_MAX_DIMENSION: u32 = 128;
const SAMPLER_J2K_SIZE: u64 = 393;
const SAMPLER_J2K_SHA256: &str = "e44d3480025d87433287c64775c0486cc2e6f7369c6df5b8a249d89f6d2a2caa";
const SLOWDOWN_ENV: &str = "IRIS_PAIRED_SLOWDOWN_NS";

fn check_fixture(
    filename: &str,
    path: &Path,
    hint: &ThumbnailHint,
    announce: bool,
) -> Result<ThumbnailResult, Box<dyn Error>> {
    match filename {
        JPEG => {
            let info = encoded::probe_encoded_image_path(path)
                .ok_or_else(|| format!("{filename}: missing JPEG dimensions"))?;
            if (info.width, info.height) != (4000, 3000) {
                return Err(format!("{filename}: unexpected JPEG dimensions").into());
            }
            let start = Instant::now();
            let thumb = check(
                "high-res JPEG",
                image_generic::extract_image_thumbnail(path, hint),
                start,
                true,
                announce,
            )?;
            if (thumb.width, thumb.height) != (256, 192) {
                return Err(format!("{filename}: unexpected JPEG thumbnail size").into());
            }
            Ok(thumb)
        }
        SMALL => {
            let start = Instant::now();
            let thumb = check(
                "small JPEG passthrough",
                image_generic::extract_image_thumbnail(path, hint),
                start,
                false,
                announce,
            )?;
            if (thumb.width, thumb.height) != (200, 200) {
                return Err(format!("{filename}: unexpected passthrough size").into());
            }
            if thumb.source != ThumbnailSource::OriginalEncoded {
                return Err(format!("{filename}: passthrough was re-encoded").into());
            }
            if thumb.data != std::fs::read(path)? {
                return Err(format!("{filename}: passthrough bytes changed").into());
            }

            Ok(thumb)
        }
        CR3 => {
            let start = Instant::now();
            let thumb = check(
                "CR3",
                raw::extract_raw_thumbnail(path, MAX_DIMENSION, &CancellationToken::new()),
                start,
                true,
                announce,
            )?;
            if thumb.source != ThumbnailSource::EmbeddedPreview {
                return Err(format!("{filename}: unexpected CR3 source").into());
            }
            Ok(thumb)
        }
        H264 | HEVC => {
            let label = if filename == H264 {
                "H.264 MP4"
            } else {
                "H.265/HEVC MP4"
            };
            let start = Instant::now();
            let thumb = check(
                label,
                video::extract_video_thumbnail(path, MAX_DIMENSION),
                start,
                false, // Black fade-in (H.264) or unknown first-frame uniformity (HEVC).
                announce,
            )?;
            if (thumb.width, thumb.height) != (256, 144) {
                return Err(format!("{label}: unexpected video thumbnail size").into());
            }
            if thumb.source != ThumbnailSource::PartialDecode {
                return Err(format!("{label}: unexpected video source").into());
            }
            Ok(thumb)
        }
        PDF => {
            if pdf::pdf_page_count(path) != Some(1) {
                return Err(format!("{filename}: pdf page count is not 1").into());
            }
            let start = Instant::now();
            let thumb = check(
                "PDF",
                pdf::extract_pdf_thumbnail(path, MAX_DIMENSION),
                start,
                true,
                announce,
            )?;
            Ok(thumb)
        }
        _ => Err(format!("unknown fixture {filename}").into()),
    }
}

fn pdf_pixels(thumb: &ThumbnailResult) -> image::ImageResult<image::RgbImage> {
    Ok(image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)?.to_rgb8())
}

fn measure(
    spec: &MeasurementSpec<'_>,
    path: &Path,
    hint: &ThumbnailHint,
    config: LatencyConfig,
) -> Result<serde_json::Value, Box<dyn Error>> {
    match spec.filename {
        JPEG => latency_report(spec, config, || {
            image_generic::extract_image_thumbnail(path, hint)
        }),
        CR3 => latency_report(spec, config, || {
            raw::extract_raw_thumbnail(path, MAX_DIMENSION, &CancellationToken::new())
        }),
        PDF => latency_report(spec, config, || {
            pdf::extract_pdf_thumbnail(path, MAX_DIMENSION)
        }),
        H264 | HEVC => {
            #[cfg(target_os = "linux")]
            let before = (faults::ENABLED && spec.filename == HEVC)
                .then(faults::read)
                .transpose()?;
            let report = latency_report(spec, config, || {
                video::extract_video_thumbnail(path, MAX_DIMENSION)
            })?;
            #[cfg(target_os = "linux")]
            if let Some((minor, major)) = before {
                let (end_minor, end_major) = faults::read()?;
                let minor = end_minor.checked_sub(minor).ok_or("minflt decreased")?;
                let major = end_major.checked_sub(major).ok_or("majflt decreased")?;
                println!("PREVIEW_HEVC_FAULTS {minor} {major}");
            }
            Ok(report)
        }
        _ => Err(format!("unknown timed fixture {}", spec.filename).into()),
    }
}

struct Corpus<'a> {
    dir: &'a Path,
    hint: ThumbnailHint,
    config: LatencyConfig,
}

impl Corpus<'_> {
    #[allow(clippy::needless_return)]
    fn report(
        &self,
        filename: &str,
        pin: &(String, u64),
        output: &ThumbnailResult,
        identity: &serde_json::Value,
        pixels: Option<&image::RgbImage>,
    ) -> Result<serde_json::Value, Box<dyn Error>> {
        let operation = match filename {
            JPEG => "image_generic::extract_image_thumbnail",
            CR3 => "raw::extract_raw_thumbnail",
            H264 => "video::extract_video_thumbnail",
            PDF => "pdf::extract_pdf_thumbnail",
            HEVC => "video::extract_hevc_thumbnail",
            _ => return Err(format!("unknown timed fixture {filename}").into()),
        };
        measure(
            &MeasurementSpec {
                operation,
                filename,
                fixture_digest: &pin.0,
                fixture_size: pin.1,
                output,
                identity,
                uses_ffmpeg: matches!(filename, H264 | HEVC),
                expected_pixels: pixels,
            },
            &self.dir.join(filename),
            &self.hint,
            self.config,
        )
    }

    #[cfg(target_os = "linux")]
    fn hevc_control(&self, pin: &(String, u64), scope: &str) -> Result<(), Box<dyn Error>> {
        let thumb = check_fixture(HEVC, &self.dir.join(HEVC), &self.hint, true)?;
        let identity = runtime_identity()?;
        println!(
            "PREVIEW_CORRECTNESS {}",
            serde_json::json!({
                "record": "iris.preview_correctness.v1", "passed": true,
                "fixtures": [correctness_fixture("hevc.mp4", pin, &thumb)], "identity": identity,
                "scope": scope,
            })
        );
        let report = self.report(HEVC, pin, &thumb, &identity, None)?;
        println!("PREVIEW_LATENCY {report}");
        Ok(())
    }
}

fn parse_sampler_slowdown_ns(value: Option<&std::ffi::OsStr>) -> Result<u64, Box<dyn Error>> {
    match value {
        None => Ok(0),
        Some(value) => {
            let text = value.to_str().ok_or("invalid paired slowdown value")?;
            if text.trim().is_empty() {
                return Ok(0);
            }
            text.trim()
                .parse::<u64>()
                .map_err(|_| -> Box<dyn Error> { "invalid paired slowdown value".into() })
        }
    }
}

fn sampler_slowdown_ns() -> Result<u64, Box<dyn Error>> {
    parse_sampler_slowdown_ns(std::env::var_os(SLOWDOWN_ENV).as_deref())
}

fn sampler_j2k_thumb(
    bytes: &[u8],
    hint: &ThumbnailHint,
) -> Result<ThumbnailResult, Box<dyn Error>> {
    let thumb = image_generic::extract_image_thumbnail_from_bytes(bytes, hint)
        .ok_or("paired sampler: J2K preview extraction failed")?;
    if thumb.format != ImageFormat::Jpeg {
        return Err("paired sampler: J2K output format is not JPEG".into());
    }
    if (thumb.width, thumb.height) != (SAMPLER_J2K_MAX_DIMENSION, SAMPLER_J2K_MAX_DIMENSION) {
        return Err("paired sampler: J2K output dimensions changed".into());
    }
    if thumb.data.is_empty() {
        return Err("paired sampler: J2K output is empty".into());
    }
    let decoded = image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)
        .map_err(|err| format!("paired sampler: invalid J2K JPEG: {err}"))?
        .to_rgb8();
    let first = decoded.get_pixel(0, 0);
    if !decoded.pixels().any(|pixel| pixel != first) {
        return Err("paired sampler: J2K blank output".into());
    }
    Ok(thumb)
}

/// Report-only same-operation paired sampler.
///
/// Verifies every pinned input once, emits corpus and J2K correctness plus
/// the loaded PDFium attribution, then serves one timed extraction per
/// stdin request until `QUIT`. Each request names a single operation; the
/// caller interleaves the SAME operation across the two side processes in
/// reversed B/C then C/B order. Per-sample outputs are validated against the
/// correctness baseline (dimensions always, decoded RGB for PDF/J2K);
/// validation stays outside the measured interval while the optional
/// `IRIS_PAIRED_SLOWDOWN_NS` sleep stays inside it as a deterministic
/// positive control.
fn run_paired_sampler(dir: &Path, j2k_path: &Path) -> Result<(), Box<dyn Error>> {
    use std::io::{BufRead, Write};
    if !video::supports_video_thumbnails() {
        return Err("video thumbnails are not supported in this build".into());
    }
    if !pdf::supports_pdf_thumbnails() {
        return Err("PDF thumbnails are not supported in this build".into());
    }
    if !(raw::supports_raw_extension("raf") && raw::supports_raw_extension("x3f")) {
        return Err("full RAW support is not available in this build".into());
    }
    let slowdown = sampler_slowdown_ns()?;
    let hint = ThumbnailHint {
        max_dimension: MAX_DIMENSION,
        preferred_formats: vec![ImageFormat::Jpeg],
    };
    let j2k_hint = ThumbnailHint {
        max_dimension: SAMPLER_J2K_MAX_DIMENSION,
        preferred_formats: vec![ImageFormat::Jpeg],
    };
    let filenames = [JPEG, SMALL, CR3, H264, PDF, HEVC];
    let pins = filenames
        .iter()
        .map(|name| verify_pinned_fixture(dir, name))
        .collect::<Result<Vec<_>, _>>()?;
    let j2k_bytes = fs::read(j2k_path)?;
    if j2k_bytes.len() as u64 != SAMPLER_J2K_SIZE {
        return Err("paired sampler: J2K size does not match its pin".into());
    }
    if digest_hex(&Sha256::digest(&j2k_bytes)) != SAMPLER_J2K_SHA256 {
        return Err("paired sampler: J2K SHA-256 does not match its pin".into());
    }
    let check_one = |name: &str| check_fixture(name, &dir.join(name), &hint, false);
    let jpeg_thumb = check_one(JPEG)?;
    let small_thumb = check_one(SMALL)?;
    let cr3_thumb = check_one(CR3)?;
    let video_thumb = check_one(H264)?;
    let hevc_thumb = check_one(HEVC)?;
    let pdf_thumb = check_one(PDF)?;
    let j2k_thumb = sampler_j2k_thumb(&j2k_bytes, &j2k_hint)?;
    let pdf_pixels = pdf_pixels(&pdf_thumb)?;
    let j2k_pixels = image::load_from_memory_with_format(&j2k_thumb.data, image::ImageFormat::Jpeg)
        .map_err(|err| format!("paired sampler: invalid J2K JPEG: {err}"))?
        .to_rgb8();
    let identity = runtime_identity()?;
    let outputs = [
        &jpeg_thumb,
        &small_thumb,
        &cr3_thumb,
        &video_thumb,
        &pdf_thumb,
        &hevc_thumb,
    ];
    let fixtures: Vec<_> = filenames
        .iter()
        .zip(&pins)
        .zip(outputs)
        .map(|((filename, pin), thumb)| {
            let mut fixture = correctness_fixture(filename, pin, thumb);
            fixture["output"]["bytes"] = thumb.data.len().into();
            if *filename == PDF {
                fixture["output"]["decoded_rgb_sha256"] =
                    digest_hex(&Sha256::digest(pdf_pixels.as_raw())).into();
            }
            fixture
        })
        .collect();
    println!(
        "SAMPLER_CORPUS_CORRECTNESS {}",
        serde_json::json!({
            "record": "iris.preview_correctness.v1", "passed": true,
            "fixtures": fixtures, "identity": identity,
            "scope": "JPEG resize/passthrough, CR3 embedded preview, H.264 and H.265/HEVC decode, PDF page count/render; decoded JPEG dimensions and nonuniform photo/RAW/PDF pixels checked; HEVC decoder path and dimensions checked without asserting first-frame uniformity; not sensor demosaic or UI parity",
        })
    );
    println!(
        "SAMPLER_J2K_CORRECTNESS {}",
        serde_json::json!({
            "record": "iris.preview_correctness.v1", "passed": true,
            "fixtures": [{
                "filename": SAMPLER_J2K_FILENAME,
                "sha256": SAMPLER_J2K_SHA256,
                "size_bytes": SAMPLER_J2K_SIZE,
                "output": {
                    "width": j2k_thumb.width, "height": j2k_thumb.height,
                    "format": "jpeg", "source": format!("{:?}", j2k_thumb.source),
                    "bytes": j2k_thumb.data.len(),
                    "decoded_rgb_sha256": digest_hex(&Sha256::digest(j2k_pixels.as_raw())),
                },
            }],
            "identity": identity,
        })
    );
    print_pdfium_runtime();
    println!("SAMPLER_READY");
    std::io::stdout().flush()?;
    let expected_dimensions = |operation: &str| -> Result<(u32, u32), Box<dyn Error>> {
        match operation {
            "image_generic::extract_image_thumbnail" => Ok((256, 192)),
            "raw::extract_raw_thumbnail" => Ok((cr3_thumb.width, cr3_thumb.height)),
            "video::extract_video_thumbnail" | "video::extract_hevc_thumbnail" => Ok((256, 144)),
            "pdf::extract_pdf_thumbnail" => Ok((pdf_thumb.width, pdf_thumb.height)),
            x if x == SAMPLER_J2K_OPERATION => Ok((j2k_thumb.width, j2k_thumb.height)),
            _ => Err(format!("paired sampler: unknown operation {operation}").into()),
        }
    };
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let operation = line?.trim().to_owned();
        if operation.is_empty() {
            continue;
        }
        if operation == "QUIT" {
            break;
        }
        let (width, height) = expected_dimensions(&operation)?;
        let start = Instant::now();
        let thumb: Option<ThumbnailResult> = match operation.as_str() {
            "image_generic::extract_image_thumbnail" => {
                image_generic::extract_image_thumbnail(&dir.join(JPEG), &hint)
            }
            "raw::extract_raw_thumbnail" => {
                raw::extract_raw_thumbnail(&dir.join(CR3), MAX_DIMENSION, &CancellationToken::new())
            }
            "video::extract_video_thumbnail" => {
                video::extract_video_thumbnail(&dir.join(H264), MAX_DIMENSION)
            }
            "video::extract_hevc_thumbnail" => {
                video::extract_video_thumbnail(&dir.join(HEVC), MAX_DIMENSION)
            }
            "pdf::extract_pdf_thumbnail" => {
                pdf::extract_pdf_thumbnail(&dir.join(PDF), MAX_DIMENSION)
            }
            x if x == SAMPLER_J2K_OPERATION => {
                image_generic::extract_image_thumbnail_from_bytes(&j2k_bytes, &j2k_hint)
            }
            _ => return Err(format!("paired sampler: unknown operation {operation}").into()),
        };
        let thumb = thumb.ok_or_else(|| -> Box<dyn Error> {
            format!("paired sampler: {operation} preview failed").into()
        })?;
        if slowdown > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(slowdown));
        }
        let elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if thumb.format != ImageFormat::Jpeg {
            return Err(format!("paired sampler: {operation} output format changed").into());
        }
        if (thumb.width, thumb.height) != (width, height) {
            return Err(format!("paired sampler: {operation} output dimensions changed").into());
        }
        if thumb.data.is_empty() {
            return Err(format!("paired sampler: {operation} output is empty").into());
        }
        if operation == "pdf::extract_pdf_thumbnail" {
            let decoded =
                image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)
                    .map_err(|err| format!("paired sampler: invalid repeated PDF JPEG: {err}"))?
                    .to_rgb8();
            if decoded != pdf_pixels {
                return Err("paired sampler: one-page.pdf repeated rendered pixels changed".into());
            }
        }
        if operation == SAMPLER_J2K_OPERATION {
            let decoded =
                image::load_from_memory_with_format(&thumb.data, image::ImageFormat::Jpeg)
                    .map_err(|err| format!("paired sampler: invalid repeated J2K JPEG: {err}"))?
                    .to_rgb8();
            if decoded != j2k_pixels {
                return Err("paired sampler: J2K repeated rendered pixels changed".into());
            }
        }
        std::hint::black_box(thumb);
        println!("SAMPLE {operation} {elapsed_ns}");
        std::io::stdout().flush()?;
    }
    Ok(())
}

/// Median of post-warmup phase samples in nanoseconds.
///
/// Sorts in place; empty input yields 0. Odd lengths take the middle element,
/// even lengths average the two middle values with truncating division.
fn phase_median_ns(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let mid = samples.len() / 2;
    if samples.len() % 2 == 1 {
        samples[mid]
    } else {
        ((u128::from(samples[mid - 1]) + u128::from(samples[mid])) / 2) as u64
    }
}

/// Local copy of the product fit logic for HEVC phase attribution.
///
/// Duplicated (not imported) because the product helper is private; keep in
/// sync with `crates/thumb-preview/src/video.rs::fit_dimensions`.
fn hevc_fit_dimensions(src_w: u32, src_h: u32, max_dim: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (max_dim, max_dim);
    }
    if src_w <= max_dim && src_h <= max_dim {
        return (src_w, src_h);
    }
    let scale = (f64::from(max_dim) / f64::from(src_w)).min(f64::from(max_dim) / f64::from(src_h));
    let dst_w = ((f64::from(src_w) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(src_h) * scale).round() as u32).max(1);
    (dst_w, dst_h)
}

/// Report-only HEVC phase attribution for the Linux parity delta.
///
/// Sequential per-side loop (2 warmups + 30 measured); never gates evidence.
/// Replica phases are shared harness code compiled per side; they attribute
/// only replica components (and per-binary layout effects on them). Each phase
/// mirrors the product `video::extract_video_thumbnail` path while the replica
/// scale uses the safe `ffmpeg-next` wrapper (null filters, BILINEAR),
/// equivalent to the product raw scaler. Product-only work appears in the
/// library-vs-replica residual computed by the producer; the
/// `IRIS_HEVC_PHASES_SLOWDOWN_NS` product-only control sleeps inside the
/// library interval and must land in that residual.
#[allow(clippy::too_many_lines)]
fn run_hevc_phases(dir: &Path) -> Result<(), Box<dyn Error>> {
    let slowdown_ns =
        parse_sampler_slowdown_ns(std::env::var_os("IRIS_HEVC_PHASES_SLOWDOWN_NS").as_deref())?;
    let path = dir.join(HEVC);
    let _ = ffmpeg_next::init();
    const WARMUPS: usize = 2;
    const MEASURED: usize = 30;
    let mut open_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut decode_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut scale_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut repack_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut encode_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut library_ns: Vec<u64> = Vec::with_capacity(MEASURED);
    let mut last_width = 0_u32;
    let mut last_height = 0_u32;
    let mut last_format = String::new();
    let mut last_bytes = 0_usize;
    for iteration in 0..(WARMUPS + MEASURED) {
        let start = Instant::now();
        let mut input = ffmpeg_next::format::input(&path)
            .map_err(|err| format!("hevc-phases: open failed: {err}"))?;
        let video_index = input
            .streams()
            .best(ffmpeg_next::media::Type::Video)
            .ok_or("hevc-phases: no video stream")?
            .index();
        let params = input
            .stream(video_index)
            .ok_or("hevc-phases: missing video stream")?
            .parameters();
        let mut decoder = ffmpeg_next::codec::context::Context::from_parameters(params)
            .map_err(|err| format!("hevc-phases: decoder context failed: {err}"))?
            .decoder()
            .video()
            .map_err(|err| format!("hevc-phases: video decoder failed: {err}"))?;
        let open_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let start = Instant::now();
        let mut frame = ffmpeg_next::frame::Video::empty();
        let mut decoded = false;
        for (stream, packet) in input.packets() {
            if stream.index() != video_index {
                continue;
            }
            decoder
                .send_packet(&packet)
                .map_err(|err| format!("hevc-phases: send_packet failed: {err}"))?;
            if decoder.receive_frame(&mut frame).is_ok() {
                decoded = true;
                break;
            }
        }
        if !decoded {
            return Err("hevc-phases: no frame decoded".into());
        }
        let decode_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let src_w = frame.width();
        let src_h = frame.height();
        let src_format = format!("{:?}", frame.format());

        let start = Instant::now();
        let (dst_w, dst_h) = hevc_fit_dimensions(src_w, src_h, MAX_DIMENSION);
        let _fit_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        std::hint::black_box((dst_w, dst_h));

        let start = Instant::now();
        let mut scaler = ffmpeg_next::software::scaling::context::Context::get(
            frame.format(),
            src_w,
            src_h,
            ffmpeg_next::format::Pixel::RGB24,
            dst_w,
            dst_h,
            ffmpeg_next::software::scaling::flag::Flags::BILINEAR,
        )
        .map_err(|err| format!("hevc-phases: scaler init failed: {err}"))?;
        let mut rgb =
            ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::RGB24, dst_w, dst_h);
        scaler
            .run(&frame, &mut rgb)
            .map_err(|err| format!("hevc-phases: scale failed: {err}"))?;
        let scale_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let start = Instant::now();
        let stride = rgb.stride(0);
        let actual_w = rgb.width() as usize;
        let actual_h = rgb.height() as usize;
        let row_bytes = actual_w * 3;
        let plane = rgb.data(0);
        let pixels = if stride == row_bytes {
            plane[..row_bytes * actual_h].to_vec()
        } else {
            let mut buf = Vec::with_capacity(row_bytes * actual_h);
            for y in 0..actual_h {
                let offset = y * stride;
                buf.extend_from_slice(&plane[offset..offset + row_bytes]);
            }
            buf
        };
        let img = image::RgbImage::from_raw(actual_w as u32, actual_h as u32, pixels)
            .ok_or("hevc-phases: repack failed")?;
        let repack_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let start = Instant::now();
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut cursor, image::ImageFormat::Jpeg)
            .map_err(|err| format!("hevc-phases: jpeg encode failed: {err}"))?;
        let output_len = cursor.into_inner().len();
        let encode_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let start = Instant::now();
        let thumb = video::extract_video_thumbnail(&path, MAX_DIMENSION)
            .ok_or("hevc-phases: library extraction failed")?;
        std::hint::black_box(&thumb);
        if slowdown_ns > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(slowdown_ns));
        }
        let library_elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if iteration >= WARMUPS {
            open_ns.push(open_elapsed);
            decode_ns.push(decode_elapsed);
            scale_ns.push(scale_elapsed);
            repack_ns.push(repack_elapsed);
            encode_ns.push(encode_elapsed);
            library_ns.push(library_elapsed);
            last_width = src_w;
            last_height = src_h;
            last_format = src_format;
            last_bytes = output_len;
        }
    }
    let report = serde_json::json!({
        "iterations": MEASURED,
        "open_ns": phase_median_ns(&mut open_ns),
        "decode_ns": phase_median_ns(&mut decode_ns),
        "scale_ns": phase_median_ns(&mut scale_ns),
        "repack_ns": phase_median_ns(&mut repack_ns),
        "encode_ns": phase_median_ns(&mut encode_ns),
        "library_ns": phase_median_ns(&mut library_ns),
        "source_width": last_width,
        "source_height": last_height,
        "source_format": last_format,
        "output_bytes": last_bytes,
    });
    println!("HEVC_PHASES {report}");
    Ok(())
}

#[cfg(target_os = "linux")]
fn child(dir: &Path, mode: &str) -> Result<(), Box<dyn Error>> {
    let status = Command::new(std::env::current_exe()?)
        .arg(dir)
        .arg(mode)
        .status()?;
    if !status.success() {
        return Err(format!("{mode} child failed: {status}").into());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::args_os()
        .nth(1)
        .ok_or("expected corpus directory")?;
    let dir = Path::new(&dir);
    if std::env::args_os()
        .nth(2)
        .as_ref()
        .and_then(|mode| mode.to_str())
        == Some("hevc-phases")
    {
        return run_hevc_phases(dir);
    }
    let config = latency_config()?;
    if !video::supports_video_thumbnails() {
        return Err("video thumbnails are not supported in this build".into());
    }
    let corpus = Corpus {
        dir,
        config,
        hint: ThumbnailHint {
            max_dimension: MAX_DIMENSION,
            preferred_formats: vec![ImageFormat::Jpeg],
        },
    };
    let mode = std::env::args_os().nth(2);
    let mode = mode
        .as_ref()
        .map(|s| s.to_str().ok_or("invalid corpus mode"))
        .transpose()?;
    #[cfg(target_os = "linux")]
    let control = mode.filter(|name| faults::ENABLED && faults::CONTROLS.contains(name));
    #[cfg(target_os = "linux")]
    if control == Some(faults::ISOLATED) {
        return corpus.hevc_control(&verify_pinned_fixture(dir, HEVC)?, faults::ISOLATED);
    }
    #[cfg(target_os = "linux")]
    let mode = if faults::ENABLED {
        if mode != control {
            return Err("unknown HEVC control".into());
        }
        None
    } else {
        mode
    };
    if mode == Some(SAMPLER_MODE) {
        #[cfg(target_os = "linux")]
        if faults::ENABLED {
            return Err("paired sampler does not run with the fault probe".into());
        }
        let j2k_arg = std::env::args_os()
            .nth(3)
            .ok_or("paired sampler expects a J2K fixture path")?;
        return run_paired_sampler(dir, Path::new(&j2k_arg));
    }
    #[cfg(target_os = "linux")]
    if mode.is_some() {
        return Err("unknown corpus mode".into());
    }
    #[cfg(not(target_os = "linux"))]
    if mode.is_some() {
        return Err("unknown corpus mode".into());
    }
    if !pdf::supports_pdf_thumbnails() {
        return Err("PDF thumbnails are not supported in this build".into());
    }
    // CR3 alone is also supported by raw-core; check full RAW feature availability explicitly.
    if !(raw::supports_raw_extension("raf") && raw::supports_raw_extension("x3f")) {
        return Err("full RAW support is not available in this build".into());
    }
    let filenames = [JPEG, SMALL, CR3, H264, PDF, HEVC];
    let pins = filenames
        .iter()
        .map(|name| verify_pinned_fixture(dir, name))
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(target_os = "linux")]
    if control == Some(faults::PINS) {
        return corpus.hevc_control(&pins[5], faults::PINS);
    }
    let check_one = |name| check_fixture(name, &dir.join(name), &corpus.hint, true);
    let jpeg_thumb = check_one(JPEG)?;
    #[cfg(target_os = "linux")]
    if control == Some(faults::JPEG) {
        return corpus.hevc_control(&pins[5], faults::JPEG);
    }
    let small_thumb = check_one(SMALL)?;
    let cr3_thumb = check_one(CR3)?;
    #[cfg(target_os = "linux")]
    if control == Some(faults::CR3) {
        return corpus.hevc_control(&pins[5], faults::CR3);
    }
    let video_thumb = check_one(H264)?;
    #[cfg(target_os = "linux")]
    if control == Some(faults::H264) {
        return corpus.hevc_control(&pins[5], faults::H264);
    }
    let hevc_thumb = check_one(HEVC)?;
    let pdf_thumb = check_one(PDF)?;
    print_pdfium_runtime();
    print_ffmpeg_runtime();
    let pdf_pixels = pdf_pixels(&pdf_thumb)?;
    let identity = runtime_identity()?;
    let outputs = [
        &jpeg_thumb,
        &small_thumb,
        &cr3_thumb,
        &video_thumb,
        &pdf_thumb,
        &hevc_thumb,
    ];
    let fixtures: Vec<_> = filenames
        .iter()
        .zip(&pins)
        .zip(outputs)
        .map(|((filename, pin), thumb)| {
            let mut fixture = correctness_fixture(filename, pin, thumb);
            if *filename == PDF {
                fixture["output"]["decoded_rgb_sha256"] =
                    digest_hex(&Sha256::digest(pdf_pixels.as_raw())).into();
            }
            fixture
        })
        .collect();
    println!(
        "PREVIEW_CORRECTNESS {}",
        serde_json::json!({
            "record": "iris.preview_correctness.v1", "passed": true,
            "fixtures": fixtures, "identity": identity,
            "scope": "JPEG resize/passthrough, CR3 embedded preview, H.264 and H.265/HEVC decode, PDF page count/render; decoded JPEG dimensions and nonuniform photo/RAW/PDF pixels checked; HEVC decoder path and dimensions checked without asserting first-frame uniformity; not sensor demosaic or UI parity",
        })
    );
    // Keep the sequential smoke and prefix diagnostic in one allocator history.
    // This sequential path serves the Linux fault-probe diagnostic only; the
    // report-only paired timing uses the persistent same-operation sampler
    // above (no per-block processes).
    let mut reports = Vec::with_capacity(TIMED.len());
    for ((filename, pin), thumb) in filenames.iter().zip(&pins).zip(outputs) {
        if *filename != SMALL {
            reports.push(corpus.report(
                filename,
                pin,
                thumb,
                &identity,
                (*filename == PDF).then_some(&pdf_pixels),
            )?);
        }
    }
    for report in reports {
        println!("PREVIEW_LATENCY {report}");
    }
    #[cfg(target_os = "linux")]
    if faults::ENABLED {
        // Each child returns from main at its prefix, before earlier thumbnails drop.
        for name in faults::CONTROLS {
            println!("PREVIEW_HEVC_CONTROL {name}");
            child(dir, name)?;
        }
    }
    println!("Corpus correctness smoke passed; latency reports are bounded diagnostics, not parity evidence.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumbnail(value: u8) -> ThumbnailResult {
        let rgb = image::RgbImage::from_pixel(2, 2, image::Rgb([value; 3]));
        let mut data = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(rgb)
            .write_to(&mut data, image::ImageFormat::Jpeg)
            .unwrap();
        ThumbnailResult {
            data: data.into_inner(),
            format: ImageFormat::Jpeg,
            width: 2,
            height: 2,
            source: ThumbnailSource::PartialDecode,
            duration_secs: None,
            page_count: None,
        }
    }

    #[test]
    fn sample_statistics_keep_chronological_order_for_paired_tests() {
        let chronological = [7_u64, 3, 5, 1, 9, 2, 4];
        assert_eq!(sample_statistics(&chronological).unwrap(), (1, 4, 7, 2, 9));
        assert_eq!(chronological, [7, 3, 5, 1, 9, 2, 4]);
    }

    #[test]
    fn pdf_repetitions_validate_pixels_in_warmups_and_samples() {
        let baseline = thumbnail(0);
        let pixels = image::load_from_memory(&baseline.data).unwrap().to_rgb8();
        let identity = serde_json::json!({"target_os": std::env::consts::OS});
        let spec = MeasurementSpec {
            operation: "pdf::extract_pdf_thumbnail",
            filename: "one-page.pdf",
            fixture_digest: "synthetic",
            fixture_size: 1,
            output: &baseline,
            identity: &identity,
            uses_ffmpeg: false,
            expected_pixels: Some(&pixels),
        };
        let config = LatencyConfig {
            warmups: 1,
            samples: 2,
        };
        let mut calls = 0;
        let report = latency_report(&spec, config, || {
            calls += 1;
            Some(thumbnail(0))
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(report["timing"]["sample_count"], 2);
        assert_eq!(report["timing"]["samples_ns"].as_array().unwrap().len(), 2);
        assert_eq!(report["timing"]["warmup_iterations"], 1);
        assert_eq!(report["pdf_runtime"], pdf_runtime());
        assert_eq!(
            report["output"]["decoded_rgb_sha256"],
            digest_hex(&Sha256::digest(pixels.as_raw()))
        );

        // Same dimensions and valid JPEG bytes are insufficient: reject a pixel
        // change at each warmup/measured position, and reject invalid JPEG data.
        // Failures return errors naming the fixture (no panic/abort), so the
        // installed smoke reports which case failed instead of exiting silent.
        for bad_call in 1..=3 {
            for malformed in [false, true] {
                let mut calls = 0;
                let result = latency_report(&spec, config, || {
                    calls += 1;
                    let mut thumb = thumbnail(if calls == bad_call { 255 } else { 0 });
                    if malformed && calls == bad_call {
                        thumb.data = vec![1, 2, 3];
                    }
                    Some(thumb)
                });
                let err = result.expect_err("pixel change must fail the timing check");
                assert!(
                    err.to_string().contains("one-page.pdf"),
                    "timing error must name the fixture: {err}"
                );
            }
        }
    }

    #[test]
    fn quiet_check_validates_without_announcing() {
        // The paired sampler owns stdout for its line protocol; fixture
        // checks on that path must stay silent while validating fully.
        // Pin the diagnostic itself: removing the announce guard makes the
        // quiet call produce a line and fails here, not just downstream.
        let start = std::time::Instant::now();
        let quiet = thumbnail(7);
        assert_eq!(check_diagnostic("synthetic", &quiet, start, false), None);
        let diagnostic = check_diagnostic("synthetic", &quiet, start, true)
            .unwrap_or_else(|| panic!("announcing check produces its diagnostic"));
        assert!(diagnostic.starts_with("synthetic: 2x2"), "{diagnostic}");
        assert!(diagnostic.contains("single-run correctness diagnostic"));
        let thumb = check("synthetic", Some(quiet), start, false, false).unwrap();
        assert_eq!((thumb.width, thumb.height), (2, 2));
        let announced = check(
            "synthetic",
            Some(thumbnail(7)),
            std::time::Instant::now(),
            false,
            true,
        )
        .unwrap();
        assert_eq!((announced.width, announced.height), (2, 2));
    }

    #[test]
    fn phase_median_ns_reports_middle_for_odd_samples() {
        assert_eq!(phase_median_ns(&mut [30, 10, 20]), 20);
    }

    #[test]
    fn phase_median_ns_averages_middle_two_for_even_samples() {
        assert_eq!(phase_median_ns(&mut [40, 10, 30, 20]), 25);
    }

    #[test]
    fn phase_median_ns_returns_zero_for_empty_samples() {
        let mut empty: Vec<u64> = Vec::new();
        assert_eq!(phase_median_ns(&mut empty), 0);
    }

    #[test]
    fn sampler_slowdown_parses_bounded_nanos_and_rejects_malformed() {
        use std::ffi::OsStr;

        assert_eq!(parse_sampler_slowdown_ns(None).unwrap(), 0);
        assert_eq!(
            parse_sampler_slowdown_ns(Some(OsStr::new("3000000"))).unwrap(),
            3_000_000
        );
        assert_eq!(
            parse_sampler_slowdown_ns(Some(OsStr::new("  3000000  "))).unwrap(),
            3_000_000
        );
        assert_eq!(
            parse_sampler_slowdown_ns(Some(OsStr::new("  "))).unwrap(),
            0
        );
        assert!(parse_sampler_slowdown_ns(Some(OsStr::new("not-a-number"))).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            assert!(parse_sampler_slowdown_ns(Some(OsStr::from_bytes(&[0xff]))).is_err());
        }
    }
}
