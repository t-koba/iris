#!/usr/bin/env python3
"""Report-only Windows comparison of the stock Iris smoke with two FFmpeg builds."""
import argparse
import ctypes
from ctypes import wintypes
from fnmatch import fnmatchcase
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shlex
import shutil
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.dont_write_bytecode = True
from ffmpeg_compatibility import (MARKER, MAX_CLIP_BYTES, MAX_REPORT_BYTES,
                                  MP4_MPEG4_FIXTURE, PREVIEW_COMPARISON_STAGES,
                                  SYNTHETIC_CLIPS, preview_comparison, requested,
                                  preview_identity)

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = Path(__file__).resolve()
VALIDATION = ROOT / "packaging/windows/validation"
VCPKG = ROOT / ".vcpkg-ffmpeg-compatibility"
SOURCE = runpy.run_path(str(ROOT / "scripts/windows-ffmpeg-source.py"))
OVERLAY = runpy.run_path(str(ROOT / "scripts/windows-ffmpeg-overlay.py"))
CONFIG = runpy.run_path(str(ROOT / "scripts/windows-ffmpeg-validation-config.py"))
require, digest = SOURCE["require"], SOURCE["digest"]
TRIPLET, BASELINE = CONFIG["TRIPLET"], CONFIG["BASELINE"]
TARGET = "x86_64-pc-windows-msvc"
LIBRARIES = SOURCE["common"].POLICY["libraries"]
CORE = {"avcodec", "avformat", "avutil", "swscale"}
FFMPEG_DLL_PREFIXES = (*LIBRARIES, "postproc", "libav", "libsw", "libpostproc")
SMOKE = "video_thumbnail_smoke"
DLL = re.compile(r"[a-z0-9_.-]{1,128}\.dll", re.I)


def run(*args, seconds=30, capture=True, **kwargs):
    if capture:
        return subprocess.run(args, check=True, timeout=seconds, capture_output=True, **kwargs).stdout
    # vcpkg/Cargo start compiler trees; stop their descendants before cleanup on timeout.
    with subprocess.Popen(args, **kwargs) as proc:
        try:
            code = proc.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            try:
                subprocess.run(["taskkill.exe", "/PID", str(proc.pid), "/T", "/F"], timeout=15, check=False)
            finally:
                if proc.poll() is None:
                    proc.kill()
            raise
        if code:
            raise subprocess.CalledProcessError(code, args)


def opted_in():
    version = SOURCE["common"].candidate_policy()["version"]
    if not requested(ROOT, os.environ, version):
        return None
    sha = os.environ.get("GITHUB_SHA", "")
    require(re.fullmatch(r"[a-f0-9]{40}", sha) and
            run("git", "rev-parse", "HEAD", cwd=ROOT).strip() == sha.encode(),
            "checkout does not match dispatch SHA")
    # Git for Windows can materialize a committed symlink as a regular file.
    # Also reject local-only or modified markers, not just the wrong HEAD.
    entry = run("git", "ls-tree", "-z", sha, "--", MARKER, cwd=ROOT)
    require(re.fullmatch(rb"100(?:644|755) blob [a-f0-9]{40}\t" + re.escape(MARKER.encode()) + rb"\x00", entry)
            and run("git", "cat-file", "blob", f"{sha}:{MARKER}", cwd=ROOT) == version.encode(),
            "opt-in must be the regular marker committed at the dispatch SHA")
    return sha


def acquire(own, pin):
    downloads = own / "source-inputs"
    home = downloads / "home"
    home.mkdir(parents=True)
    archive, asc, key = "ffmpeg.tar.xz", "ffmpeg.tar.xz.asc", "ffmpeg-key.asc"
    for url, file, limit in ((pin["url"], archive, 32 * 1024**2),
                             (pin["signature_url"], asc, 1024**2), (pin["key_url"], key, 1024**2)):
        run("curl.exe", "--disable", "--fail", "--silent", "--show-error", "--location",
            "--proto", "=https", "--proto-redir", "=https", "--max-filesize", str(limit),
            "--output", file, url, cwd=downloads, seconds=180)
    require(digest(downloads / archive) == pin["sha256"], "source sha256 mismatch")
    # Use relative paths with GnuPG for Windows (a drive prefix can denote a key resource).
    gpg = ("gpg", "--no-options", "--homedir", "home", "--batch", "--no-auto-key-retrieve")
    try:
        run(*gpg, "--import", key, cwd=downloads)
        status = run(*gpg, "--status-fd", "1", "--verify", asc, archive, cwd=downloads)
        SOURCE["stage"](downloads / archive, status.decode(), own / "source", pin)
    finally:
        run("gpgconf", "--homedir", "home", "--kill", "gpg-agent", cwd=downloads)
    source = own / "source" / f"ffmpeg-{pin['version']}"
    require(source.is_dir() and (source / "configure").is_file() and (source / "RELEASE").is_file(),
            "verified FFmpeg source layout is missing configure or RELEASE")
    return source


def synthetic_avi(width, height, pixel_format="bgr24"):
    """Write four deterministic raw AVI frames; the vcpkg port ships no ffmpeg CLI."""
    def chunk(tag, data):
        return tag + struct.pack("<I", len(data)) + data + (b"\0" if len(data) % 2 else b"")

    w, h, fps, count = width, height, 4, 4
    if pixel_format == "bgr24":
        handler, bpp, compression = b"DIB ", 24, 0
        size = w * h * 3
        frames = (bytes(c for y in range(h) for x in range(w)
                        for c in ((x * 4) & 255, (y * 5) & 255, ((x + y + n) * 2) & 255))
                  for n in range(count))
    elif pixel_format == "yuv420p":
        handler = b"I420"
        bpp, compression = 12, int.from_bytes(handler, "little")
        chroma_width, chroma_height = (w + 1) // 2, (h + 1) // 2
        size = w * h + 2 * chroma_width * chroma_height

        def yuv_frames():
            for n in range(count):
                y_plane = bytes((x * 3 + y * 5 + n * 7) & 255 for y in range(h) for x in range(w))
                u_plane = bytes((64 + x * 2 + y * 3 + n * 5) & 255
                                for y in range(chroma_height) for x in range(chroma_width))
                v_plane = bytes((192 - x * 3 - y * 2 - n * 7) & 255
                                for y in range(chroma_height) for x in range(chroma_width))
                yield y_plane + u_plane + v_plane

        frames = yuv_frames()
    else:
        raise ValueError(f"unsupported synthetic AVI pixel format: {pixel_format}")
    avih = struct.pack("<14I", 1_000_000 // fps, size * fps, 0, 0, count, 0, 1, size, w, h, 0, 0, 0, 0)
    strh = struct.pack("<4s4sIHH8I4h", b"vids", handler, 0, 0, 0, 0, 1, fps, 0, count, size,
                       0xFFFFFFFF, 0, 0, 0, w, h)
    strf = struct.pack("<IiiHHIIiiII", 40, w, h, 1, bpp, compression, size, 0, 0, 0, 0)
    stream = chunk(b"LIST", b"strl" + chunk(b"strh", strh) + chunk(b"strf", strf))
    header = chunk(b"LIST", b"hdrl" + chunk(b"avih", avih) + stream)
    frame_chunks = b"".join(chunk(b"00db", frame) for frame in frames)
    return chunk(b"RIFF", b"AVI " + header + chunk(b"LIST", b"movi" + frame_chunks))


def ffmpeg_dlls(files):
    libraries = {}
    for name in LIBRARIES:
        hits = [file for file in files if re.fullmatch(rf"{name}-\d+\.dll", file)]
        require(len(hits) == 1, f"expected one versioned {name} DLL")
        libraries[name] = hits[0]
    unrecognized = set(files) - set(libraries.values())
    require(not any(name.startswith(FFMPEG_DLL_PREFIXES) for name in unrecognized),
            "unexpected FFmpeg DLL")
    return libraries


def import_graph(files, system):
    os_dlls, vc_dlls = (CONFIG["read_dll_allowlist"](CONFIG[name])
                       for name in ("OS_IMPORT_ALLOWLIST", "VC_IMPORT_ALLOWLIST"))
    CONFIG["validate_import_allowlists"](os_dlls, vc_dlls)
    graph = {}
    for name, path in files.items():
        output = run("dumpbin", "/DEPENDENTS", path).decode(errors="replace")
        imports = set(re.findall(r"^[ \t]+([a-z0-9_.-]{1,128}\.dll)[ \t]*\r?$", output.lower(), re.M))
        require(imports and len(imports) <= 128, f"invalid PE imports for {name}")
        edges = graph[name] = {}
        for dep in sorted(imports):
            if dep in files:
                edges[dep] = "stage"
            elif any(fnmatchcase(dep, pattern) for pattern in vc_dlls):
                edges[dep] = "vc-redist"
            elif dep.startswith(("api-ms-win-", "ext-ms-win-")):
                edges[dep] = "system"
            elif (any(fnmatchcase(dep, pattern) for pattern in os_dlls)
                  and any((directory / dep).is_file() for directory in system)):
                edges[dep] = "os"
            else:
                raise ValueError(f"unresolved PE import: {name} -> {dep}")
    return graph


def reachable(graph, start):
    seen, todo = set(), [start]
    while todo:
        name = todo.pop()
        if name not in seen:
            seen.add(name)
            todo.extend(dep for dep, origin in graph[name].items() if origin == "stage")
    return seen


def loaded_images(pid):
    """Read the live x64 process's image paths, not DLL lookups in the parent."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.K32EnumProcessModules.restype = wintypes.BOOL
    kernel.K32EnumProcessModules.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.HMODULE),
                                            wintypes.DWORD, ctypes.POINTER(wintypes.DWORD))
    kernel.K32GetModuleFileNameExW.argtypes = (wintypes.HANDLE, wintypes.HMODULE,
                                              wintypes.LPWSTR, wintypes.DWORD)
    kernel.K32GetModuleFileNameExW.restype = wintypes.DWORD
    handle = kernel.OpenProcess(0x0410, False, pid)  # PROCESS_QUERY_INFORMATION | PROCESS_VM_READ
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        handles, used = (wintypes.HMODULE * 256)(), wintypes.DWORD()
        if not kernel.K32EnumProcessModules(handle, handles, ctypes.sizeof(handles), ctypes.byref(used)):
            raise ctypes.WinError(ctypes.get_last_error())
        require(0 < used.value <= ctypes.sizeof(handles), "loaded module inventory exceeds bound or is empty")
        result, buf = [], ctypes.create_unicode_buffer(32768)
        for item in handles[:used.value // ctypes.sizeof(wintypes.HMODULE)]:
            length = kernel.K32GetModuleFileNameExW(handle, item, buf, len(buf))
            require(0 < length < len(buf) - 1, "loaded image path unavailable or truncated")
            result.append(Path(buf.value).resolve(strict=True))
        return result
    finally:
        kernel.CloseHandle(handle)


def attributed(images, files, system, required):
    matched = set()
    for path in images:
        name = path.name.lower()
        if name in files:
            require(path == files[name], f"smoke loaded {name} from outside its stage")
            matched.add(name)
        else:
            require(not name.startswith(FFMPEG_DLL_PREFIXES) and
                    (path.parent in system or path.is_relative_to(system[-1] / "WinSxS")
                     or path.is_relative_to(system[0])), f"unexpected loaded image: {name}")
    require(required <= matched, "smoke did not load the intended FFmpeg images")
    return sorted(matched)


def read_smoke(path):
    with path.open("rb") as stream:
        data = stream.read(MAX_REPORT_BYTES + 1)
    require(len(data) <= MAX_REPORT_BYTES, "smoke output exceeds byte budget")
    return data.decode(errors="replace")


def smoke(binary, clip, env, files, system, required):
    log = binary.parent.parent / "smoke.log"
    with log.open("wb") as out, subprocess.Popen([binary, clip, "--wait-for-attribution"],
                                                  cwd=binary.parent, env=env, stdin=subprocess.PIPE,
                                                  stdout=out, stderr=out) as proc:
        deadline = time.monotonic() + 30
        try:
            while not any(line.startswith("Video smoke passed:") for line in read_smoke(log).splitlines()):
                require(proc.poll() is None, "Iris video thumbnail smoke exited before success")
                require(time.monotonic() < deadline, "Iris video thumbnail smoke timed out")
                time.sleep(0.05)
            observed = attributed(loaded_images(proc.pid), files, system, required)
            proc.stdin.close()
            require(proc.wait(timeout=5) == 0, "Iris video thumbnail smoke failed")
            preview = preview_identity(read_smoke(log))
            require(0 < preview["bytes"] < MAX_CLIP_BYTES, "invalid thumbnail byte count")
            return preview, observed
        finally:
            if proc.poll() is None:
                proc.kill()


def normalize_configuration(text, own):
    path = own.as_posix()
    forms = (str(own), path, f"/{path[0].lower()}{path[2:]}")
    for spelling in set(forms):
        text = re.sub(re.escape(spelling), "<variant>", text, flags=re.I)
    return shlex.split(text)


def runtime_metadata(stage):
    """Run in a fresh process for each stage; both builds have the same DLL names."""
    libraries = ffmpeg_dlls({p.name.lower(): p for p in stage.glob("*.dll")})
    result = {}
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.GetModuleFileNameW.argtypes = (wintypes.HMODULE, wintypes.LPWSTR, wintypes.DWORD)
    kernel.GetModuleFileNameW.restype = wintypes.DWORD
    for name, filename in libraries.items():
        # DLL_LOAD_DIR | SYSTEM32: do not search Python's directory or ambient PATH.
        library = ctypes.CDLL(str(stage / filename), winmode=0x900)
        buf = ctypes.create_unicode_buffer(32768)
        length = kernel.GetModuleFileNameW(library._handle, buf, len(buf))
        require(0 < length < len(buf) - 1 and Path(buf.value).resolve() == stage / filename,
                f"metadata probe loaded the wrong {filename}")

        def call(suffix, result_type):
            function = getattr(library, f"{name}_{suffix}")
            function.argtypes, function.restype = (), result_type
            return function()

        value = call("version", ctypes.c_uint)
        configuration = call("configuration", ctypes.c_char_p).decode()
        license_text = call("license", ctypes.c_char_p).decode()
        result[name] = dict(version=[value >> 16, (value >> 8) & 255, value & 255],
                            configuration=configuration, license=license_text)
    return result


def checked_metadata(records, libraries, hashes, own, pin):
    require(records.keys() == libraries.keys(), "unexpected FFmpeg runtime inventory")
    for name, row in records.items():
        filename = libraries[name]
        require(filename == f"{name}-{row['version'][0]}.dll", "DLL name does not match ABI major")
        require(row["license"] == "LGPL version 2.1 or later", f"unacceptable {name} license")
        flags = normalize_configuration(row.pop("configuration"), own)
        options = {flag.partition("=")[0] for flag in flags}
        require({"--enable-shared", "--disable-static"} <= options and not options.intersection(
            {"--disable-shared", "--enable-static", "--enable-gpl", "--enable-version3", "--enable-nonfree"}),
            f"unacceptable {name} build flags")
        row.update(dll=filename, sha256=hashes[filename],
                   configuration_sha256=hashlib.sha256(json.dumps(flags).encode()).hexdigest())
    require(records["avcodec"]["version"] == pin["avcodec_version"], "unexpected avcodec ABI")
    return records


def build_and_smoke(own, clips, env, pin, report, kind):
    report["stage"] = kind + " verified source and overlay"
    src = acquire(own, pin)
    baseline_port = VCPKG / "ports/ffmpeg"
    overlay = own / "overlay/ffmpeg"
    shutil.copytree(baseline_port, overlay)
    rewritten, evidence = OVERLAY["derive"]((baseline_port / "portfile.cmake").read_text(), str(src),
                                           source_version=pin["version"])
    require(evidence["baseline_patches_not_applied"] == OVERLAY["baseline_patches"](),
            "vcpkg FFmpeg patch inventory changed")
    (overlay / "portfile.cmake").write_text(rewritten)
    installed, target, packages = own / "installed", own / "target", own / "packages"
    report["stage"] = kind + " pinned vcpkg install"
    run(VCPKG / "vcpkg.exe", "install", f"--x-manifest-root={VALIDATION}",
        f"--x-install-root={installed}", f"--x-packages-root={packages}",
        f"--x-buildtrees-root={own / 'buildtrees'}", f"--overlay-ports={overlay.parent}",
        f"--overlay-triplets={VALIDATION / 'triplets'}", f"--triplet={TRIPLET}", "--binarysource=clear",
        env=dict(env, VCPKG_ROOT=str(VCPKG)), cwd=own, seconds=3600, capture=False)
    report["stage"] = kind + " locked Iris build"
    # vcpkg-rs derives installed and packages from VCPKG_ROOT, ignoring VCPKG_INSTALLED_DIR.
    shutil.copyfile(VCPKG / ".vcpkg-root", own / ".vcpkg-root")
    run("cargo", "build", "--release", "--locked", "--target", TARGET, "-p", "iris-thumb-preview",
        "--example", SMOKE, cwd=ROOT, seconds=1800, capture=False,
        env=dict(env, CARGO_TARGET_DIR=str(target), VCPKG_ROOT=str(own), VCPKGRS_TRIPLET=TRIPLET,
                 VCPKGRS_DYNAMIC="1", LIBAVUTIL_NO_PKG_CONFIG="1"))
    report["stage"] = kind + " PE dependencies and runtime metadata"
    stage = own / "stage"
    stage.mkdir()
    binary = stage / f"{SMOKE}.exe"
    original = target / TARGET / "release/examples" / binary.name
    dlls = sorted((installed / TRIPLET / "bin").glob("*.dll"))
    require(0 < len(dlls) <= 64 and len({p.name.lower() for p in dlls}) == len(dlls), "invalid vcpkg DLL inventory")
    require(all(DLL.fullmatch(p.name) for p in dlls), "invalid staged DLL name")
    files = {binary.name: binary}
    initial = {}
    for path in [original, *dlls]:
        name = path.name.lower()
        files[name] = stage / name
        initial[name] = digest(path)
        shutil.copyfile(path, files[name])
    libraries = ffmpeg_dlls({k: v for k, v in files.items() if k != binary.name})
    windows = Path(os.environ["SystemRoot"]).resolve(strict=True)
    system = (windows / "System32", windows)
    graph = import_graph(files, system)
    needed = {libraries[name] for name in CORE} | {binary.name}
    require(needed <= reachable(graph, binary.name), "Iris executable does not import the required FFmpeg DLLs")
    require(set(files) == set().union(*(reachable(graph, root) for root in (binary.name, *libraries.values()))),
            "unreviewed DLL in vcpkg runtime stage")
    runtime_env = dict(env, PATH=os.pathsep.join(map(str, system)))
    records = json.loads(run(sys.executable, "-E", SCRIPT, "--inspect-runtime", stage,
                             cwd=stage, env=runtime_env))
    records = checked_metadata(records, libraries, initial, own, pin)
    require({name: digest(path) for name, path in files.items()} == initial, "staged bytes differ from build outputs")
    report["stage"] = kind + " Iris video smoke and live DLL attribution"
    previews, loaded = {}, {}
    for name, clip in clips.items():
        expected = report["clips"][name]["sha256"]
        require(digest(clip) == expected, "synthetic clip changed before smoke")
        previews[name], loaded[name] = smoke(binary, clip, runtime_env, files, system, needed)
        require(digest(clip) == expected, "synthetic clip changed during smoke")
    require({name: digest(path) for name, path in files.items()} == initial,
            "runtime bytes changed during smoke")
    return dict(source={k: pin[k] for k in ("version", "url", "sha256", "fingerprint")}, signature_verified=True,
                overlay=dict(baseline_fetch_sha256=evidence["baseline_fetch_sha256"],
                             baseline_portfile_sha256=evidence["baseline_portfile_sha256"],
                             source_version=pin["version"], applied_patches=[],
                             baseline_patches_not_applied=evidence["baseline_patches_not_applied"],
                             patch_note=evidence["patch_note"]),
                libraries=records, pe_imports=graph, stage_sha256=initial,
                smoke=dict(previews=previews, loaded_from_stage=loaded))


def compatibility_identity(result):
    return (result["pe_imports"], result["smoke"]["loaded_from_stage"],
            {name: (row["version"][:2], row["configuration_sha256"], row["license"])
             for name, row in result["libraries"].items()})


def compare(output, sha):
    report = dict(schema=1, platform="windows", source_sha=sha, status="failed", stage="native build inputs",
                  vcpkg_baseline=BASELINE, triplet=TRIPLET)
    try:
        require(sys.platform == "win32" and ctypes.sizeof(ctypes.c_void_p) == 8, "native x64 Windows required")
        require(run("git", "rev-parse", "HEAD", cwd=VCPKG).strip() == BASELINE.encode(), "wrong pinned vcpkg HEAD")
        run("git", "diff", "--exit-code", BASELINE, "--", "ports/ffmpeg", "scripts", cwd=VCPKG)
        CONFIG["validate_manifest"](CONFIG["read_json"]("packaging/windows/validation/vcpkg.json"))
        CONFIG["validate_configuration"](CONFIG["read_json"]("packaging/windows/validation/vcpkg-configuration.json"))
        CONFIG["validate_triplet"]((VALIDATION / "triplets" / f"{TRIPLET}.cmake").read_text())
        production, candidate = SOURCE["source_pin"](), SOURCE["common"].candidate_policy()
        with TemporaryDirectory(prefix="iris-wff-", dir=os.environ["RUNNER_TEMP"]) as tmp:
            work = Path(tmp).resolve()
            env = {k: v for k, v in os.environ.items() if not k.upper().startswith(
                ("VCPKG", "X_VCPKG", "FFMPEG", "PKG_CONFIG", "CARGO_TARGET", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"))}
            registries_cache = work / "registries"
            registries_cache.mkdir()
            env.update(CARGO_HOME=str(work / "cargo"), VCPKG_DOWNLOADS=str(work / "downloads"),
                       X_VCPKG_REGISTRIES_CACHE=str(registries_cache), VCPKG_DISABLE_METRICS="1")
            clips = {name: work / f"{name}.{'mp4' if name == 'mp4_mpeg4' else 'avi'}"
                     for name in SYNTHETIC_CLIPS}
            report["clips"] = {}
            for name, (width, height) in SYNTHETIC_CLIPS.items():
                clip = clips[name]
                if name == "mp4_mpeg4":
                    data = (ROOT / MP4_MPEG4_FIXTURE).read_bytes()
                else:
                    data = synthetic_avi(width, height, "yuv420p" if name == "odd_yuv420" else "bgr24")
                require(0 < len(data) < MAX_CLIP_BYTES, "synthetic clip exceeds byte budget or is empty")
                clip.write_bytes(data)
                report["clips"][name] = dict(sha256=digest(clip), bytes=len(data))
            for kind, pin in (("production", production), ("candidate", candidate)):
                with TemporaryDirectory(prefix=kind[0], dir=work) as own:
                    report[kind] = build_and_smoke(Path(own), clips, env, pin, report, kind)
            report["stage"] = "ABI, configuration and PE closure comparison"
            require(compatibility_identity(report["production"]) == compatibility_identity(report["candidate"]),
                    "FFmpeg ABI, configuration or PE closure changed")
            report["preview_comparison"] = {}
            for name in SYNTHETIC_CLIPS:
                report["stage"] = PREVIEW_COMPARISON_STAGES[name]
                comparison, error = preview_comparison(
                    name, report["production"]["smoke"]["previews"][name],
                    report["candidate"]["smoke"]["previews"][name])
                report["preview_comparison"][name] = comparison
                require(error is None, error or "preview comparison failed")
            report["stage"] = "cleanup"
        report.update(status="passed", stage="complete")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        # Paths/command lines are not part of the artifact.
        report["error"] = str(error) if type(error) is ValueError else type(error).__name__
    data = (json.dumps(report, indent=2, sort_keys=True) + "\n").encode()
    if len(data) > MAX_REPORT_BYTES:
        data = (json.dumps(dict(schema=1, platform="windows", source_sha=sha, status="failed",
                                error="report exceeds byte budget")) + "\n").encode()
        report["status"] = "failed"
    output.write_bytes(data)
    print(f"Windows FFmpeg compatibility: {report['status']} ({report['stage']})")
    return int(report["status"] != "passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--report", type=Path)
    mode.add_argument("--inspect-runtime", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.inspect_runtime is not None:
        print(json.dumps(runtime_metadata(args.inspect_runtime)))
        return 0
    try:
        sha = opted_in()
        if args.report is None:
            print("true" if sha else "false")
            return 0
        require(sha, "compatibility gate is not enabled for this checkout and event")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.error(str(error))
    return compare(args.report, sha)


if __name__ == "__main__":
    sys.exit(main())
